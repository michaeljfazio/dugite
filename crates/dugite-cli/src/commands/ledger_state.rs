//! `query ledger-state`: the ledger's `NewEpochState` (Conway), written as cardano-cli 11.7.0.0
//! writes it. The fixtures in `tests/fixtures/ledger_state` hold what it printed.
//!
//! An error names the way to the field that cannot be read. cardano-cli prints the CBOR in an
//! annotated form then; `--output-text` gives the bytes.

use anyhow::{anyhow, bail, ensure, Result};
use minicbor::Decoder;

use dugite_primitives::haskell_show::haskell_show_double;

use super::exp::exp;
use super::gov_state::gov_state;
use super::ledger_json::{
    anchor, credential, drep, fields, hash, list, map, maybe, nullable, number, object, or_null,
    set, string, unit_interval,
};
use super::pool_state::{metadata, pool_params, relay};
use super::tx_metadata::Json;

/// `NewEpochState`. cardano-cli leaves out its last field, the AVVM addresses. `era` is the
/// index of the era that the reply is of.
pub(super) fn ledger_state(d: &mut Decoder<'_>, era: u8) -> Result<Json> {
    fields(d, 7, "NewEpochState")?;
    let epoch = field(d, "lastEpoch", natural)?;
    let before = field(d, "blocksBefore", |d| by_pool(d, natural))?;
    let current = field(d, "blocksCurrent", |d| by_pool(d, natural))?;
    let state = field(d, "stateBefore", |d| epoch_state(d, era))?;
    let update = field(d, "possibleRewardUpdate", |d| maybe(d, reward_update))?;
    let stake = field(d, "stakeDistrib", pool_distr)?;
    d.skip()?;
    Ok(object([
        ("lastEpoch", epoch),
        ("blocksBefore", before),
        ("blocksCurrent", current),
        ("stateBefore", state),
        ("possibleRewardUpdate", or_null(update.flatten())),
        ("stakeDistrib", stake),
    ]))
}

/// `read` of the field `name`, which an error then begins with.
fn field<T>(
    d: &mut Decoder<'_>,
    name: &str,
    read: impl FnOnce(&mut Decoder<'_>) -> Result<T>,
) -> Result<T> {
    read(d).map_err(|e| anyhow!("{name}: {e}"))
}

fn natural(d: &mut Decoder<'_>) -> Result<Json> {
    Ok(number(d.u64()?))
}

/// A map from the hash of a pool or of another key.
fn by_pool(
    d: &mut Decoder<'_>,
    mut value: impl FnMut(&mut Decoder<'_>) -> Result<Json>,
) -> Result<Json> {
    let entries = map(d, |d| Ok((hash::<28>(d)?, value(d)?)))?;
    Ok(Json::Object(entries))
}

fn by_credential(
    d: &mut Decoder<'_>,
    mut value: impl FnMut(&mut Decoder<'_>) -> Result<Json>,
) -> Result<Json> {
    let entries = map(d, |d| Ok((credential(d)?.text(), value(d)?)))?;
    Ok(Json::Object(entries))
}

/// A `Set`, in its order.
fn sorted<T: Ord>(
    d: &mut Decoder<'_>,
    item: impl FnMut(&mut Decoder<'_>) -> Result<T>,
    json: impl FnMut(T) -> Json,
) -> Result<Json> {
    let mut members = set(d, item)?;
    members.sort();
    Ok(Json::Array(members.into_iter().map(json).collect()))
}

fn hash_json<const N: usize>(d: &mut Decoder<'_>) -> Result<Json> {
    Ok(string(hash::<N>(d)?))
}

/// A `Rational`, in lowest terms.
fn rational(d: &mut Decoder<'_>) -> Result<Json> {
    ensure!(d.tag()?.as_u64() == 30, "not a ratio");
    fields(d, 2, "ratio")?;
    let (num, den) = (d.u64()?, d.u64()?);
    ensure!(den != 0, "a ratio with the denominator 0");
    let (mut gcd, mut rest) = (num, den);
    while rest != 0 {
        (gcd, rest) = (rest, gcd % rest);
    }
    Ok(object([
        ("numerator", number(num / gcd)),
        ("denominator", number(den / gcd)),
    ]))
}

fn epoch_state(d: &mut Decoder<'_>, era: u8) -> Result<Json> {
    fields(d, 4, "EpochState")?;
    let pots = field(d, "esChainAccountState", |d| {
        fields(d, 2, "ChainAccountState")?;
        let treasury = natural(d)?;
        Ok(object([("treasury", treasury), ("reserves", natural(d)?)]))
    })?;
    let ledger = field(d, "esLState", |d| {
        fields(d, 2, "LedgerState")?;
        let certs = field(d, "delegationState", cert_state)?;
        let utxo = field(d, "utxoState", |d| utxo_state(d, era))?;
        Ok(object([("delegationState", certs), ("utxoState", utxo)]))
    })?;
    let snapshots = field(d, "esSnapshots", snapshots)?;
    let non_myopic = field(d, "esNonMyopic", non_myopic)?;
    Ok(object([
        ("esChainAccountState", pots),
        ("esLState", ledger),
        ("esSnapshots", snapshots),
        ("esNonMyopic", non_myopic),
    ]))
}

/// `UTxOState`. A node keeps the UTxO set outside of the state, so that it is empty here.
/// cardano-cli leaves out the last field, the donations of the epoch.
fn utxo_state(d: &mut Decoder<'_>, era: u8) -> Result<Json> {
    fields(d, 6, "UTxOState")?;
    let outputs = field(d, "utxo", |d| {
        map(d, |_| -> Result<(String, Json)> {
            bail!("the state holds outputs")
        })
    })?;
    let deposited = field(d, "deposited", natural)?;
    let fees = field(d, "fees", natural)?;
    let gov = field(d, "ppups", |d| gov_state(d, era))?;
    let stake = field(d, "stake", |d| by_credential(d, natural))?;
    field(d, "donation", natural)?;
    Ok(object([
        ("utxo", Json::Object(outputs)),
        ("deposited", deposited),
        ("fees", fees),
        ("ppups", gov),
        ("stake", object([("credentials", stake)])),
    ]))
}

fn cert_state(d: &mut Decoder<'_>) -> Result<Json> {
    fields(d, 3, "ConwayCertState")?;
    let vstate = field(d, "vstate", vstate)?;
    let pstate = field(d, "pstate", pstate)?;
    let dstate = field(d, "dstate", dstate)?;
    Ok(object([
        ("vstate", vstate),
        ("pstate", pstate),
        ("dstate", dstate),
    ]))
}

fn vstate(d: &mut Decoder<'_>) -> Result<Json> {
    fields(d, 3, "VState")?;
    let dreps = field(d, "dreps", |d| by_credential(d, drep_state))?;
    let committee = field(d, "committeeState", |d| by_credential(d, authorization))?;
    let dormant = field(d, "numDormantEpochs", natural)?;
    Ok(object([
        ("dreps", dreps),
        ("committeeState", object([("csCommitteeCreds", committee)])),
        ("numDormantEpochs", dormant),
    ]))
}

/// `DRepState`. cardano-cli leaves out the delegators, and an anchor that is not there.
fn drep_state(d: &mut Decoder<'_>) -> Result<Json> {
    fields(d, 4, "DRepState")?;
    let expiry = natural(d)?;
    let anchor = maybe(d, anchor)?;
    let deposit = natural(d)?;
    set(d, credential)?;
    let state = [
        ("expiry", Some(expiry)),
        ("deposit", Some(deposit)),
        ("anchor", anchor),
    ];
    let there = state
        .into_iter()
        .filter_map(|(name, value)| Some((name.to_string(), value?)));
    Ok(Json::Object(there.collect()))
}

/// `CommitteeAuthorization`: the hot credential of a member, or its resignation.
fn authorization(d: &mut Decoder<'_>) -> Result<Json> {
    fields(d, 2, "CommitteeAuthorization")?;
    let (tag, contents) = match d.u8()? {
        0 => ("CommitteeHotCredential", credential(d)?.json()),
        1 => ("CommitteeMemberResigned", or_null(maybe(d, anchor)?)),
        other => bail!("unknown committee authorization {other}"),
    };
    Ok(object([("tag", string(tag)), ("contents", contents)]))
}

fn pstate(d: &mut Decoder<'_>) -> Result<Json> {
    fields(d, 4, "PState")?;
    let vrf_keys = field(d, "vrfKeyHashes", |d| {
        let keys = map(d, |d| Ok((hash::<32>(d)?, natural(d)?)))?;
        Ok(Json::Object(keys))
    })?;
    let pools = field(d, "stakePools", |d| by_pool(d, pool))?;
    let future = field(d, "futureStakePoolParams", |d| {
        let pools = map(d, |d| {
            let pool = hash::<28>(d)?;
            let params = pool_params(d)?.params_json();
            Ok((pool, params))
        })?;
        Ok(Json::Object(pools))
    })?;
    let retiring = field(d, "retiring", |d| by_pool(d, natural))?;
    Ok(object([
        ("vrfKeyHashes", vrf_keys),
        ("stakePools", pools),
        ("futureStakePoolParams", future),
        ("retiring", retiring),
    ]))
}

/// `PoolDistr`: the stake that decides who leads a slot.
fn pool_distr(d: &mut Decoder<'_>) -> Result<Json> {
    fields(d, 2, "PoolDistr")?;
    let pools = field(d, "unPoolDistr", |d| {
        by_pool(d, |d| {
            fields(d, 3, "IndividualPoolStake")?;
            let ratio = rational(d)?;
            let stake = natural(d)?;
            Ok(object([
                ("individualPoolStake", ratio),
                ("individualTotalPoolStake", stake),
                ("individualPoolStakeVrf", hash_json::<32>(d)?),
            ]))
        })
    })?;
    let total = field(d, "pdTotalActiveStake", natural)?;
    Ok(object([
        ("unPoolDistr", pools),
        ("pdTotalActiveStake", total),
    ]))
}

/// The BLS key of a pool. There is none before Dijkstra.
fn no_bls_key(d: &mut Decoder<'_>) -> Result<Json> {
    maybe(d, |_| bail!("a pool with a BLS key")).map(or_null)
}

/// `StakePoolState`.
fn pool(d: &mut Decoder<'_>) -> Result<Json> {
    fields(d, 11, "StakePoolState")?;
    let vrf = hash_json::<32>(d)?;
    let bls_key = no_bls_key(d)?;
    let (pledge, cost) = (natural(d)?, natural(d)?);
    let margin = unit_interval(d)?;
    let account = credential(d)?.json();
    let owners = sorted(d, hash::<28>, Json::String)?;
    let relays = list(d, relay)?;
    let metadata = or_null(maybe(d, metadata)?);
    let deposit = natural(d)?;
    let delegators = sorted(d, credential, |c| c.json())?;
    Ok(object([
        ("spsVrf", vrf),
        ("spsBlsKey", bls_key),
        ("spsPledge", pledge),
        ("spsCost", cost),
        ("spsMargin", margin),
        ("spsAccountId", account),
        ("spsOwners", owners),
        ("spsRelays", Json::Array(relays)),
        ("spsMetadata", metadata),
        ("spsDeposit", deposit),
        ("spsDelegators", delegators),
    ]))
}

fn dstate(d: &mut Decoder<'_>) -> Result<Json> {
    fields(d, 4, "DState")?;
    let accounts = field(d, "accounts", |d| by_credential(d, account_state))?;
    let future = field(d, "fGenDelegs", |d| {
        let delegations = map(d, |d| {
            fields(d, 2, "FutureGenDeleg")?;
            Ok(((d.u64()?, hash::<28>(d)?), gen_deleg(d)?))
        })?;
        let pairs = delegations.into_iter().map(|((slot, key), delegation)| {
            let at = object([
                ("fGenDelegSlot", number(slot)),
                ("fGenDelegGenKeyHash", string(key)),
            ]);
            Json::Array(vec![at, delegation])
        });
        Ok(Json::Array(pairs.collect()))
    })?;
    let delegations = field(d, "genDelegs", |d| by_pool(d, gen_deleg))?;
    let instantaneous = field(d, "irwd", |d| {
        fields(d, 4, "InstantaneousRewards")?;
        let reserves = by_credential(d, natural)?;
        let treasury = by_credential(d, natural)?;
        let (from_reserves, from_treasury) = (d.i64()?, d.i64()?);
        Ok(object([
            ("iRReserves", reserves),
            ("iRTreasury", treasury),
            ("deltaReserves", number(from_reserves)),
            ("deltaTreasury", number(from_treasury)),
        ]))
    })?;
    Ok(object([
        ("accounts", accounts),
        ("fGenDelegs", future),
        ("genDelegs", delegations),
        ("irwd", instantaneous),
    ]))
}

/// `ConwayAccountState`. `reward` is the older name of `balance`.
fn account_state(d: &mut Decoder<'_>) -> Result<Json> {
    fields(d, 4, "ConwayAccountState")?;
    let balance = d.u64()?;
    let deposit = natural(d)?;
    let pool = nullable(d, hash_json::<28>)?;
    let drep = nullable(d, drep)?;
    Ok(object([
        ("reward", number(balance)),
        ("balance", number(balance)),
        ("deposit", deposit),
        ("spool", or_null(pool)),
        ("drep", or_null(drep.map(Json::String))),
    ]))
}

fn gen_deleg(d: &mut Decoder<'_>) -> Result<Json> {
    fields(d, 2, "GenDelegPair")?;
    let delegate = hash_json::<28>(d)?;
    Ok(object([
        ("delegate", delegate),
        ("vrf", hash_json::<32>(d)?),
    ]))
}

fn snapshots(d: &mut Decoder<'_>) -> Result<Json> {
    fields(d, 4, "SnapShots")?;
    let mark = field(d, "pstakeMark", |d| {
        fields(d, 3, "MarkSnapShot")?;
        let snapshot = snapshot(d)?;
        let epoch = natural(d)?;
        Ok(object([
            ("snapShot", snapshot),
            ("epochNo", epoch),
            ("leiosCommitteeSize", number(d.u16()?)),
        ]))
    })?;
    let set = field(d, "pstakeSet", |d| {
        fields(d, 2, "SetSnapShot")?;
        let snapshot = snapshot(d)?;
        // There is no committee before Dijkstra.
        let committee = list(d, |_| -> Result<Json> { bail!("a Leios committee") })?;
        Ok(object([
            ("snapShot", snapshot),
            ("leiosCommittee", Json::Array(committee)),
        ]))
    })?;
    let go = field(d, "pstakeGo", |d| {
        fields(d, 1, "GoSnapShot")?;
        Ok(object([("snapShot", snapshot(d)?)]))
    })?;
    let fees = field(d, "feeSS", natural)?;
    Ok(object([
        ("pstakeMark", mark),
        ("pstakeSet", set),
        ("pstakeGo", go),
        ("feeSS", fees),
    ]))
}

fn snapshot(d: &mut Decoder<'_>) -> Result<Json> {
    fields(d, 2, "SnapShot")?;
    let stake = by_credential(d, |d| {
        fields(d, 2, "StakeWithDelegation")?;
        let stake = natural(d)?;
        Ok(object([
            ("swdStake", stake),
            ("swdDelegation", hash_json::<28>(d)?),
        ]))
    })?;
    let pools = by_pool(d, |d| {
        fields(d, 11, "StakePoolSnapShot")?;
        let stake = natural(d)?;
        let ratio = rational(d)?;
        let owners = sorted(d, hash::<28>, Json::String)?;
        let owners_stake = natural(d)?;
        let vrf = hash_json::<32>(d)?;
        let bls_key = no_bls_key(d)?;
        let (pledge, cost) = (natural(d)?, natural(d)?);
        let margin = unit_interval(d)?;
        let delegators = natural(d)?;
        Ok(object([
            ("stake", stake),
            ("stakeRatio", ratio),
            ("selfDelegatedOwners", owners),
            ("selfDelegatedOwnersStake", owners_stake),
            ("vrf", vrf),
            ("blsKey", bls_key),
            ("pledge", pledge),
            ("cost", cost),
            ("margin", margin),
            ("numDelegators", delegators),
            ("accountId", credential(d)?.json()),
        ]))
    })?;
    Ok(object([
        ("activeStake", stake),
        ("stakePoolsSnapShot", pools),
    ]))
}

fn non_myopic(d: &mut Decoder<'_>) -> Result<Json> {
    fields(d, 2, "NonMyopic")?;
    let likelihoods = by_pool(d, |d| Ok(Json::Array(list(d, likelihood)?)))?;
    Ok(object([
        ("likelihoodsNM", likelihoods),
        ("rewardPotNM", natural(d)?),
    ]))
}

/// The state holds the logarithm as a `Float`; cardano-cli prints the value as a `Double`.
fn likelihood(d: &mut Decoder<'_>) -> Result<Json> {
    let value = exp(d.f32()?);
    Ok(if value.is_nan() {
        Json::Null
    } else if value.is_infinite() {
        string("+inf")
    } else if value.fract() == 0.0 {
        number(whole_number(value))
    } else {
        number(haskell_show_double(value))
    })
}

/// A `Double` without a fraction as an integer: Haskell's digits, and zeros up to the point.
fn whole_number(value: f64) -> String {
    let text = haskell_show_double(value);
    match text.split_once('e') {
        None => text.trim_end_matches(".0").to_string(),
        Some((digits, exponent)) => {
            let length = exponent.parse::<usize>().unwrap_or(0) + 1;
            format!("{:0<length$}", digits.replace('.', ""))
        }
    }
}

/// `PulsingRewUpdate`: `None` while the rewards are still being calculated.
fn reward_update(d: &mut Decoder<'_>) -> Result<Option<Json>> {
    match (d.array()?, d.u8()?) {
        (Some(3), 0) => {
            d.skip()?;
            d.skip()?;
            Ok(None)
        }
        (Some(2), 1) => {
            fields(d, 5, "RewardUpdate")?;
            // The ledger writes the changes of the reserves and the fees with the sign turned.
            let turned = |n: i64| number(-i128::from(n));
            let treasury = number(d.i64()?);
            let reserves = turned(d.i64()?);
            let rewards = field(d, "rs", |d| by_credential(d, rewards))?;
            let fees = turned(d.i64()?);
            Ok(Some(object([
                ("deltaT", treasury),
                ("deltaR", reserves),
                ("rs", rewards),
                ("deltaF", fees),
                ("nonMyopic", field(d, "nonMyopic", non_myopic)?),
            ])))
        }
        other => bail!("not a reward update: {other:?}"),
    }
}

/// The rewards of an account. The ledger's `Set` tells them apart by type and pool, not by amount.
fn rewards(d: &mut Decoder<'_>) -> Result<Json> {
    let mut rewards = set(d, reward)?;
    rewards.sort();
    let twice = rewards
        .windows(2)
        .any(|two| (two[0].0, &two[0].1) == (two[1].0, &two[1].1));
    ensure!(!twice, "two rewards of one type from the same pool");
    Ok(Json::Array(rewards.into_iter().map(reward_json).collect()))
}

/// `Reward`: whether it is a member's, the pool and the amount.
fn reward(d: &mut Decoder<'_>) -> Result<(bool, String, u64)> {
    fields(d, 3, "Reward")?;
    let member = match d.u8()? {
        0 => true,
        1 => false,
        other => bail!("unknown reward type {other}"),
    };
    Ok((member, hash::<28>(d)?, d.u64()?))
}

fn reward_json((member, pool, amount): (bool, String, u64)) -> Json {
    let kind = if member {
        "MemberReward"
    } else {
        "LeaderReward"
    };
    object([
        ("rewardType", string(kind)),
        ("rewardPool", string(pool)),
        ("rewardAmount", number(amount)),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Values far from the middle of two `Double`s, which every C library should round alike, with
    /// what cardano-cli 11.7.0.0 printed.
    #[test]
    fn a_likelihood_is_the_exponential() {
        for (bits, printed) in [
            (0x43c0_0cf0, "6.500953001294955e166"),
            (0x43c3_c655, "1.116281625980821e170"),
            (0x43c6_b6fa, "3.994300218542461e172"),
            (0x43ad_201e, "2.370620127839306e150"),
            (0x0000_0000_u32, "1"),
        ] {
            let cbor = [&[0xfa][..], &bits.to_be_bytes()].concat();
            let json = likelihood(&mut Decoder::new(&cbor)).unwrap();
            assert_eq!(super::super::ledger_json::pretty(&json), printed);
        }
    }

    #[test]
    fn a_whole_double_has_the_digits_of_haskell() {
        for (value, text) in [
            (0.0, "0"),
            (120.0, "120"),
            (12_345_678.0, "12345678"),
            (1e22, "10000000000000000000000"),
            // Rust writes 1e23.
            (1e23, "99999999999999990000000"),
        ] {
            assert_eq!(whole_number(value), text);
        }
    }

    #[test]
    fn a_pool_gives_an_account_one_reward_of_a_type() {
        let reward = |kind: u8, pool: u8, amount: u8| {
            [&[0x83, kind, 0x58, 28][..], &[pool; 28], &[amount]].concat()
        };
        let read = |two: [Vec<u8>; 2]| {
            let cbor = [&[0xd9, 0x01, 0x02, 0x82][..], &two.concat()].concat();
            rewards(&mut Decoder::new(&cbor)).map(|_| ())
        };
        assert!(read([reward(0, 1, 5), reward(1, 1, 5)]).is_ok());
        assert!(read([reward(0, 1, 5), reward(0, 2, 5)]).is_ok());
        let error = read([reward(0, 1, 5), reward(0, 1, 6)]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "two rewards of one type from the same pool"
        );
    }
}
