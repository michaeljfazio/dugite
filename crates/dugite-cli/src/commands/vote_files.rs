//! `--vote-file`: the votes of all files in one `VotingProcedures`, as cardano-cli writes it.

use anyhow::{bail, Context, Result};
use minicbor::Decoder;
use std::collections::BTreeMap;
use std::path::Path;

/// The CBOR in a vote file, a text envelope.
pub(crate) fn read(path: &Path) -> Result<Vec<u8>> {
    let name = path.display();
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read vote file '{name}'"))?;
    let envelope: serde_json::Value = serde_json::from_str(&content)
        .with_context(|| format!("Invalid JSON in vote file '{name}'"))?;
    let kind = envelope["type"].as_str().unwrap_or("");
    // cardano-cli 11.7 and `governance vote create` write "Governance voting procedures".
    let lower = kind.to_ascii_lowercase();
    if !lower.contains("vote") && !lower.contains("voting") {
        bail!("Expected a vote file but got type '{kind}' in '{name}'");
    }
    let cbor = envelope["cborHex"]
        .as_str()
        .with_context(|| format!("Missing cborHex in '{name}'"))?;
    hex::decode(cbor).with_context(|| format!("Invalid hex in vote file '{name}'"))
}

/// `{voter => {action id => procedure}}` of all `files`, each of which has that form.
///
/// Two votes of a voter on the same action are refused, as in cardano-cli.
pub(crate) fn merge(files: &[Vec<u8>]) -> Result<Vec<u8>> {
    // A `Voter` sorts by kind, and in a kind the scripts are before the keys
    // (`Conway/Governance/Procedures.hs`, `Credential.hs`). An action id sorts by its bytes.
    type Votes = BTreeMap<Vec<u8>, Vec<u8>>;
    let mut voters: BTreeMap<(usize, Vec<u8>), Votes> = BTreeMap::new();
    for file in files {
        let mut decoder = Decoder::new(file);
        for (voter, votes) in entries(&mut decoder).context("not a map of votes")? {
            let kind = Decoder::new(&voter)
                .array()
                .and_then(|_| Decoder::new(&voter[1..]).u8())
                .ok()
                .and_then(|tag| [1, 0, 3, 2, 4].iter().position(|t| *t == tag))
                .context("not a voter in a vote file")?;
            let merged = voters.entry((kind, voter)).or_default();
            for (action, procedure) in entries(&mut Decoder::new(&votes))? {
                if let Some(action) = merged
                    .insert(action.clone(), procedure)
                    .is_some()
                    .then_some(action)
                {
                    bail!(
                        "the vote files have two votes of the same voter on the action {}",
                        hex::encode(action)
                    );
                }
            }
        }
        if decoder.position() != file.len() {
            bail!("a vote file has bytes after its votes");
        }
    }
    let voters = voters
        .into_iter()
        .map(|((_, voter), votes)| (voter, map(votes.into_iter())));
    Ok(map(voters))
}

/// The entries of the map at the decoder, each as its bytes.
fn entries(decoder: &mut Decoder) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let length = decoder.map()?;
    let mut entries = Vec::new();
    let mut item = |decoder: &mut Decoder| -> Result<Vec<u8>> {
        let start = decoder.position();
        decoder.skip()?;
        Ok(decoder.input()[start..decoder.position()].to_vec())
    };
    loop {
        match length {
            Some(length) if entries.len() as u64 == length => return Ok(entries),
            None if decoder.datatype()? == minicbor::data::Type::Break => {
                decoder.skip()?;
                return Ok(entries);
            }
            _ => entries.push((item(decoder)?, item(decoder)?)),
        }
    }
}

/// A map as the ledger writes it: without a length if it has more than 23 entries.
fn map(entries: impl ExactSizeIterator<Item = (Vec<u8>, Vec<u8>)>) -> Vec<u8> {
    let count = entries.len();
    let long = count > 23;
    let mut cbor = vec![if long { 0xbf } else { 0xa0 | count as u8 }];
    for (key, value) in entries {
        cbor.extend(key);
        cbor.extend(value);
    }
    if long {
        cbor.push(0xff);
    }
    cbor
}
