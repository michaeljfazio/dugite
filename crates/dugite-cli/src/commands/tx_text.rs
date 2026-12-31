//! What `transaction view` prints of a transaction body, for someone who reads it before signing:
//! every entry of the body and of the bodies of its sub-transactions. An entry that has no
//! description here is printed as CBOR.

use super::cert_view::{self, CertEra};
use super::gov_state::procedure;
use super::ledger_json::{account, anchor, credential, fields, hash, nullable, pretty};
use super::min_fee::{elements, entries, pairs};
use super::terminal::{printable_json, printable_line};
use super::tx_file::{TxEra, SUB_TRANSACTIONS};
use super::tx_metadata::Json;
use super::tx_view::voter;
use super::utxo_output::address_text;
use anyhow::{bail, ensure, Context, Result};
use dugite_primitives::address::Address;
use dugite_primitives::hash::{blake2b_224_tagged, blake2b_256};
use minicbor::data::Type;
use minicbor::Decoder;
use std::fmt::Write;

/// With all six decimals. Not by way of a float, which has not the digits for every amount.
fn ada(lovelace: u64) -> String {
    format!("{}.{:06}", lovelace / 1_000_000, lovelace % 1_000_000)
}

pub(super) fn describe_body(era: TxEra, body: &[u8]) -> Result<String> {
    let mut text = String::new();
    for (key, value) in entries(body)? {
        describe_entry(&mut text, era, key, value).with_context(|| format!("field {key}"))?;
    }
    Ok(text)
}

fn describe_entry(text: &mut String, era: TxEra, key: u64, value: &[u8]) -> Result<()> {
    let slot = || whole(value, |d| Ok(d.u64()?));
    let bytes = || whole(value, |d| Ok(hex::encode(d.bytes()?)));
    match key {
        0 => inputs(text, "Inputs", value)?,
        1 => {
            let outputs = elements(value)?;
            writeln!(text, "Outputs ({}):", outputs.len())?;
            for (index, output) in outputs.into_iter().enumerate() {
                writeln!(text, "  [{index}] {}", describe_output(output)?)?;
            }
        }
        2 => writeln!(text, "Fee: {}", lovelace(value)?)?,
        3 => writeln!(text, "TTL: slot {}", slot()?)?,
        4 => {
            let certificates = elements(value)?;
            writeln!(text, "Certificates ({}):", certificates.len())?;
            let era = match era {
                TxEra::Conway => CertEra::Conway,
                TxEra::Dijkstra => CertEra::Dijkstra,
            };
            for certificate in certificates {
                let (name, parts) = cert_view::render(certificate, era)?;
                let parts = parts.to_string();
                writeln!(text, "  {name}: {}", printable_json(&parts))?;
            }
        }
        5 => amounts(text, "Withdrawals", value)?,
        7 => writeln!(text, "Auxiliary data hash: {}", bytes()?)?,
        8 => writeln!(text, "Valid from: slot {}", slot()?)?,
        9 => {
            let policies = pairs(value)?;
            writeln!(text, "Mint ({} policies):", policies.len())?;
            for (token, quantity) in tokens(value)? {
                writeln!(text, "  {token} {quantity:+}")?;
            }
        }
        11 => writeln!(text, "Script data hash: {}", bytes()?)?,
        13 => inputs(text, "Collateral inputs", value)?,
        14 => {
            let signers = elements(value)?;
            let title = match era {
                TxEra::Conway => "Required signers",
                TxEra::Dijkstra => "Guards",
            };
            writeln!(text, "{title} ({}):", signers.len())?;
            for signer in signers {
                // In Dijkstra a credential
                let signer = match era {
                    TxEra::Conway => whole(signer, hash::<28>)?,
                    TxEra::Dijkstra => whole(signer, credential)?.text(),
                };
                writeln!(text, "  {signer}")?;
            }
        }
        15 => {
            let network = match whole(value, |d| Ok(d.u64()?))? {
                0 => "0 (testnet)".to_string(),
                1 => "1 (mainnet)".to_string(),
                other => other.to_string(),
            };
            writeln!(text, "Network: {network}")?;
        }
        16 => writeln!(text, "Collateral return: {}", describe_output(value)?)?,
        17 => writeln!(text, "Total collateral: {}", lovelace(value)?)?,
        18 => inputs(text, "Reference inputs", value)?,
        19 => votes(text, value)?,
        20 => {
            let proposals = elements(value)?;
            writeln!(text, "Proposals ({}):", proposals.len())?;
            for proposal in proposals {
                let shown = whole(proposal, |d| procedure(d, era.index() as u8))?;
                let Json::Object(shown) = shown else {
                    bail!("a proposal is an object");
                };
                let [deposit, to, ..] = elements(proposal)?[..] else {
                    bail!("a proposal has four parts");
                };
                writeln!(
                    text,
                    "  deposit {}, returned to {}",
                    lovelace(deposit)?,
                    stake(to)?
                )?;
                writeln!(text, "    action: {}", one_line(&shown["govAction"])?)?;
                writeln!(text, "    anchor: {}", one_line(&shown["anchor"])?)?;
            }
        }
        21 => writeln!(text, "Treasury value: {}", lovelace(value)?)?,
        22 => writeln!(text, "Treasury donation: {}", lovelace(value)?)?,
        SUB_TRANSACTIONS => {
            let subs = elements(value)?;
            writeln!(text, "Sub-transactions ({}):", subs.len())?;
            for sub in subs {
                let body = *elements(sub)?
                    .first()
                    .context("a sub-transaction has no body")?;
                writeln!(text, "  {}", blake2b_256(body))?;
                for line in describe_body(era, body)?.lines() {
                    writeln!(text, "    {line}")?;
                }
            }
        }
        24 => {
            let guards = pairs(value)?;
            let title = "Guards that the top level must have";
            writeln!(text, "{title} ({}):", guards.len())?;
            for (guard, datum) in guards {
                let guard = whole(guard, credential)?.text();
                match datum {
                    [0xf6] => writeln!(text, "  {guard}")?,
                    datum => writeln!(text, "  {guard}, datum {}", hex::encode(datum))?,
                }
            }
        }
        25 => amounts(text, "Direct deposits", value)?,
        26 => intervals(text, "Account balances", value)?,
        27 => intervals(text, "Account balances at the start", value)?,
        _ => writeln!(text, "Unknown field {key}: {}", hex::encode(value))?,
    }
    Ok(())
}

/// What `read` makes of all of `cbor`.
fn whole<'a, T>(cbor: &'a [u8], read: impl FnOnce(&mut Decoder<'a>) -> Result<T>) -> Result<T> {
    let mut d = Decoder::new(cbor);
    let value = read(&mut d)?;
    ensure!(d.position() == cbor.len(), "more CBOR than expected");
    Ok(value)
}

fn lovelace(cbor: &[u8]) -> Result<String> {
    let coin = whole(cbor, |d| Ok(d.u64()?))?;
    Ok(format!("{coin} lovelace ({} ADA)", ada(coin)))
}

/// A stake address
fn stake(cbor: &[u8]) -> Result<String> {
    whole(cbor, account)?;
    cert_view::reward_account_bech32(whole(cbor, |d| Ok(d.bytes()?))?)
}

/// The JSON on one line, without control characters.
fn one_line(json: &Json) -> Result<String> {
    let json: serde_json::Value = serde_json::from_str(&pretty(json))?;
    Ok(printable_json(&json.to_string()).into_owned())
}

fn inputs(text: &mut String, title: &str, inputs: &[u8]) -> Result<()> {
    let inputs = elements(inputs)?;
    writeln!(text, "{title} ({}):", inputs.len())?;
    for input in inputs {
        let input = whole(input, |d| {
            fields(d, 2, "input")?;
            Ok(format!("{}#{}", hash::<32>(d)?, d.u64()?))
        })?;
        writeln!(text, "  {input}")?;
    }
    Ok(())
}

/// Stake addresses with an amount each
fn amounts(text: &mut String, title: &str, amounts: &[u8]) -> Result<()> {
    let amounts = pairs(amounts)?;
    writeln!(text, "{title} ({}):", amounts.len())?;
    for (address, coin) in amounts {
        writeln!(text, "  {} {}", stake(address)?, lovelace(coin)?)?;
    }
    Ok(())
}

/// Stake addresses with a condition for the balance of each: the amount, or `[at least, less than]`
fn intervals(text: &mut String, title: &str, intervals: &[u8]) -> Result<()> {
    let intervals = pairs(intervals)?;
    writeln!(text, "{title} ({}):", intervals.len())?;
    for (address, interval) in intervals {
        let condition = match elements(interval) {
            Err(_) => format!("exactly {}", lovelace(interval)?),
            Ok(bounds) => {
                let [lower, upper] = bounds[..] else {
                    bail!("an interval has two bounds");
                };
                let bound = |name: &str, bound: &[u8]| match bound {
                    [0xf6] => Ok(None),
                    bound => lovelace(bound).map(|coin| Some(format!("{name} {coin}"))),
                };
                let bounds = [bound("at least", lower)?, bound("less than", upper)?];
                let bounds: Vec<_> = bounds.into_iter().flatten().collect();
                ensure!(!bounds.is_empty(), "an interval has no bound");
                bounds.join(", ")
            }
        };
        writeln!(text, "  {} {condition}", stake(address)?)?;
    }
    Ok(())
}

fn votes(text: &mut String, votes: &[u8]) -> Result<()> {
    let voters = pairs(votes)?;
    writeln!(text, "Votes ({} voters):", voters.len())?;
    for (who, votes) in voters {
        let (kind, who) = whole(who, voter)?;
        let kind = ["committee", "drep", "stakepool"][usize::from(kind)];
        for (action, vote) in pairs(votes)? {
            let action = whole(action, |d| {
                fields(d, 2, "governance action id")?;
                Ok(format!("{}#{}", hash::<32>(d)?, d.u16()?))
            })?;
            let (decision, anchor) = whole(vote, |d| {
                fields(d, 2, "vote")?;
                let decision = match d.u8()? {
                    0 => "no",
                    1 => "yes",
                    2 => "abstain",
                    other => bail!("unknown vote {other}"),
                };
                Ok((decision, nullable(d, anchor)?))
            })?;
            write!(text, "  {kind}-{} votes {decision} on {action}", who.text())?;
            if let Some(anchor) = anchor {
                write!(text, ", anchor {}", one_line(&anchor)?)?;
            }
            writeln!(text)?;
        }
    }
    Ok(())
}

/// `{policy: {name: quantity}}`: each token with its quantity
fn tokens(cbor: &[u8]) -> Result<Vec<(String, i128)>> {
    let mut tokens = Vec::new();
    for (policy, assets) in pairs(cbor)? {
        let policy = whole(policy, hash::<28>)?;
        for (name, quantity) in pairs(assets)? {
            let name = whole(name, |d| Ok(hex::encode(d.bytes()?)))?;
            let quantity = whole(quantity, |d| Ok(i128::from(d.int()?)))?;
            tokens.push((format!("{policy}.{name}"), quantity));
        }
    }
    Ok(tokens)
}

/// `{0: address, 1: value, 2: datum, 3: script}`, or `[address, value, datum hash]` as before
/// Babbage.
fn describe_output(output: &[u8]) -> Result<String> {
    let is_list = |value: &[u8]| -> Result<bool> {
        let kind = Decoder::new(value).datatype()?;
        Ok(matches!(kind, Type::Array | Type::ArrayIndef))
    };
    let old = is_list(output)?;
    let parts = match old {
        true => (0..).zip(elements(output)?).collect(),
        false => entries(output)?,
    };
    let part = |key| parts.iter().find(|(k, _)| *k == key).map(|(_, part)| *part);
    let address = part(0).context("an output has no address")?;
    let value = part(1).context("an output has no value")?;
    // `lovelace`, or `[lovelace, assets]`
    let (coin, tokens) = match is_list(value)? {
        true => {
            let [coin, assets] = elements(value)?[..] else {
                bail!("a value has two parts");
            };
            (coin, tokens(assets)?)
        }
        false => (value, Vec::new()),
    };
    let address = whole(address, |d| Ok(d.bytes()?))?;
    let address = match Address::from_bytes(address) {
        Ok(address) => address_text(&address)?,
        Err(_) => format!("unknown {}", hex::encode(address)),
    };
    let mut text = format!("{}\n      addr: {address}", lovelace(coin)?);
    for (token, quantity) in tokens {
        write!(text, "\n      token: {token} {quantity}")?;
    }
    for (key, part) in &parts {
        let shown = match key {
            0 | 1 => continue,
            2 if old => format!("datum hash: {}", whole(part, hash::<32>)?),
            2 => match elements(part)?[..] {
                [[0], datum] => format!("datum hash: {}", whole(datum, hash::<32>)?),
                [[1], datum] => format!("datum: {}", hex::encode(embedded(datum)?)),
                _ => bail!("unknown kind of datum"),
            },
            3 if !old => {
                let script = embedded(part)?;
                let [[kind], script] = elements(script)?[..] else {
                    bail!("a script has two parts");
                };
                let (name, hash) = match kind {
                    0 => ("native".to_string(), blake2b_224_tagged(0, script)),
                    version @ 1..=4 => {
                        let script = whole(script, |d| Ok(d.bytes()?))?;
                        let hash = blake2b_224_tagged(*version, script);
                        (format!("PlutusV{version}"), hash)
                    }
                    other => bail!("unknown kind of script {other}"),
                };
                format!("reference script: {name} {hash}")
            }
            _ => format!("unknown field {key}: {}", hex::encode(part)),
        };
        write!(text, "\n      {}", printable_line(&shown))?;
    }
    Ok(text)
}

/// The bytes in `24(bytes)`
fn embedded(cbor: &[u8]) -> Result<&[u8]> {
    whole(cbor, |d| {
        ensure!(d.tag()?.as_u64() == 24, "no embedded CBOR");
        Ok(d.bytes()?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(era: TxEra, body: &str) -> String {
        describe_body(era, &hex::decode(body).unwrap()).unwrap()
    }

    /// The value of each field of a Dijkstra body, and what is printed of it. The ledger's
    /// `bodyFields` (cardano-ledger 12.0.1 `Dijkstra/TxBody.hs`) knows no others.
    fn fields_of_dijkstra() -> Vec<(u64, String, String)> {
        let id = "11".repeat(32);
        let hash = "22".repeat(28);
        let input = format!("d90102818258 20{id}03").replace(' ', "");
        let to = format!("581de0{hash}");
        let stake = "stake_test1uq3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zygsw4fsh7";
        let address = "addr_test1vq3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zygswahgq5";
        let output = format!(
            "a4 00 581d60{hash} 01 82 05 a1 581c{hash} a1 4161 07 02 82 00 5820{id} \
             03 d818 48 82 01 45 4401020304"
        )
        .replace(' ', "");
        let script = blake2b_224_tagged(1, &hex::decode("4401020304").unwrap());
        let output_text = format!(
            "5 lovelace (0.000005 ADA)\n      addr: {address}\n      token: {hash}.61 7\n      \
             datum hash: {id}\n      reference script: PlutusV1 {script}\n"
        );
        let anchor = format!("82 6161 5820{id}").replace(' ', "");
        let anchor_text = format!("{{\"dataHash\":\"{id}\",\"url\":\"a\"}}");
        let sub = format!("a200{input}1819a1{to}09");
        let sub_id = blake2b_256(&hex::decode(&sub).unwrap());
        let list = |title: &str, line: String| format!("{title}:\n  {line}\n");
        vec![
            (0, input.clone(), list("Inputs (1)", format!("{id}#3"))),
            (
                1,
                format!("81{output}"),
                list("Outputs (1)", format!("[0] {}", output_text.trim_end())),
            ),
            (2, "05".into(), "Fee: 5 lovelace (0.000005 ADA)\n".into()),
            (3, "05".into(), "TTL: slot 5\n".into()),
            (
                4,
                format!("d90102818304581c{hash}05"),
                String::new(), // compared below
            ),
            (
                5,
                format!("a1{to}05"),
                list(
                    "Withdrawals (1)",
                    format!("{stake} 5 lovelace (0.000005 ADA)"),
                ),
            ),
            (
                7,
                format!("5820{id}"),
                format!("Auxiliary data hash: {id}\n"),
            ),
            (8, "05".into(), "Valid from: slot 5\n".into()),
            (
                9,
                format!("a1581c{hash}a1416126"),
                list("Mint (1 policies)", format!("{hash}.61 -7")),
            ),
            (11, format!("5820{id}"), format!("Script data hash: {id}\n")),
            (
                13,
                input.clone(),
                list("Collateral inputs (1)", format!("{id}#3")),
            ),
            (
                14,
                format!("818201581c{hash}"),
                list("Guards (1)", format!("scriptHash-{hash}")),
            ),
            (15, "00".into(), "Network: 0 (testnet)\n".into()),
            (
                16,
                output.clone(),
                format!("Collateral return: {output_text}"),
            ),
            (
                17,
                "05".into(),
                "Total collateral: 5 lovelace (0.000005 ADA)\n".into(),
            ),
            (
                18,
                input.clone(),
                list("Reference inputs (1)", format!("{id}#3")),
            ),
            (
                19,
                format!("a18202581c{hash}a1825820{id}038201{anchor}"),
                list(
                    "Votes (1 voters)",
                    format!("drep-keyHash-{hash} votes yes on {id}#3, anchor {anchor_text}"),
                ),
            ),
            (
                20,
                format!("818405{to}8106{anchor}"),
                list(
                    "Proposals (1)",
                    format!(
                        "deposit 5 lovelace (0.000005 ADA), returned to {stake}\n    action: \
                         {{\"tag\":\"InfoAction\"}}\n    anchor: {anchor_text}"
                    ),
                ),
            ),
            (
                21,
                "05".into(),
                "Treasury value: 5 lovelace (0.000005 ADA)\n".into(),
            ),
            (
                22,
                "05".into(),
                "Treasury donation: 5 lovelace (0.000005 ADA)\n".into(),
            ),
            (
                23,
                format!("8183{sub}a0f6"),
                list(
                    "Sub-transactions (1)",
                    format!(
                        "{sub_id}\n    Inputs (1):\n      {id}#3\n    Direct deposits (1):\n      \
                         {stake} 9 lovelace (0.000009 ADA)"
                    ),
                ),
            ),
            (
                24,
                format!("a28201581c{hash}058200581c{hash}f6"),
                list(
                    "Guards that the top level must have (2)",
                    format!("scriptHash-{hash}, datum 05\n  keyHash-{hash}"),
                ),
            ),
            (
                25,
                format!("a1{to}05"),
                list(
                    "Direct deposits (1)",
                    format!("{stake} 5 lovelace (0.000005 ADA)"),
                ),
            ),
            (
                26,
                format!("a1{to}820506"),
                list(
                    "Account balances (1)",
                    format!(
                        "{stake} at least 5 lovelace (0.000005 ADA), less than 6 lovelace \
                         (0.000006 ADA)"
                    ),
                ),
            ),
            (
                27,
                format!("a1{to}05"),
                list(
                    "Account balances at the start (1)",
                    format!("{stake} exactly 5 lovelace (0.000005 ADA)"),
                ),
            ),
        ]
    }

    fn body(key: u64, value: &str) -> String {
        format!(
            "a1{}{value}",
            hex::encode(dugite_serialization::encode_uint(key))
        )
    }

    #[test]
    fn each_field_is_described() {
        let fields = fields_of_dijkstra();
        let keys: Vec<u64> = fields.iter().map(|(key, ..)| *key).collect();
        // Those that the decoder of the node takes: 6, 10 and 12 are not in use.
        let used: Vec<u64> = (0..=27).filter(|key| ![6, 10, 12].contains(key)).collect();
        assert_eq!(keys, used);
        for (key, value, expected) in fields {
            let shown = text(TxEra::Dijkstra, &body(key, &value));
            if key == 4 {
                assert!(
                    shown.starts_with("Certificates (1):\n  Pool retirement: {"),
                    "{shown}"
                );
                assert!(shown.contains(&"22".repeat(28)), "{shown}");
            } else {
                assert_eq!(shown, expected, "field {key}");
            }
            assert!(!shown.contains("Unknown"), "{shown}");
        }
    }

    #[test]
    fn a_field_without_a_description_is_printed_as_cbor() {
        assert_eq!(
            text(TxEra::Dijkstra, &body(28, "8201f6")),
            "Unknown field 28: 8201f6\n"
        );
        assert_eq!(text(TxEra::Conway, &body(6, "05")), "Unknown field 6: 05\n");
        // Also in a sub-transaction and in an output.
        let sub = format!("8183{}a0f6", body(28, "05"));
        let shown = text(TxEra::Dijkstra, &body(23, &sub));
        assert!(shown.ends_with("\n    Unknown field 28: 05\n"), "{shown}");
        let output = format!("81a30058 1d60{}01050907", "22".repeat(28)).replace(' ', "");
        let shown = text(TxEra::Dijkstra, &body(1, &output));
        assert!(shown.ends_with("\n      unknown field 9: 07\n"), "{shown}");
    }

    /// The signers of Conway are hashes, and a URL cannot write to the terminal.
    #[test]
    fn conway_and_control_characters() {
        let hash = "22".repeat(28);
        let shown = text(TxEra::Conway, &body(14, &format!("81581c{hash}")));
        assert_eq!(shown, format!("Required signers (1):\n  {hash}\n"));
        let vote = format!(
            "a18204581c{hash}a1825820{id}0382028263 1b5b6d5820{id}",
            id = "11".repeat(32)
        )
        .replace(' ', "");
        let shown = text(TxEra::Conway, &body(19, &vote));
        assert!(
            shown.contains("\\u001b[m") && !shown.contains('\u{1b}'),
            "{shown}"
        );
    }
}
