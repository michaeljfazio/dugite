//! cardano-cli's "friendly" output encoders: `Cardano.CLI.Json.Encode`
//! (cardano-cli 11.7.0.0).
//!
//! ```haskell
//! encodeJson = Aeson.encodePretty' jsonConfig
//! jsonConfig = Aeson.defConfig { Aeson.confCompare = compare }
//! encodeYaml = LBS.fromStrict . Yaml.encodePretty yamlConfig
//! yamlConfig = Yaml.setConfCompare compare Yaml.defConfig
//! ```
//!
//! Both sort object keys with `compare` on `Text` (code-point order, which is
//! the same as Rust's byte order on UTF-8). JSON is aeson-pretty with a
//! 4-space indent and NO trailing newline. YAML is libyaml block style via
//! `Data.Yaml.Pretty`, with a trailing newline.

use super::tx_metadata::Json;
use serde_json::Value;
use std::collections::BTreeMap;

/// aeson-pretty's `encodePretty'` with `confCompare = compare`.
pub fn encode_json(value: &Value) -> String {
    let mut out = String::new();
    write_json(value, 0, &mut out);
    out
}

fn write_json(value: &Value, indent: usize, out: &mut String) {
    match value {
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push_str("{\n");
            for (i, k) in keys.iter().enumerate() {
                out.push_str(&" ".repeat(indent + 4));
                out.push_str(&json_string(k));
                out.push_str(": ");
                write_json(&map[k.as_str()], indent + 4, out);
                if i + 1 < keys.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str(&" ".repeat(indent));
            out.push('}');
        }
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            for (i, v) in items.iter().enumerate() {
                out.push_str(&" ".repeat(indent + 4));
                write_json(v, indent + 4, out);
                if i + 1 < items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str(&" ".repeat(indent));
            out.push(']');
        }
        Value::String(s) => out.push_str(&json_string(s)),
        other => out.push_str(&other.to_string()),
    }
}

/// aeson's string escaping: `"`, `\`, `\n`, `\r`, `\t`, `\b`, `\f`, and
/// other control characters as `\u00xx`; everything else verbatim (UTF-8).
pub(super) fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `Data.Yaml.Pretty.encodePretty` with `setConfCompare compare`: libyaml
/// block style, 2-space indent, sequences inside mappings not indented.
pub fn encode_yaml(value: &Value) -> String {
    json_yaml(&json_value(value))
}

pub(super) fn json_value(value: &Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Number(n) => Json::Number(n.to_string()),
        Value::String(s) => Json::String(s.clone()),
        Value::Array(items) => Json::Array(items.iter().map(json_value).collect()),
        Value::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(name, value)| (name.clone(), json_value(value)))
                .collect(),
        ),
    }
}

/// [`encode_yaml`] for a value whose numbers can be larger than those of `serde_json`.
pub(super) fn json_yaml(value: &Json) -> String {
    if let Some(empty) = yaml_inline_empty(value) {
        return format!("{empty}\n");
    }
    let mut out = String::new();
    match value {
        Json::Object(m) => write_yaml_map(m, 0, &mut out),
        Json::Array(a) => write_yaml_seq(a, 0, &mut out),
        other => {
            out.push_str(&yaml_scalar(other));
            out.push('\n');
        }
    }
    out
}

fn yaml_inline_empty(v: &Json) -> Option<&'static str> {
    match v {
        Json::Object(m) if m.is_empty() => Some("{}"),
        Json::Array(a) if a.is_empty() => Some("[]"),
        _ => None,
    }
}

fn write_yaml_map(map: &BTreeMap<String, Json>, indent: usize, out: &mut String) {
    for (i, (k, v)) in map.iter().enumerate() {
        // The first key of a mapping that is a sequence item is written
        // after the "- " by the caller; every other key gets the indent.
        if i > 0 || !out.ends_with("- ") {
            out.push_str(&" ".repeat(indent));
        }
        out.push_str(&yaml_string(k));
        out.push(':');
        write_yaml_value_after_key(v, indent, out);
    }
}

fn write_yaml_value_after_key(v: &Json, indent: usize, out: &mut String) {
    if let Some(e) = yaml_inline_empty(v) {
        out.push(' ');
        out.push_str(e);
        out.push('\n');
        return;
    }
    match v {
        Json::Object(m) => {
            out.push('\n');
            write_yaml_map(m, indent + 2, out);
        }
        // libyaml writes a sequence that is a mapping value at the
        // mapping's own indent ("indentless" sequence).
        Json::Array(a) => {
            out.push('\n');
            write_yaml_seq(a, indent, out);
        }
        other => {
            out.push(' ');
            out.push_str(&yaml_scalar(other));
            out.push('\n');
        }
    }
}

fn write_yaml_seq(items: &[Json], indent: usize, out: &mut String) {
    for v in items {
        out.push_str(&" ".repeat(indent));
        out.push_str("- ");
        if let Some(e) = yaml_inline_empty(v) {
            out.push_str(e);
            out.push('\n');
            continue;
        }
        match v {
            Json::Object(m) => write_yaml_map(m, indent + 2, out),
            Json::Array(a) => {
                // "- - x": the nested sequence starts on the same line.
                let mut nested = String::new();
                write_yaml_seq(a, indent + 2, &mut nested);
                out.push_str(nested.trim_start());
            }
            other => {
                out.push_str(&yaml_scalar(other));
                out.push('\n');
            }
        }
    }
}

fn yaml_scalar(v: &Json) -> String {
    match v {
        Json::Null => "null".to_string(),
        Json::Bool(b) => b.to_string(),
        Json::Number(n) => n.clone(),
        Json::String(s) => yaml_string(s),
        _ => unreachable!("containers are handled by the callers"),
    }
}

/// `Data.Yaml` string style: a string that would read back as another type
/// (`isSpecialString`: the YAML 1.1 booleans/nulls, or anything
/// `textToScientific` parses) is single-quoted; otherwise libyaml decides,
/// writing it plain when its scalar analysis allows that, else single-quoted.
fn yaml_string(s: &str) -> String {
    if s.is_empty() || is_special_string(s) || !libyaml_plain_allowed(s) {
        format!("'{}'", s.replace('\'', "''"))
    } else {
        s.to_string()
    }
}

fn is_special_string(s: &str) -> bool {
    const SPECIAL: &[&str] = &[
        "y", "Y", "yes", "Yes", "YES", "n", "N", "no", "No", "NO", "true", "True", "TRUE", "false",
        "False", "FALSE", "on", "On", "ON", "off", "Off", "OFF", "null", "Null", "NULL", "~", "*",
    ];
    SPECIAL.contains(&s) || is_numeric(s)
}

/// `textToScientific`: `"0x" hexadecimal <|> "0o" octal <|> scientific`,
/// followed by end of input.
fn is_numeric(s: &str) -> bool {
    if let Some(h) = s.strip_prefix("0x") {
        return !h.is_empty() && h.chars().all(|c| c.is_ascii_hexdigit());
    }
    if let Some(o) = s.strip_prefix("0o") {
        return !o.is_empty() && o.chars().all(|c| ('0'..='7').contains(&c));
    }
    let b = s.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let digits = |i: &mut usize| {
        let start = *i;
        while *i < b.len() && b[*i].is_ascii_digit() {
            *i += 1;
        }
        *i > start
    };
    if !digits(&mut i) {
        return false;
    }
    if i < b.len() && b[i] == b'.' {
        let mut j = i + 1;
        if digits(&mut j) {
            i = j;
        } else {
            return false;
        }
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        if digits(&mut j) {
            i = j;
        } else {
            return false;
        }
    }
    i == b.len()
}

/// The block-context part of libyaml's `yaml_emitter_analyze_scalar`.
fn libyaml_plain_allowed(s: &str) -> bool {
    if s.starts_with("---") || s.starts_with("...") {
        return false;
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.first().is_some_and(|c| *c == ' ') || chars.last().is_some_and(|c| *c == ' ') {
        return false;
    }
    for (i, &c) in chars.iter().enumerate() {
        let next_blank = chars.get(i + 1).is_none_or(|n| *n == ' ' || *n == '\t');
        let prev_blank = i > 0 && (chars[i - 1] == ' ' || chars[i - 1] == '\t');
        if c.is_control() || !(c.is_ascii() || c as u32 >= 0xa0) {
            return false;
        }
        if i == 0 {
            if "#,[]{}&*!|>'\"%@`".contains(c) {
                return false;
            }
            if (c == '?' || c == ':' || c == '-') && next_blank {
                return false;
            }
        } else {
            if c == ':' && next_blank {
                return false;
            }
            if c == '#' && prev_blank {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn yaml_quotes_numeric_looking_hex() {
        assert_eq!(
            yaml_string("0000000000000000000000000000000000000000000000000000000000000001"),
            "'0000000000000000000000000000000000000000000000000000000000000001'"
        );
        assert_eq!(yaml_string("1f32"), "1f32");
        assert_eq!(yaml_string("1e5"), "'1e5'");
        assert_eq!(yaml_string("1/20"), "1/20");
        assert_eq!(
            yaml_string("https://example.com/a.json"),
            "https://example.com/a.json"
        );
        assert_eq!(yaml_string("null"), "'null'");
        assert_eq!(yaml_string(""), "''");
    }

    #[test]
    fn json_sorts_keys_and_indents_four() {
        let v = json!({"b": [], "a": {"z": 1, "DRep": null}});
        assert_eq!(
            encode_json(&v),
            "{\n    \"a\": {\n        \"DRep\": null,\n        \"z\": 1\n    },\n    \"b\": []\n}"
        );
    }

    /// What cardano-cli 11.7.0.0 prints for a UTxO set and a list of DReps without entries.
    #[test]
    fn yaml_of_an_empty_map_or_list_is_one_line() {
        assert_eq!(encode_yaml(&json!({})), "{}\n");
        assert_eq!(encode_yaml(&json!([])), "[]\n");
    }

    #[test]
    fn yaml_indentless_sequences_and_nested_maps() {
        let v = json!({"k": {"owners": ["ab"], "relays": [{"m": {"dnsName": "x"}}], "e": []}});
        assert_eq!(
            encode_yaml(&v),
            "k:\n  e: []\n  owners:\n  - ab\n  relays:\n  - m:\n      dnsName: x\n"
        );
    }
}
