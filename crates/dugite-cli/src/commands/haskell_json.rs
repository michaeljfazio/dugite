//! `Cardano.CLI.Json.Encode` (cardano-cli 11.7.0.0): JSON and YAML as cardano-cli prints them, for
//! the values that `kes-period-info`, `protocol-state` and `stake-address-info` have. Object keys
//! are in ascending order in both. The texts in them are hashes, addresses and fixed words: for a text
//! from the chain use `friendly` or `ledger_json`, which escape control characters.

use serde_json::{Map, Value};

/// `encodeJson`: aeson-pretty with 4 spaces, no final newline.
pub(super) fn encode_json(value: &Value) -> String {
    json(value, 0)
}

fn json(value: &Value, depth: usize) -> String {
    let block = |open: char, items: Vec<String>, close: char| {
        if items.is_empty() {
            return format!("{open}{close}");
        }
        let (outer, inner) = ("    ".repeat(depth), "    ".repeat(depth + 1));
        let items = items.join(&format!(",\n{inner}"));
        format!("{open}\n{inner}{items}\n{outer}{close}")
    };
    match value {
        Value::Array(items) => block(
            '[',
            items.iter().map(|item| json(item, depth + 1)).collect(),
            ']',
        ),
        Value::Object(fields) => block(
            '{',
            fields
                .iter()
                .map(|(key, value)| {
                    format!("{}: {}", Value::from(key.as_str()), json(value, depth + 1))
                })
                .collect(),
            '}',
        ),
        Value::Number(number) => number.as_u64().map_or_else(|| number.to_string(), json_u64),
        Value::Null | Value::Bool(_) | Value::String(_) => value.to_string(),
    }
}

/// aeson-pretty writes a number above 10^19 with an exponent (`NumberFormat` `Generic`).
fn json_u64(number: u64) -> String {
    let digits = number.to_string();
    if number <= 10_000_000_000_000_000_000 {
        return digits;
    }
    let (first, rest) = digits.split_at(1);
    format!("{first}.{}e19", rest.trim_end_matches('0'))
}

/// `encodeYaml` for an object, or a list of at most one object.
pub(super) fn encode_yaml(value: &Value) -> String {
    let mut out = String::new();
    match value {
        Value::Object(fields) => {
            yaml_fields(&mut out, fields, 0);
            out
        }
        Value::Array(items) => match items.as_slice() {
            [Value::Object(fields)] => {
                yaml_fields(&mut out, fields, 1);
                // The first field stands behind the list's dash.
                format!("- {}", out.trim_start())
            }
            _ => "[]\n".to_string(),
        },
        _ => format!("{value}\n"),
    }
}

fn yaml_fields(out: &mut String, fields: &Map<String, Value>, depth: usize) {
    for (key, value) in fields {
        out.push_str(&"  ".repeat(depth));
        out.push_str(&yaml_text(key));
        out.push(':');
        match value {
            Value::Object(inner) if !inner.is_empty() => {
                out.push('\n');
                yaml_fields(out, inner, depth + 1);
            }
            Value::String(text) => out.push_str(&format!(" {}\n", yaml_text(text))),
            other => out.push_str(&format!(" {other}\n")),
        }
    }
}

/// `Data.Yaml` puts a text that would read as a number in quotes. Here that is a hash in hex with
/// digits only, or with one `e` between them.
fn yaml_text(text: &str) -> String {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let number = match text.split_once('e') {
        None => digits(text),
        Some((mantissa, exponent)) => digits(mantissa) && digits(exponent),
    };
    if number {
        format!("'{text}'")
    } else {
        text.to_string()
    }
}
