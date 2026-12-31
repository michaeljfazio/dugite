//! Strict readers for the ledger values in a node's replies, and the JSON cardano-cli 11.7.0.0
//! writes for them: keys sorted, 4-space indent, no final newline.
//!
//! What a reader cannot read is an error, never an empty or a zero value. A number stays the text
//! it was read as, so an amount above 2^53 or a ratio is not rounded.

use anyhow::{anyhow, bail, ensure, Result};
use minicbor::data::Type;
use minicbor::Decoder;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};

use super::friendly::json_string;
use super::tx_metadata::{parse_json, Json};

pub(super) fn object<const N: usize>(fields: [(&str, Json); N]) -> Json {
    Json::Object(fields.map(|(name, value)| (name.to_string(), value)).into())
}

pub(super) fn string(text: impl Into<String>) -> Json {
    Json::String(text.into())
}

pub(super) fn number(n: impl std::fmt::Display) -> Json {
    Json::Number(n.to_string())
}

/// The value as cardano-cli prints it (aeson-pretty, `Cardano.CLI.Json.Encode`).
pub(super) fn pretty(value: &Json) -> String {
    let mut out = String::new();
    write(value, 0, &mut out, &mut |_| Ok(())).expect("no output to fail");
    out
}

/// Takes the finished part out of the text that a writer has made so far.
pub(super) type Drain<'a> = dyn FnMut(&mut String) -> io::Result<()> + 'a;

/// Write the text that `text` makes while it is being made. The state of mainnet gives several GB.
pub(super) fn stream(
    to: &mut dyn Write,
    text: impl FnOnce(&mut String, &mut Drain<'_>) -> io::Result<()>,
) -> io::Result<()> {
    const CHUNK: usize = 1 << 16;
    let mut out = String::new();
    text(&mut out, &mut |out: &mut String| {
        if out.len() >= CHUNK {
            // The YAML writer looks at the line that it is in.
            let line = out.rfind('\n').unwrap_or(0);
            to.write_all(&out.as_bytes()[..line])?;
            out.drain(..line);
        }
        Ok(())
    })?;
    to.write_all(out.as_bytes())?;
    to.flush()
}

/// Append `value` to `out`, see [`pretty`].
pub(super) fn write(
    value: &Json,
    indent: usize,
    out: &mut String,
    drain: &mut Drain<'_>,
) -> io::Result<()> {
    let line = |out: &mut String, first: bool, indent: usize| {
        out.push_str(if first { "\n" } else { ",\n" });
        out.push_str(&" ".repeat(indent));
    };
    let end = |out: &mut String, empty: bool, close: char| {
        if !empty {
            out.push('\n');
            out.push_str(&" ".repeat(indent));
        }
        out.push(close);
    };
    match value {
        Json::Null => out.push_str("null"),
        Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Json::Number(n) => out.push_str(&number_text(n)),
        Json::String(s) => out.push_str(&json_string(s)),
        Json::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                line(out, i == 0, indent + 4);
                write(item, indent + 4, out, drain)?;
                drain(out)?;
            }
            end(out, items.is_empty(), ']');
        }
        Json::Object(fields) => {
            out.push('{');
            for (i, (name, value)) in fields.iter().enumerate() {
                line(out, i == 0, indent + 4);
                out.push_str(&json_string(name));
                out.push_str(": ");
                write(value, indent + 4, out, drain)?;
                drain(out)?;
            }
            end(out, fields.is_empty(), '}');
        }
    }
    Ok(())
}

/// aeson-pretty (`NumberFormat` `Generic`) writes an integer beyond 10^19 with an exponent, and all
/// of its digits.
fn number_text(literal: &str) -> Cow<'_, str> {
    let digits = literal.strip_prefix('-').unwrap_or(literal);
    if digits.len() < 20
        || digits == "10000000000000000000"
        || !digits.bytes().all(|b| b.is_ascii_digit())
    {
        return literal.into();
    }
    let sign = &literal[..literal.len() - digits.len()];
    let (first, rest) = digits.split_at(1);
    let rest = match rest.trim_end_matches('0') {
        "" => "0",
        rest => rest,
    };
    format!("{sign}{first}.{rest}e{}", digits.len() - 1).into()
}

/// `read` of all that is left of the reply.
pub(super) fn whole<T>(
    mut d: Decoder<'_>,
    read: impl FnOnce(&mut Decoder<'_>) -> Result<T>,
) -> Result<T> {
    let value = read(&mut d)?;
    ensure!(
        d.position() == d.input().len(),
        "the reply goes on after its end"
    );
    Ok(value)
}

/// The array of the `len` fields of a `what`.
pub(super) fn fields(d: &mut Decoder<'_>, len: u64, what: &str) -> Result<()> {
    let got = d.array()?;
    ensure!(
        got == Some(len),
        "{what}: expected {len} fields, got {got:?}"
    );
    Ok(())
}

/// Whether a list or map with `left` entries to go (`None`: until a break) has another one.
/// The ledger writes both with a length up to 23 entries, and above without.
fn more(d: &mut Decoder<'_>, left: &mut Option<u64>) -> Result<bool> {
    match left {
        Some(0) => Ok(false),
        Some(n) => {
            *n -= 1;
            Ok(true)
        }
        None if d.datatype()? == Type::Break => {
            d.skip()?;
            Ok(false)
        }
        None => Ok(true),
    }
}

/// A `Seq` or list.
pub(super) fn list<T>(
    d: &mut Decoder<'_>,
    mut item: impl FnMut(&mut Decoder<'_>) -> Result<T>,
) -> Result<Vec<T>> {
    let mut left = d.array()?;
    let mut items = Vec::new();
    while more(d, &mut left)? {
        items.push(item(d)?);
    }
    Ok(items)
}

/// A `Set`: a list, with the tag 258 or (before protocol version 9) without. The ledger's decoder
/// refuses a repeated member, and a repeated key of a [`map`].
pub(super) fn set<T: Ord>(
    d: &mut Decoder<'_>,
    item: impl FnMut(&mut Decoder<'_>) -> Result<T>,
) -> Result<Vec<T>> {
    if d.datatype()? == Type::Tag {
        ensure!(d.tag()?.as_u64() == 258, "not a set");
    }
    let members = list(d, item)?;
    let distinct: BTreeSet<_> = members.iter().collect();
    ensure!(distinct.len() == members.len(), "a set with a member twice");
    Ok(members)
}

/// A `Map`; `entry` reads a key and its value.
pub(super) fn map<K: Ord, V>(
    d: &mut Decoder<'_>,
    mut entry: impl FnMut(&mut Decoder<'_>) -> Result<(K, V)>,
) -> Result<BTreeMap<K, V>> {
    let mut left = d.map()?;
    let mut entries = BTreeMap::new();
    while more(d, &mut left)? {
        let (key, value) = entry(d)?;
        ensure!(
            entries.insert(key, value).is_none(),
            "a map with a key twice"
        );
    }
    Ok(entries)
}

/// `Maybe a` as a list of none or one.
pub(super) fn maybe<T>(
    d: &mut Decoder<'_>,
    item: impl FnOnce(&mut Decoder<'_>) -> Result<T>,
) -> Result<Option<T>> {
    match d.array()? {
        Some(0) => Ok(None),
        Some(1) => item(d).map(Some),
        other => bail!("not a Maybe: {other:?}"),
    }
}

/// A value or `null` (`encodeNullMaybe`).
pub(super) fn nullable<T>(
    d: &mut Decoder<'_>,
    item: impl FnOnce(&mut Decoder<'_>) -> Result<T>,
) -> Result<Option<T>> {
    // The type decides: a read that fails has already moved past the null.
    if d.datatype()? == Type::Null {
        d.null()?;
        return Ok(None);
    }
    item(d).map(Some)
}

/// `None` as `null`.
pub(super) fn or_null(value: Option<Json>) -> Json {
    value.unwrap_or(Json::Null)
}

/// A hash of `N` bytes, in hex.
pub(super) fn hash<const N: usize>(d: &mut Decoder<'_>) -> Result<String> {
    Ok(hex::encode(hash_bytes::<N>(d)?))
}

/// A hash of `N` bytes.
pub(super) fn hash_bytes<const N: usize>(d: &mut Decoder<'_>) -> Result<Vec<u8>> {
    let bytes = d.bytes()?;
    ensure!(
        bytes.len() == N,
        "a hash of {} bytes instead of {N}",
        bytes.len()
    );
    Ok(bytes.to_vec())
}

/// A credential. The order is the ledger's: scripts before keys, then by hash.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Credential {
    is_key: bool,
    hash: String,
}

impl Credential {
    fn kind(&self) -> &'static str {
        if self.is_key {
            "keyHash"
        } else {
            "scriptHash"
        }
    }

    /// Whether it is a script, and the hash.
    pub(super) fn parts(&self) -> Result<(bool, [u8; 28])> {
        let mut hash = [0; 28];
        hex::decode_to_slice(&self.hash, &mut hash)?;
        Ok((!self.is_key, hash))
    }

    /// As the key of an object: `keyHash-<hash>` or `scriptHash-<hash>`.
    pub(super) fn text(&self) -> String {
        format!("{}-{}", self.kind(), self.hash)
    }

    pub(super) fn hash_json(&self) -> Json {
        string(self.hash.clone())
    }

    pub(super) fn json(&self) -> Json {
        object([(self.kind(), string(self.hash.clone()))])
    }
}

/// `[0, key hash]` or `[1, script hash]`.
pub(super) fn credential(d: &mut Decoder<'_>) -> Result<Credential> {
    fields(d, 2, "credential")?;
    let is_key = match d.u8()? {
        0 => true,
        1 => false,
        other => bail!("unknown credential type {other}"),
    };
    let hash = hash::<28>(d)?;
    Ok(Credential { is_key, hash })
}

/// A `DRep`, as a text.
pub(super) fn drep(d: &mut Decoder<'_>) -> Result<String> {
    let len = d.array()?;
    Ok(match (d.u8()?, len) {
        (0, Some(2)) => format!("drep-keyHash-{}", hash::<28>(d)?),
        (1, Some(2)) => format!("drep-scriptHash-{}", hash::<28>(d)?),
        (2, Some(1)) => "drep-alwaysAbstain".to_string(),
        (3, Some(1)) => "drep-alwaysNoConfidence".to_string(),
        other => bail!("not a DRep: {other:?}"),
    })
}

/// A stake address: whether it is mainnet's, and its credential.
pub(super) fn account(d: &mut Decoder<'_>) -> Result<(bool, Credential)> {
    match d.bytes()? {
        [header @ (0xe0 | 0xe1 | 0xf0 | 0xf1), hash @ ..] if hash.len() == 28 => Ok((
            header & 1 == 1,
            Credential {
                is_key: header & 0x10 == 0,
                hash: hex::encode(hash),
            },
        )),
        other => bail!("not a stake address: {}", hex::encode(other)),
    }
}

/// `[url, data hash]`.
pub(super) fn anchor(d: &mut Decoder<'_>) -> Result<Json> {
    fields(d, 2, "anchor")?;
    let url = string(d.str()?);
    Ok(object([("url", url), ("dataHash", string(hash::<32>(d)?))]))
}

/// A ratio from 0 to 1: `tag(30) [numerator, denominator]`.
pub(super) fn unit_interval(d: &mut Decoder<'_>) -> Result<Json> {
    ensure!(d.tag()?.as_u64() == 30, "not a ratio");
    fields(d, 2, "ratio")?;
    let (num, den) = (d.u64()?, d.u64()?);
    ensure!(den != 0 && num <= den, "{num}/{den} is not between 0 and 1");
    parsed(&dugite_network::pparams_json::bounded_ratio_json(num, den))
}

/// JSON text of this program's own as a value.
pub(super) fn parsed(text: &str) -> Result<Json> {
    parse_json(text).map_err(|e| anyhow!("{e}"))
}
