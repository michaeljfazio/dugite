//! `--vote-file`: the votes of all files in one `VotingProcedures`, as cardano-cli writes it.
//! Also the text envelope of `--proposal-file` and `--action-file`.

use anyhow::{anyhow, bail, ensure, Context, Result};
use dugite_primitives::credentials::Credential;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::redeemer_order::ledger_ordered_voters;
use dugite_primitives::transaction::{Anchor, GovActionId, Vote, Voter, VotingProcedure};
use minicbor::{data::Type, Decoder};
use std::collections::BTreeMap;
use std::path::Path;

type Votes = BTreeMap<GovActionId, VotingProcedure>;

pub(crate) const VOTES: &str = "Governance voting procedures";
pub(crate) const PROPOSAL: &str = "Governance proposal";

/// The CBOR in a vote file. A transaction has no use for one without votes.
pub(crate) fn read(path: &Path) -> Result<Vec<u8>> {
    let cbor = read_any(path)?;
    ensure!(cbor != [0xa0], "no votes in vote file '{}'", path.display());
    Ok(cbor)
}

/// The CBOR in a vote file, which may have no votes.
pub(crate) fn read_any(path: &Path) -> Result<Vec<u8>> {
    let cbor = envelope(path, "vote", VOTES)?;
    decode(&cbor).with_context(|| format!("Invalid votes in vote file '{}'", path.display()))?;
    Ok(cbor)
}

/// The CBOR in the file of a governance action.
pub(crate) fn read_proposal(path: &Path) -> Result<Vec<u8>> {
    envelope(path, "proposal", PROPOSAL)
}

/// The CBOR in a text envelope of the type `expected`.
fn envelope(path: &Path, what: &str, expected: &str) -> Result<Vec<u8>> {
    let name = path.display();
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read {what} file '{name}'"))?;
    let envelope: serde_json::Value = serde_json::from_str(&content)
        .with_context(|| format!("Invalid JSON in {what} file '{name}'"))?;
    // cardano-cli's reader of text envelopes needs it.
    ensure!(
        envelope["description"].is_string(),
        "'{name}' has no \"description\", which has to be a text, also an empty one"
    );
    let kind = envelope["type"].as_str().unwrap_or("");
    if kind != expected {
        bail!("Expected a {what} file, type '{expected}', but got type '{kind}' in '{name}'");
    }
    let cbor = envelope["cborHex"]
        .as_str()
        .with_context(|| format!("Missing cborHex in '{name}'"))?;
    hex::decode(cbor).with_context(|| format!("Invalid hex in {what} file '{name}'"))
}

/// `{voter => {action id => procedure}}` of all `files`, each of which has that form.
///
/// Two votes of a voter on the same action are refused, as in cardano-cli.
pub(crate) fn merge(files: &[Vec<u8>]) -> Result<Vec<u8>> {
    let mut merged: BTreeMap<Voter, Votes> = BTreeMap::new();
    for file in files {
        for (voter, votes) in decode(file)? {
            let of_voter = merged.entry(voter).or_default();
            for (action, procedure) in votes {
                let id = format!("{}#{}", action.transaction_id.to_hex(), action.action_index);
                if of_voter.insert(action, procedure).is_some() {
                    bail!("the vote files have two votes of the same voter on the action {id}");
                }
            }
        }
    }
    Ok(dugite_serialization::encode_voting_procedures(&merged))
}

/// For each of `files` the place of its first voter among the voters of all files, both in the
/// ledger's order.
pub(crate) fn first_voters(files: &[Vec<u8>]) -> Result<Vec<usize>> {
    let of_files: Vec<_> = files
        .iter()
        .map(|file| decode(file))
        .collect::<Result<_>>()?;
    let all: BTreeMap<Voter, ()> = of_files
        .iter()
        .flat_map(|voters| voters.keys().map(|voter| (voter.clone(), ())))
        .collect();
    let all = ledger_ordered_voters(&all);
    let place = |voters: &BTreeMap<Voter, Votes>| {
        let first = ledger_ordered_voters(voters).first().copied();
        all.iter().position(|voter| Some(*voter) == first)
    };
    of_files
        .iter()
        .map(|voters| place(voters).context("no votes"))
        .collect()
}

/// `VotingProcedures`, with the checks of the ledger's decoder: no voter and no action twice,
/// and no voter without votes.
fn decode(cbor: &[u8]) -> Result<BTreeMap<Voter, Votes>> {
    let mut decoder = Decoder::new(cbor);
    let voters = map(&mut decoder, "voter", voter, |d| {
        let votes = map(d, "action", action_id, procedure)?;
        ensure!(!votes.is_empty(), "a voter without votes");
        Ok(votes)
    })?;
    ensure!(decoder.position() == cbor.len(), "bytes after the votes");
    Ok(voters)
}

fn map<K: Ord, V>(
    decoder: &mut Decoder,
    what: &str,
    key: impl Fn(&mut Decoder) -> Result<K>,
    value: impl Fn(&mut Decoder) -> Result<V>,
) -> Result<BTreeMap<K, V>> {
    let length = decoder.map()?;
    let mut entries = BTreeMap::new();
    loop {
        match length {
            Some(length) if entries.len() as u64 == length => return Ok(entries),
            None if decoder.datatype()? == Type::Break => {
                decoder.skip()?;
                return Ok(entries);
            }
            _ => {}
        }
        let key = key(decoder)?;
        if entries.insert(key, value(decoder)?).is_some() {
            bail!("the same {what} twice");
        }
    }
}

/// The start of a pair that has a length. cardano-cli 11.7 refuses an action id, a vote and an anchor
/// without one, and takes such a voter, see [`voter`].
fn pair(decoder: &mut Decoder, what: &str) -> Result<()> {
    ensure!(decoder.array()? == Some(2), "{what} is not a pair");
    Ok(())
}

fn hash<const N: usize>(decoder: &mut Decoder) -> Result<[u8; N]> {
    let bytes = decoder.bytes()?;
    bytes
        .try_into()
        .map_err(|_| anyhow!("a hash of {} bytes instead of {N}", bytes.len()))
}

fn voter(decoder: &mut Decoder) -> Result<Voter> {
    let length = decoder.array()?;
    ensure!(matches!(length, Some(2) | None), "a voter is not a pair");
    let tag = decoder.u8()?;
    let hash = Hash28::from_bytes(hash(decoder)?);
    if length.is_none() {
        ensure!(decoder.datatype()? == Type::Break, "a voter is not a pair");
        decoder.skip()?;
    }
    Ok(match tag {
        0 => Voter::ConstitutionalCommittee(Credential::VerificationKey(hash)),
        1 => Voter::ConstitutionalCommittee(Credential::Script(hash)),
        2 => Voter::DRep(Credential::VerificationKey(hash)),
        3 => Voter::DRep(Credential::Script(hash)),
        4 => Voter::StakePool(hash.to_hash32_padded()),
        _ => bail!("unknown kind of voter {tag}"),
    })
}

fn action_id(decoder: &mut Decoder) -> Result<GovActionId> {
    pair(decoder, "an action id")?;
    Ok(GovActionId {
        transaction_id: Hash32::from_bytes(hash(decoder)?),
        action_index: decoder.u16()?.into(),
    })
}

fn procedure(decoder: &mut Decoder) -> Result<VotingProcedure> {
    pair(decoder, "a vote")?;
    let vote = match decoder.u8()? {
        0 => Vote::No,
        1 => Vote::Yes,
        2 => Vote::Abstain,
        other => bail!("unknown vote {other}"),
    };
    let anchor = if decoder.datatype()? == Type::Null {
        decoder.null()?;
        None
    } else {
        pair(decoder, "an anchor")?;
        let url = decoder.str()?.to_string();
        ensure!(url.len() <= 128, "an anchor URL of more than 128 bytes");
        let data_hash = Hash32::from_bytes(hash(decoder)?);
        Some(Anchor { url, data_hash })
    };
    Ok(VotingProcedure { vote, anchor })
}
