//! Values of `stake-pool registration-certificate`, parsed as cardano-cli parses them.
//!
//! What stands in the certificate goes on chain and other nodes act on it. So a value that is not
//! understood is an error, and nothing is filled in that the operator did not give.

use num_bigint::BigUint;

/// The ledger's limit for DNS names and metadata URLs, in bytes (protocol version 9 on).
const MAX_NAME_BYTES: usize = 128;

pub(crate) const ITS_PORT: &str = "the port of a relay is an option of its own, --pool-relay-port";

/// An exact fraction in `[0, 1]`, in lowest terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Margin {
    pub numerator: u64,
    pub denominator: u64,
}

/// `0.05`, `5e-2` or `1/20`.
pub(crate) fn margin(text: &str) -> Result<Margin, String> {
    let zero = BigUint::from(0u8);
    let (mut numerator, mut denominator) = match text.split_once('/') {
        Some((n, d)) => (digits(n)?, digits(d)?),
        None => decimal(text)?,
    };
    if denominator == zero {
        return Err("the denominator is zero".into());
    }
    if numerator > denominator {
        return Err(OUT_OF_RANGE.into());
    }
    let (mut a, mut b) = (denominator.clone(), numerator.clone());
    while b != zero {
        (a, b) = (b.clone(), a % b);
    }
    numerator /= &a;
    denominator /= &a;
    match (u64::try_from(numerator), u64::try_from(denominator)) {
        (Ok(numerator), Ok(denominator)) => Ok(Margin {
            numerator,
            denominator,
        }),
        _ => Err(TOO_FINE.into()),
    }
}

const OUT_OF_RANGE: &str = "the value must be in the range [0,1]";
const TOO_FINE: &str = "the fraction does not fit into two 64-bit numbers";

fn digits(text: &str) -> Result<BigUint, String> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("expected digits, found {text:?}"));
    }
    BigUint::parse_bytes(text.as_bytes(), 10).ok_or_else(|| format!("{text:?} is not a number"))
}

/// `[+-]digits[.digits][e[+-]digits]` as a fraction that is not yet in lowest terms.
fn decimal(text: &str) -> Result<(BigUint, BigUint), String> {
    let (negative, unsigned) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent)),
        None => (unsigned, None),
    };
    let (whole, decimals) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    digits(whole)?;
    let value = digits(&format!("{whole}{decimals}"))?;
    let exponent = match exponent {
        None => 0,
        Some(exponent) => {
            let (down, size) = match exponent.strip_prefix('-') {
                Some(rest) => (true, rest),
                None => (false, exponent.strip_prefix('+').unwrap_or(exponent)),
            };
            digits(size)?;
            // more digits than an i64 holds: as good as infinite
            let size = size.parse::<i64>().unwrap_or(i64::MAX);
            if down {
                -size
            } else {
                size
            }
        }
    };
    let one = BigUint::from(1u8);
    if value == BigUint::from(0u8) {
        return Ok((value, one));
    }
    if negative {
        return Err(OUT_OF_RANGE.into());
    }
    let exponent = exponent.saturating_sub(decimals.len() as i64);
    if exponent > 0 {
        return Err(OUT_OF_RANGE.into()); // at least 10
    }
    // Below 10^-20 the denominator is over 64 bits, whatever the numerator is.
    if exponent < -(whole.len() as i64 + decimals.len() as i64 + 20) {
        return Err(TOO_FINE.into());
    }
    let places = u32::try_from(-exponent).map_err(|_| TOO_FINE)?;
    Ok((value, BigUint::from(10u8).pow(places)))
}

/// In ASCII: cardano-cli and the ledger take no other name. cardano-cli takes a name with a colon,
/// which no DNS name has: `relay.example.com:3001` is a relay that nobody can reach.
pub(crate) fn dns_name(text: &str) -> Result<String, String> {
    if text.len() > MAX_NAME_BYTES {
        return Err(format!(
            "a DNS name has at most {MAX_NAME_BYTES} bytes, this one has {}",
            text.len()
        ));
    }
    if !text.is_ascii() {
        return Err("a DNS name is ASCII text (Punycode for other letters)".into());
    }
    if text.contains(':') {
        return Err(format!("a DNS name has no colon; {ITS_PORT}"));
    }
    Ok(text.to_string())
}

pub(crate) fn metadata_url(text: &str) -> Result<String, String> {
    if text.len() > MAX_NAME_BYTES {
        return Err(format!(
            "the URL has at most {MAX_NAME_BYTES} bytes, this one has {}",
            text.len()
        ));
    }
    Ok(text.to_string())
}

pub(crate) fn metadata_hash(text: &str) -> Result<[u8; 32], String> {
    let bytes = hex::decode(text).map_err(|e| e.to_string())?;
    <[u8; 32]>::try_from(bytes)
        .map_err(|bytes| format!("the hash has 32 bytes, this one has {}", bytes.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each line as cardano-cli 11.7 `--pool-margin` answered it.
    #[test]
    fn margins_are_those_of_cardano_cli() {
        for (text, numerator, denominator) in [
            ("0", 0, 1),
            ("1", 1, 1),
            ("0.1", 1, 10),
            ("0.10", 1, 10),
            ("1/3", 1, 3),
            ("0.333333333", 333_333_333, 1_000_000_000),
            ("0.0000001", 1, 10_000_000),
            ("1e-7", 1, 10_000_000),
            ("1E-2", 1, 100),
            ("1e-19", 1, 10_000_000_000_000_000_000),
            ("-0", 0, 1),
            ("+0.5", 1, 2),
            ("1.", 1, 1),
            ("1.e-1", 1, 10),
            ("0/1", 0, 1),
            ("2/4", 1, 2),
            ("1/18446744073709551615", 1, u64::MAX),
            ("18446744073709551616/36893488147419103232", 1, 2),
            ("0.0000000000009094947017729282379150390625", 1, 1 << 40),
            ("00.5", 1, 2),
            ("0e5", 0, 1),
        ] {
            let expected = Margin {
                numerator,
                denominator,
            };
            assert_eq!(margin(text), Ok(expected), "{text}");
        }
        for text in [
            "5e-20",
            "1.5",
            "-0.1",
            ".5",
            "1/0",
            "0/0",
            "3/2",
            "1/18446744073709551616",
            "abc",
            "",
            "0x1",
            "1 /3",
            " 0.5",
            "0.1%",
            "1e",
            "1/3/4",
            "-1/3",
            "1e400",
            "0.30000000000000000001",
            "1_0",
            "NaN",
            "inf",
        ] {
            assert!(margin(text).is_err(), "{text:?}: {:?}", margin(text));
        }
    }

    /// No exponent makes the parser build a number of that many digits.
    #[test]
    fn huge_exponents_are_refused_at_once() {
        for text in [
            "1e999999999999",
            "1e-999999999999",
            "1e99999999999999999999999",
        ] {
            assert!(margin(text).is_err(), "{text}");
        }
        let zero = margin("0e-99999999999999999999999").unwrap();
        assert_eq!((zero.numerator, zero.denominator), (0, 1));
    }

    #[test]
    fn names_and_hashes_have_the_ledgers_sizes() {
        assert!(dns_name(&"a".repeat(128)).is_ok());
        assert!(dns_name(&"a".repeat(129)).is_err());
        assert!(dns_name("\u{e9}.example.com").is_err());
        assert!(dns_name("relay.example.com:3001").is_err());
        assert!(metadata_url(&"u".repeat(128)).is_ok());
        assert!(metadata_url(&"u".repeat(129)).is_err());
        assert_eq!(metadata_hash(&"ab".repeat(32)), Ok([0xab; 32]));
        for text in [
            "",
            "aabb",
            &"ab".repeat(33),
            &"zz".repeat(32),
            &"ab".repeat(31),
        ] {
            assert!(metadata_hash(text).is_err(), "{text}");
        }
    }
}
