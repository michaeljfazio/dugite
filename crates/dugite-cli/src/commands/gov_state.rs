//! `query gov-state`, `query proposals`, `query ratify-state` and `query constitution`: the
//! ledger's `ConwayGovState`, `GovActionState`s, `RatifyState` and `Constitution`, written as
//! cardano-cli 11.7.0.0 writes them. The fixtures in `tests/fixtures/n2c_gov_replies.json` hold
//! what it printed.

use anyhow::{bail, ensure, Result};
use dugite_network::pparams_json::{pparams_json, pparams_update_json};
use minicbor::{data::Type, Decoder};

use super::ledger_json::{
    account, anchor, credential, fields, hash, list, map, maybe, nullable, number, object, or_null,
    parsed, set, string, unit_interval, Credential,
};
use super::tx_metadata::Json;

/// `ConwayGovState`. `era` is the index of the era that the reply is of, here and below: it
/// decides which parameters an update can name.
pub(super) fn gov_state(d: &mut Decoder<'_>, era: u8) -> Result<Json> {
    fields(d, 7, "governance state")?;
    fields(d, 2, "proposals")?;
    // The roots, which cardano-cli leaves out.
    d.skip()?;
    // This list is an `OMap`: of an action that is there twice, the decoder keeps the first.
    let mut ids = std::collections::BTreeSet::new();
    let mut actions = list(d, |d| gov_action_state(d, era))?;
    actions.retain(|(id, _)| ids.insert(id.clone()));
    let committee = or_null(maybe(d, committee)?);
    let constitution = constitution(d)?;
    let current = pparams(d)?;
    let previous = pparams(d)?;
    let future = future_pparams(d)?;
    fields(d, 2, "DRep pulsing state")?;
    d.skip()?; // the snapshot of the pulser, which cardano-cli leaves out
    Ok(object([
        (
            "proposals",
            Json::Array(actions.into_iter().map(|(_, action)| action).collect()),
        ),
        ("committee", committee),
        ("constitution", constitution),
        ("currentPParams", current),
        ("previousPParams", previous),
        ("futurePParams", future),
        ("nextRatifyState", ratify_state(d, era)?),
    ]))
}

/// `Seq GovActionState`.
pub(super) fn proposals(d: &mut Decoder<'_>, era: u8) -> Result<Json> {
    let actions = list(d, |d| gov_action_state(d, era))?;
    Ok(Json::Array(
        actions.into_iter().map(|(_, action)| action).collect(),
    ))
}

/// `RatifyState`.
pub(super) fn ratify_state(d: &mut Decoder<'_>, era: u8) -> Result<Json> {
    fields(d, 4, "ratify state")?;
    let next = enact_state(d)?;
    let enacted = proposals(d, era)?;
    let mut expired = set(d, action_id)?;
    expired.sort();
    let expired = expired.into_iter().map(ActionId::json).collect();
    Ok(object([
        ("nextEnactState", next),
        ("enactedGovActions", enacted),
        ("expiredGovActions", Json::Array(expired)),
        ("ratificationDelayed", Json::Bool(d.bool()?)),
    ]))
}

/// `Constitution`: without `script` if it has no guardrails script.
pub(super) fn constitution(d: &mut Decoder<'_>) -> Result<Json> {
    fields(d, 2, "constitution")?;
    let anchor = anchor(d)?;
    Ok(match nullable(d, hash::<28>)? {
        Some(script) => object([("anchor", anchor), ("script", string(script))]),
        None => object([("anchor", anchor)]),
    })
}

fn enact_state(d: &mut Decoder<'_>) -> Result<Json> {
    fields(d, 7, "enact state")?;
    let committee = or_null(maybe(d, committee)?);
    let constitution = constitution(d)?;
    let current = pparams(d)?;
    let previous = pparams(d)?;
    // The treasury and the withdrawals, which cardano-cli leaves out.
    d.u64()?;
    map(d, |d| Ok((credential(d)?, d.u64()?)))?;
    fields(d, 4, "previous governance action ids")?;
    let mut previous_id =
        || -> Result<Json> { Ok(or_null(maybe(d, action_id)?.map(ActionId::json))) };
    Ok(object([
        ("committee", committee),
        ("constitution", constitution),
        ("curPParams", current),
        ("prevPParams", previous),
        (
            "prevGovActionIds",
            object([
                ("PParamUpdate", previous_id()?),
                ("HardFork", previous_id()?),
                ("Committee", previous_id()?),
                ("Constitution", previous_id()?),
            ]),
        ),
    ]))
}

fn pparams(d: &mut Decoder<'_>) -> Result<Json> {
    parsed(&pparams_json(d)?)
}

fn future_pparams(d: &mut Decoder<'_>) -> Result<Json> {
    let len = d.array()?;
    let (tag, contents) = match (len, d.u8()?) {
        (Some(1), 0) => return Ok(object([("tag", string("NoPParamsUpdate"))])),
        (Some(2), 1) => ("DefinitePParamsUpdate", pparams(d)?),
        (Some(2), 2) => ("PotentialPParamsUpdate", or_null(maybe(d, pparams)?)),
        other => bail!("unknown future protocol parameters {other:?}"),
    };
    Ok(object([("tag", string(tag)), ("contents", contents)]))
}

fn members(d: &mut Decoder<'_>) -> Result<Json> {
    let members = map(d, |d| Ok((credential(d)?.text(), number(d.u64()?))))?;
    Ok(Json::Object(members))
}

fn committee(d: &mut Decoder<'_>) -> Result<Json> {
    fields(d, 2, "committee")?;
    Ok(object([
        ("members", members(d)?),
        ("threshold", unit_interval(d)?),
    ]))
}

/// In the ledger's order: by transaction id, then by index.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ActionId {
    tx_id: String,
    index: u16,
}

impl ActionId {
    fn json(self) -> Json {
        object([
            ("txId", string(self.tx_id)),
            ("govActionIx", number(self.index)),
        ])
    }
}

fn action_id(d: &mut Decoder<'_>) -> Result<ActionId> {
    fields(d, 2, "governance action id")?;
    Ok(ActionId {
        tx_id: hash::<32>(d)?,
        index: d.u16()?,
    })
}

fn gov_action_state(d: &mut Decoder<'_>, era: u8) -> Result<(ActionId, Json)> {
    fields(d, 7, "governance action")?;
    let id = action_id(d)?;
    let action = object([
        ("actionId", id.clone().json()),
        ("committeeVotes", votes(d, |d| Ok(credential(d)?.text()))?),
        ("dRepVotes", votes(d, |d| Ok(credential(d)?.text()))?),
        ("stakePoolVotes", votes(d, hash::<28>)?),
        ("proposalProcedure", procedure(d, era)?),
        ("proposedIn", number(d.u64()?)),
        ("expiresAfter", number(d.u64()?)),
    ]);
    Ok((id, action))
}

fn votes(
    d: &mut Decoder<'_>,
    mut voter: impl FnMut(&mut Decoder<'_>) -> Result<String>,
) -> Result<Json> {
    let votes = map(d, |d| {
        let voter = voter(d)?;
        let vote = match d.u8()? {
            0 => "VoteNo",
            1 => "VoteYes",
            2 => "Abstain",
            other => bail!("unknown vote {other}"),
        };
        Ok((voter, string(vote)))
    })?;
    Ok(Json::Object(votes))
}

pub(super) fn account_json((mainnet, credential): &(bool, Credential)) -> Json {
    let network = if *mainnet { "Mainnet" } else { "Testnet" };
    object([
        ("network", string(network)),
        ("credential", credential.json()),
    ])
}

pub(super) fn procedure(d: &mut Decoder<'_>, era: u8) -> Result<Json> {
    fields(d, 4, "proposal procedure")?;
    Ok(object([
        ("deposit", number(d.u64()?)),
        ("returnAddr", account_json(&account(d)?)),
        ("govAction", gov_action(d, era)?),
        ("anchor", anchor(d)?),
    ]))
}

fn gov_action(d: &mut Decoder<'_>, era: u8) -> Result<Json> {
    let len = d.array()?;
    let action = gov_action_fields(d, len, era)?;
    // A proposal in a file can have it without a length, as in cardano-cli.
    if len.is_none() {
        ensure!(d.datatype()? == Type::Break, "a governance action goes on");
        d.skip()?;
    }
    Ok(action)
}

fn gov_action_fields(d: &mut Decoder<'_>, len: Option<u64>, era: u8) -> Result<Json> {
    let kind = d.u8()?;
    let name = match (kind, len) {
        (0, Some(4) | None) => "ParameterChange",
        (1, Some(3) | None) => "HardForkInitiation",
        (2, Some(3) | None) => "TreasuryWithdrawals",
        (3, Some(2) | None) => "NoConfidence",
        (4, Some(5) | None) => "UpdateCommittee",
        (5, Some(3) | None) => "NewConstitution",
        (6, Some(1) | None) => return Ok(object([("tag", string("InfoAction"))])),
        other => bail!("unknown governance action {other:?}"),
    };
    let contents = if kind == 2 {
        let withdrawals = map(d, |d| Ok((account(d)?, d.u64()?)))?;
        let withdrawals = withdrawals
            .iter()
            .map(|(to, coin)| Json::Array(vec![account_json(to), number(coin)]))
            .collect();
        Json::Array(vec![Json::Array(withdrawals), policy(d)?])
    } else {
        let previous = or_null(nullable(d, action_id)?.map(ActionId::json));
        match kind {
            0 => Json::Array(vec![
                previous,
                parsed(&pparams_update_json(d, era)?)?,
                policy(d)?,
            ]),
            1 => {
                fields(d, 2, "protocol version")?;
                let version = object([("major", number(d.u64()?)), ("minor", number(d.u64()?))]);
                Json::Array(vec![previous, version])
            }
            3 => previous,
            4 => {
                let mut removed = set(d, credential)?;
                removed.sort();
                let removed = removed.iter().map(Credential::json).collect();
                Json::Array(vec![
                    previous,
                    Json::Array(removed),
                    members(d)?,
                    unit_interval(d)?,
                ])
            }
            _ => Json::Array(vec![previous, constitution(d)?]),
        }
    };
    Ok(object([("tag", string(name)), ("contents", contents)]))
}

fn policy(d: &mut Decoder<'_>) -> Result<Json> {
    Ok(or_null(nullable(d, hash::<28>)?.map(string)))
}

/// `query gov-state --output-text`, a summary of [`gov_state`]'s value that cardano-cli has not.
pub(super) fn summary(state: &Json) -> Result<String> {
    let members = match at(state, &["committee"])? {
        Json::Null => 0,
        committee => match at(committee, &["members"])? {
            Json::Object(members) => members.len(),
            _ => bail!("the committee has no members"),
        },
    };
    let Json::Array(proposals) = at(state, &["proposals"])? else {
        bail!("the proposals are no list");
    };
    let mut lines = vec![
        "Governance State (Conway)".to_string(),
        "========================".to_string(),
        format!("Committee Members: {members}"),
        format!(
            "Constitution:     {}",
            text(state, &["constitution", "anchor", "url"])?
        ),
        format!("Active Proposals: {}", proposals.len()),
    ];
    if !proposals.is_empty() {
        lines.extend([
            String::new(),
            "Proposals:".to_string(),
            format!(
                "{:<20} {:<14} {:>15} {:>8} {:>8}",
                "Type", "TxId", "Deposit (ADA)", "Proposed", "Expires"
            ),
            "-".repeat(68),
        ]);
    }
    for proposal in proposals {
        let tx_id = text(proposal, &["actionId", "txId"])?;
        ensure!(tx_id.len() == 64, "not a transaction id: {tx_id}");
        let id = format!(
            "{}#{}",
            &tx_id[..8],
            text(proposal, &["actionId", "govActionIx"])?
        );
        let deposit: u64 = text(proposal, &["proposalProcedure", "deposit"])?.parse()?;
        lines.push(format!(
            "{:<20} {id:<14} {:>15} {:>8} {:>8}",
            text(proposal, &["proposalProcedure", "govAction", "tag"])?,
            deposit / 1_000_000,
            text(proposal, &["proposedIn"])?,
            text(proposal, &["expiresAfter"])?,
        ));
    }
    Ok(lines.join("\n"))
}

fn at<'a>(value: &'a Json, path: &[&str]) -> Result<&'a Json> {
    path.iter().try_fold(value, |value, name| match value {
        Json::Object(fields) if fields.contains_key(*name) => Ok(&fields[*name]),
        _ => bail!("no {name}"),
    })
}

fn text<'a>(value: &'a Json, path: &[&str]) -> Result<&'a str> {
    match at(value, path)? {
        Json::String(text) | Json::Number(text) => Ok(text),
        _ => bail!("{path:?} is no text"),
    }
}
