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

use super::ledger_json::{self, Drain};
use super::tx_metadata::Json;
use super::{terminal, yaml_text};
use anyhow::Context;
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;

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

/// aeson's string escaping: `"`, `\`, `\n`, `\r` and `\t`, and the other control
/// characters below U+0020 as `\u00xx`; everything else verbatim (UTF-8), but for U+007F to
/// U+009F: see [`terminal::printable_json`].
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
            c if c.is_control() => out.push_str(&terminal::json_escape(c)),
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
    let mut out = String::new();
    write_yaml(value, &mut out, &mut |_| Ok(())).expect("no output to fail");
    out
}

/// What the `view` commands print, in the format of cardano-cli: the JSON ends without a line break.
pub(super) fn shown(value: &Json, yaml: bool) -> String {
    match yaml {
        true => json_yaml(value),
        false => ledger_json::pretty(value),
    }
}

/// Write `shown` to the file, or print it.
pub(super) fn write(shown: &str, out_file: Option<&Path>) -> anyhow::Result<()> {
    let Some(path) = out_file else {
        let mut stdout = io::stdout().lock();
        stdout.write_all(terminal::printable_json(shown).as_bytes())?;
        return Ok(stdout.flush()?);
    };
    std::fs::write(path, shown).with_context(|| format!("failed to write '{}'", path.display()))
}

/// Append `value` to `out`, see [`json_yaml`].
pub(super) fn write_yaml(value: &Json, out: &mut String, drain: &mut Drain<'_>) -> io::Result<()> {
    if let Some(empty) = yaml_inline_empty(value) {
        out.push_str(empty);
        out.push('\n');
        return Ok(());
    }
    match value {
        Json::Object(m) => write_yaml_map(m, 0, out, drain)?,
        Json::Array(a) => write_yaml_seq(a, 0, out, drain)?,
        other => write_yaml_scalar(other, 2, out),
    }
    Ok(())
}

fn yaml_inline_empty(v: &Json) -> Option<&'static str> {
    match v {
        Json::Object(m) if m.is_empty() => Some("{}"),
        Json::Array(a) if a.is_empty() => Some("[]"),
        _ => None,
    }
}

fn write_yaml_map(
    map: &BTreeMap<String, Json>,
    indent: usize,
    out: &mut String,
    drain: &mut Drain<'_>,
) -> io::Result<()> {
    for (i, (k, v)) in map.iter().enumerate() {
        // The first key of a mapping that is a sequence item is written
        // after the "- " by the caller; every other key gets the indent.
        if i > 0 || !out.ends_with("- ") {
            out.push_str(&" ".repeat(indent));
        }
        yaml_text::write(k, indent + 2, out);
        out.push(':');
        write_yaml_value_after_key(v, indent, out, drain)?;
        drain(out)?;
    }
    Ok(())
}

fn write_yaml_value_after_key(
    v: &Json,
    indent: usize,
    out: &mut String,
    drain: &mut Drain<'_>,
) -> io::Result<()> {
    if let Some(e) = yaml_inline_empty(v) {
        out.push(' ');
        out.push_str(e);
        out.push('\n');
        return Ok(());
    }
    match v {
        Json::Object(m) => {
            out.push('\n');
            write_yaml_map(m, indent + 2, out, drain)?;
        }
        // libyaml writes a sequence that is a mapping value at the
        // mapping's own indent ("indentless" sequence).
        Json::Array(a) => {
            out.push('\n');
            write_yaml_seq(a, indent, out, drain)?;
        }
        other => {
            out.push(' ');
            write_yaml_scalar(other, indent + 2, out);
        }
    }
    Ok(())
}

fn write_yaml_seq(
    items: &[Json],
    indent: usize,
    out: &mut String,
    drain: &mut Drain<'_>,
) -> io::Result<()> {
    for (i, v) in items.iter().enumerate() {
        // "- - x": the first item of a nested sequence starts on the same line.
        if i > 0 || !out.ends_with("- ") {
            out.push_str(&" ".repeat(indent));
        }
        out.push_str("- ");
        if let Some(e) = yaml_inline_empty(v) {
            out.push_str(e);
            out.push('\n');
            continue;
        }
        match v {
            Json::Object(m) => write_yaml_map(m, indent + 2, out, drain)?,
            Json::Array(a) => write_yaml_seq(a, indent + 2, out, drain)?,
            other => write_yaml_scalar(other, indent + 2, out),
        }
        drain(out)?;
    }
    Ok(())
}

fn write_yaml_scalar(v: &Json, indent: usize, out: &mut String) {
    match v {
        Json::Null => out.push_str("null"),
        Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Json::Number(n) => out.push_str(n),
        Json::String(s) => {
            yaml_text::write(s, indent, out);
            return yaml_text::end_line(s, out);
        }
        _ => unreachable!("containers are handled by the callers"),
    }
    out.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn yaml_string(s: &str) -> String {
        let mut out = String::new();
        yaml_text::write(s, 2, &mut out);
        out
    }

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
