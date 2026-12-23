//! Datums and redeemers as cardano-cli reads and encodes them.
//!
//! A script output is found by the hash of its datum, and the hash is taken over the bytes. So the
//! same JSON has to become the same bytes as in cardano-cli, not just an equal value: a non-empty
//! list has no length in front, and byte strings are cut into chunks of 64. A datum that is given
//! as CBOR is not encoded again.

use super::tx_metadata::{self, Json};
use anyhow::{anyhow, bail, Context, Result};
use dugite_primitives::transaction::PlutusData;
use num_bigint::BigInt;
use std::path::Path;

/// Digits of an integer. A transaction has no room for more, and `1e999999999` has to end.
const MAX_DIGITS: i64 = 100_000;

/// A JSON value given on the command line: any JSON, without a schema (cardano-cli's
/// `ScriptDataJsonNoSchema`). `42` is a number and `{"int":42}` is a map.
pub(crate) fn from_value(text: &str) -> Result<Vec<u8>> {
    // cardano-cli keeps the low byte of each character, so it refuses most of these and takes the
    // rest for other characters.
    if !text.is_ascii() {
        bail!("write characters outside of ASCII as \\uXXXX: {text:?}");
    }
    convert(text, no_schema)
}

/// A file with a JSON value in the detailed schema: `{"int":42}`.
pub(crate) fn from_json_file(path: &Path) -> Result<Vec<u8>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("Cannot read script data file '{}'", path.display()))?;
    convert(&text, detailed).with_context(|| format!("In '{}'", path.display()))
}

/// A file with the CBOR of one value. The bytes are the file's.
pub(crate) fn from_cbor_file(path: &Path) -> Result<Vec<u8>> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("Cannot read script data file '{}'", path.display()))?;
    // read as the only element of an array, to see where it ends
    let array = [&[0x81][..], &bytes].concat();
    match dugite_serialization::plutus_data_element_spans(&array).as_deref() {
        Some([one]) if *one == bytes => Ok(bytes),
        _ => bail!(
            "'{}' is not the CBOR of one script data value",
            path.display()
        ),
    }
}

type Encoder = fn(&Json, &mut Vec<u8>) -> Result<()>;

fn convert(text: &str, encode: Encoder) -> Result<Vec<u8>> {
    tx_metadata::with_nesting_stack(|| {
        let json = tx_metadata::parse_json(text).map_err(|e| anyhow!("Invalid JSON: {e}"))?;
        let mut out = Vec::new();
        encode(&json, &mut out)?;
        Ok(out)
    })?
}

/// `scriptDataFromJsonNoSchema`
fn no_schema(json: &Json, out: &mut Vec<u8>) -> Result<()> {
    match json {
        Json::Null => bail!("script data has no null"),
        Json::Bool(_) => bail!("script data has no booleans"),
        Json::Number(literal) => leaf(out, PlutusData::Integer(integer(literal)?)),
        Json::String(text) => leaf(out, PlutusData::Bytes(text_or_hex(text))),
        Json::Array(items) => list(out, items, no_schema)?,
        Json::Object(entries) => {
            tx_metadata::head(out, 5, entries.len() as u64);
            for (key, value) in entries {
                leaf(out, no_schema_key(key));
                no_schema(value, out)?;
            }
        }
    }
    Ok(())
}

/// The bytes of a string, or those that it gives as `0x` and lowercase hex.
fn text_or_hex(text: &str) -> Vec<u8> {
    text.strip_prefix("0x")
        .and_then(tx_metadata::lowercase_hex)
        .unwrap_or_else(|| text.as_bytes().to_vec())
}

/// A key that is a decimal number is a number.
fn no_schema_key(key: &str) -> PlutusData {
    let digits = key.strip_prefix(['+', '-']).unwrap_or(key);
    if tx_metadata::is_unsigned_decimal(digits) {
        if let Ok(number) = key.parse::<BigInt>() {
            return PlutusData::Integer(number);
        }
    }
    PlutusData::Bytes(text_or_hex(key))
}

/// `scriptDataFromJsonDetailedSchema`
fn detailed(json: &Json, out: &mut Vec<u8>) -> Result<()> {
    let unexpected = || {
        anyhow!(
            "script data is one of {{\"int\": N}}, {{\"bytes\": \"HEX\"}}, {{\"list\": [..]}}, \
             {{\"map\": [{{\"k\": .., \"v\": ..}}, ..]}} and {{\"constructor\": N, \"fields\": \
             [..]}}, not {}",
            tx_metadata::aeson_encode(json)
        )
    };
    let Json::Object(object) = json else {
        return Err(unexpected());
    };
    let fields: Vec<_> = object.iter().map(|(k, v)| (k.as_str(), v)).collect();
    match fields[..] {
        [("int", Json::Number(literal))] => leaf(out, PlutusData::Integer(integer(literal)?)),
        [("bytes", Json::String(text))] => {
            let bytes = hex::decode(text).map_err(|_| unexpected())?;
            leaf(out, PlutusData::Bytes(bytes));
        }
        [("list", Json::Array(items))] => list(out, items, detailed)?,
        [("map", Json::Array(pairs))] => {
            tx_metadata::head(out, 5, pairs.len() as u64);
            for pair in pairs {
                let (key, value) = match pair {
                    Json::Object(pair) if pair.len() == 2 => (pair.get("k"), pair.get("v")),
                    _ => (None, None),
                };
                let (Some(key), Some(value)) = (key, value) else {
                    return Err(unexpected());
                };
                detailed(key, out)?;
                detailed(value, out)?;
            }
        }
        [("constructor", Json::Number(literal)), ("fields", Json::Array(items))] => {
            let number = integer(literal)?;
            let number = u64::try_from(&number)
                .map_err(|_| anyhow!("constructor {number} is outside of 0 .. 2^64-1"))?;
            match number {
                0..=6 => tx_metadata::head(out, 6, 121 + number),
                7..=127 => tx_metadata::head(out, 6, 1280 + number - 7),
                _ => {
                    tx_metadata::head(out, 6, 102);
                    tx_metadata::head(out, 4, 2);
                    tx_metadata::head(out, 0, number);
                }
            }
            list(out, items, detailed)?;
        }
        _ => return Err(unexpected()),
    }
    Ok(())
}

fn list(out: &mut Vec<u8>, items: &[Json], encode: Encoder) -> Result<()> {
    if items.is_empty() {
        out.push(0x80);
        return Ok(());
    }
    out.push(0x9f);
    for item in items {
        encode(item, out)?;
    }
    out.push(0xff);
    Ok(())
}

/// Numbers and byte strings.
fn leaf(out: &mut Vec<u8>, data: PlutusData) {
    out.extend(dugite_serialization::encode_plutus_data(&data));
}

/// The integer that a JSON number is; `1.0` and `1e2` are integers.
pub(super) fn integer(literal: &str) -> Result<BigInt> {
    let number = tx_metadata::split_decimal(literal);
    if number.digits.is_empty() {
        return Ok(BigInt::default());
    }
    if number.exp10 < 0 {
        bail!("{literal} is not an integer");
    }
    if (number.digits.len() as i64).saturating_add(number.exp10) > MAX_DIGITS {
        bail!("the number has more than {MAX_DIGITS} digits");
    }
    let magnitude = number.digits.parse::<BigInt>()? * BigInt::from(10).pow(number.exp10 as u32);
    Ok(if number.negative {
        -magnitude
    } else {
        magnitude
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_that_do_not_end_are_refused() {
        assert!(from_value("1e99999").is_ok());
        for literal in ["1e100000", "1e999999999999999999999", "-1e2147483648"] {
            let error = from_value(literal).unwrap_err().to_string();
            assert!(error.contains("digits"), "{literal}: {error}");
        }
        assert_eq!(from_value("0e999999999999").unwrap(), [0]);
    }

    #[test]
    fn characters_outside_of_ascii_are_given_as_escapes() {
        assert!(from_value("\"\u{e9}\"").is_err());
        // the low byte of U+0141 is an A, which cardano-cli makes of it
        assert!(from_value("\"\u{141}\"").is_err());
        assert_eq!(from_value(r#""\u00e9""#).unwrap(), [0x42, 0xc3, 0xa9]);
    }

    #[test]
    fn values_nest_as_deep_as_a_transaction_allows() {
        let depth = 20_000;
        let text = format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        let cbor = from_value(&text).unwrap();
        let expected = [vec![0x9f; depth - 1], vec![0x80], vec![0xff; depth - 1]].concat();
        assert!(cbor == expected);
    }
}
