//! `query committee-state`: the node's `CommitteeMembersState`, written as
//! cardano-cli 11.7.0.0 writes it (`Json.encodeJson committeeState`,
//! `EraBased/Query/Run.hs`): the `ToJSON` instances of cardano-ledger
//! 8af7a3a915 `Api/State/Query/Governance.hs`, keys sorted, 4-space indent.

use anyhow::{bail, ensure, Context, Result};
use minicbor::Decoder;
use serde::Serialize;
use serde_json::value::RawValue;
use serde_json::{json, Map, Value};

use super::tx_metadata::{aeson_encode, Json};

#[derive(Serialize)]
struct CommitteeMembersState {
    committee: Map<String, Value>,
    epoch: u64,
    threshold: Option<Threshold>,
}

/// `ToJSON (BoundedRatio b Word64)` (cardano-ledger `BaseTypes.hs`): a number
/// when the decimal expansion ends within 19 places, else the fraction.
#[derive(Serialize)]
#[serde(untagged)]
enum Threshold {
    Number(Box<RawValue>),
    Fraction { denominator: u64, numerator: u64 },
}

/// The JSON cardano-cli prints for a `GetCommitteeMembersState` reply
/// (`MsgResult [4, [result]]`).
pub(super) fn render(reply: &[u8]) -> Result<String> {
    let d = &mut Decoder::new(reply);
    ensure!(d.array()? == Some(2), "malformed MsgResult");
    let tag = d.u32()?;
    ensure!(tag == 4, "expected MsgResult tag 4, got {tag}");
    ensure!(d.array()? == Some(1), "the query is not for the node's era");
    ensure!(d.array()? == Some(3), "malformed CommitteeMembersState");

    let mut committee = Map::new();
    let len = d.map()?;
    let mut read = 0;
    while more(d, len, read)? {
        let (kind, hash) = credential(d)?;
        ensure!(d.array()? == Some(4), "malformed CommitteeMemberState");
        let hot = hot_credential_status(d)?;
        let status = match d.u64()? {
            0 => "Active",
            1 => "Expired",
            2 => "Unrecognized",
            other => bail!("unknown MemberStatus {other}"),
        };
        let expiration = maybe(d, |d| Ok(d.u64()?))?;
        let next = next_epoch_change(d)?;
        committee.insert(
            format!("{kind}-{hash}"),
            json!({
                "expiration": expiration,
                "hotCredsAuthStatus": hot,
                "nextEpochChange": next,
                "status": status,
            }),
        );
        read += 1;
    }
    let threshold = maybe(d, threshold)?;
    let epoch = d.u64()?;
    ensure!(d.position() == reply.len(), "trailing bytes in the reply");

    let state = CommitteeMembersState {
        committee,
        epoch,
        threshold,
    };
    let mut out = Vec::new();
    let indent = serde_json::ser::PrettyFormatter::with_indent(b"    ");
    state.serialize(&mut serde_json::Serializer::with_formatter(
        &mut out, indent,
    ))?;
    Ok(String::from_utf8(out)?)
}

/// Whether another entry of a definite or indefinite container follows; reads
/// the break of an indefinite one.
fn more(d: &mut Decoder<'_>, len: Option<u64>, read: u64) -> Result<bool> {
    match len {
        Some(len) => Ok(read < len),
        None if d.datatype()? == minicbor::data::Type::Break => {
            d.set_position(d.position() + 1);
            Ok(false)
        }
        None => Ok(true),
    }
}

/// `Maybe a`: an array of none or one.
fn maybe<T>(
    d: &mut Decoder<'_>,
    item: impl FnOnce(&mut Decoder<'_>) -> Result<T>,
) -> Result<Option<T>> {
    match d.array()? {
        Some(0) => Ok(None),
        Some(1) => item(d).map(Some),
        other => bail!("malformed Maybe: {other:?}"),
    }
}

/// `Credential`: `[0, keyHash]` or `[1, scriptHash]`.
fn credential(d: &mut Decoder<'_>) -> Result<(&'static str, String)> {
    ensure!(d.array()? == Some(2), "malformed credential");
    let kind = match d.u64()? {
        0 => "keyHash",
        1 => "scriptHash",
        other => bail!("unknown credential type {other}"),
    };
    Ok((kind, hex::encode(d.bytes()?)))
}

fn hot_credential_status(d: &mut Decoder<'_>) -> Result<Value> {
    let len = d.array()?.context("indefinite HotCredAuthStatus")?;
    Ok(match (d.u64()?, len) {
        (0, 2) => {
            let (kind, hash) = credential(d)?;
            json!({ "contents": { kind: hash }, "tag": "MemberAuthorized" })
        }
        (1, 1) => json!({ "tag": "MemberNotAuthorized" }),
        (2, 2) => {
            let anchor = maybe(d, |d| {
                ensure!(d.array()? == Some(2), "malformed Anchor");
                let url = d.str()?.to_string();
                Ok(json!({ "dataHash": hex::encode(d.bytes()?), "url": url }))
            })?;
            json!({ "contents": anchor, "tag": "MemberResigned" })
        }
        (tag, len) => bail!("unknown HotCredAuthStatus {tag} of length {len}"),
    })
}

fn next_epoch_change(d: &mut Decoder<'_>) -> Result<Value> {
    let len = d.array()?.context("indefinite NextEpochChange")?;
    Ok(match (d.u64()?, len) {
        (0, 1) => json!({ "tag": "ToBeEnacted" }),
        (1, 1) => json!({ "tag": "ToBeRemoved" }),
        (2, 1) => json!({ "tag": "NoChangeExpected" }),
        (3, 1) => json!({ "tag": "ToBeExpired" }),
        (4, 2) => json!({ "contents": d.u64()?, "tag": "TermAdjusted" }),
        (tag, len) => bail!("unknown NextEpochChange {tag} of length {len}"),
    })
}

/// `UnitInterval`: `tag(30) [numerator, denominator]`.
fn threshold(d: &mut Decoder<'_>) -> Result<Threshold> {
    ensure!(d.tag()?.as_u64() == 30, "the threshold is not a ratio");
    ensure!(d.array()? == Some(2), "malformed ratio");
    let (numerator, denominator) = (d.u64()?, d.u64()?);
    ensure!(
        denominator != 0 && numerator <= denominator,
        "the threshold {numerator}/{denominator} is not a unit interval"
    );
    let (mut a, mut b) = (numerator, denominator);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    let (numerator, denominator) = (numerator / a, denominator / a);
    for places in 0..=18u32 {
        let scale = 10u128.pow(places);
        if scale % u128::from(denominator) != 0 {
            continue;
        }
        let digits = u128::from(numerator) * (scale / u128::from(denominator));
        let literal = match places {
            0 => digits.to_string(),
            _ => format!(
                "{}.{:0width$}",
                digits / scale,
                digits % scale,
                width = places as usize
            ),
        };
        let number = aeson_encode(&Json::Number(literal));
        return Ok(Threshold::Number(RawValue::from_string(number)?));
    }
    Ok(Threshold::Fraction {
        denominator,
        numerator,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered_threshold(numerator: u8, denominator: u8) -> String {
        let cbor = [0xd8, 0x1e, 0x82, 0x18, numerator, 0x18, denominator];
        serde_json::to_string(&threshold(&mut Decoder::new(&cbor)).unwrap()).unwrap()
    }

    /// aeson writes a number below 0.1 in exponent form.
    #[test]
    fn a_threshold_is_written_as_aeson_writes_the_bounded_ratio() {
        for (n, d, want) in [
            (1, 2, "0.5"),
            (51, 100, "0.51"),
            (1, 20, "5.0e-2"),
            (1, 1, "1"),
            (0, 3, "0"),
            (4, 6, r#"{"denominator":3,"numerator":2}"#),
        ] {
            assert_eq!(rendered_threshold(n, d), want, "{n}/{d}");
        }
    }

    /// cardano-cli 11.7.0.0 writes at most 18 decimal places.
    #[test]
    fn a_threshold_of_19_decimal_places_is_written_as_a_fraction() {
        let mut cbor = vec![0xd8, 0x1e, 0x82];
        for n in [1_000_000_000_000_000_001, 10_000_000_000_000_000_000u64] {
            cbor.push(0x1b);
            cbor.extend(n.to_be_bytes());
        }
        assert_eq!(
            serde_json::to_string(&threshold(&mut Decoder::new(&cbor)).unwrap()).unwrap(),
            r#"{"denominator":10000000000000000000,"numerator":1000000000000000001}"#
        );
    }
}
