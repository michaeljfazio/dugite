//! `query pool-state` and its older name `query pool-params`: the ledger's `QueryPoolStateResult`
//! written as cardano-cli 11.7.0.0 writes it. The fixtures in
//! `tests/fixtures/n2c_gov_replies.json` hold what it printed.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};

use anyhow::{anyhow, bail, Result};
use minicbor::Decoder;

use super::gov_state::account_json;
use super::ledger_json::{
    account, fields, hash, list, map, nullable, number, object, or_null, set, string,
    unit_interval, Credential,
};
use super::tx_metadata::Json;

/// `[parameters, future parameters, retiring, deposits]`, each a map from the pool. Like
/// cardano-cli, only the pools that have parameters are written, and the parameters of a pool
/// without a deposit are `null`.
pub(super) fn pool_state(d: &mut Decoder<'_>) -> Result<Json> {
    let PoolState {
        current,
        mut future,
        retiring,
        deposits,
    } = read(d)?;
    let pools = current.into_iter().map(|(pool, current)| {
        let deposit = deposits.get(&pool);
        let with_deposit = |params: Option<Params>| match (params, deposit) {
            (Some(params), Some(deposit)) => params.json(*deposit),
            _ => Json::Null,
        };
        let state = object([
            ("futurePoolParams", with_deposit(future.remove(&pool))),
            ("poolParams", with_deposit(Some(current))),
            ("retiring", or_null(retiring.get(&pool).map(number))),
        ]);
        (pool, state)
    });
    Ok(Json::Object(pools.collect()))
}

/// The credential of each pool's reward account, by the parameters in force.
pub(super) fn reward_accounts(d: &mut Decoder<'_>) -> Result<BTreeMap<String, Credential>> {
    let pools = read(d)?.current.into_iter();
    Ok(pools
        .map(|(pool, params)| (pool, params.account.1))
        .collect())
}

struct PoolState {
    current: BTreeMap<String, Params>,
    future: BTreeMap<String, Params>,
    retiring: BTreeMap<String, u64>,
    deposits: BTreeMap<String, u64>,
}

fn read(d: &mut Decoder<'_>) -> Result<PoolState> {
    fields(d, 4, "pool state")?;
    Ok(PoolState {
        current: map(d, |d| Ok((hash::<28>(d)?, pool_params(d)?)))?,
        future: map(d, |d| Ok((hash::<28>(d)?, pool_params(d)?)))?,
        retiring: map(d, |d| Ok((hash::<28>(d)?, d.u64()?)))?,
        deposits: map(d, |d| Ok((hash::<28>(d)?, d.u64()?)))?,
    })
}

pub(super) struct Params {
    pool: String,
    vrf: String,
    pledge: u64,
    cost: u64,
    margin: Json,
    /// The reward account: whether it is mainnet's, and its credential.
    account: (bool, Credential),
    owners: Vec<String>,
    relays: Vec<Json>,
    metadata: Json,
}

impl Params {
    /// `StakePoolState`. cardano-cli has no delegators and no BLS key to put in.
    fn json(self, deposit: u64) -> Json {
        object([
            ("spsVrf", string(self.vrf)),
            ("spsPledge", number(self.pledge)),
            ("spsCost", number(self.cost)),
            ("spsMargin", self.margin),
            ("spsAccountId", self.account.1.json()),
            (
                "spsOwners",
                Json::Array(self.owners.into_iter().map(Json::String).collect()),
            ),
            ("spsRelays", Json::Array(self.relays)),
            ("spsMetadata", self.metadata),
            ("spsDeposit", number(deposit)),
            ("spsDelegators", Json::Array(Vec::new())),
            ("spsBlsKey", Json::Null),
        ])
    }

    /// `StakePoolParams`. There is no BLS key before Dijkstra.
    pub(super) fn params_json(self) -> Json {
        object([
            ("poolId", string(self.pool)),
            ("vrf", string(self.vrf)),
            ("blsKey", Json::Null),
            ("pledge", number(self.pledge)),
            ("cost", number(self.cost)),
            ("margin", self.margin),
            ("accountAddress", account_json(&self.account)),
            (
                "owners",
                Json::Array(self.owners.into_iter().map(Json::String).collect()),
            ),
            ("relays", Json::Array(self.relays)),
            ("metadata", self.metadata),
        ])
    }
}

pub(super) fn pool_params(d: &mut Decoder<'_>) -> Result<Params> {
    fields(d, 9, "pool parameters")?;
    let pool = hash::<28>(d)?;
    let vrf = hash::<32>(d)?;
    let (pledge, cost) = (d.u64()?, d.u64()?);
    let margin = unit_interval(d)?;
    let account = account(d)?;
    let mut owners = set(d, hash::<28>)?;
    owners.sort();
    let relays = list(d, relay)?;
    let metadata = nullable(d, metadata)?;
    Ok(Params {
        pool,
        vrf,
        pledge,
        cost,
        margin,
        account,
        owners,
        relays,
        metadata: or_null(metadata),
    })
}

pub(super) fn metadata(d: &mut Decoder<'_>) -> Result<Json> {
    fields(d, 2, "pool metadata")?;
    let url = string(d.str()?);
    // The hash is any bytes in the ledger.
    let hash = string(hex::encode(d.bytes()?));
    Ok(object([("url", url), ("hash", hash)]))
}

pub(super) fn relay(d: &mut Decoder<'_>) -> Result<Json> {
    let port = |d: &mut Decoder<'_>| -> Result<Json> {
        Ok(or_null(nullable(d, |d| Ok(d.u16()?))?.map(number)))
    };
    let len = d.array()?;
    let (kind, relay) = match (d.u8()?, len) {
        (0, Some(4)) => {
            let port = port(d)?;
            let v4 = nullable(d, |d| {
                let bytes: [u8; 4] = address(d)?;
                Ok(string(Ipv4Addr::from(bytes).to_string()))
            })?;
            let v6 = nullable(d, |d| Ok(string(ipv6_text(address(d)?))))?;
            (
                "single host address",
                object([("port", port), ("IPv4", or_null(v4)), ("IPv6", or_null(v6))]),
            )
        }
        (1, Some(3)) => {
            let port = port(d)?;
            (
                "single host name",
                object([("port", port), ("dnsName", string(d.str()?))]),
            )
        }
        (2, Some(2)) => ("multi host name", object([("dnsName", string(d.str()?))])),
        other => bail!("unknown relay {other:?}"),
    };
    Ok(object([(kind, relay)]))
}

fn address<const N: usize>(d: &mut Decoder<'_>) -> Result<[u8; N]> {
    let bytes = d.bytes()?;
    bytes
        .try_into()
        .map_err(|_| anyhow!("an IP address of {} bytes instead of {N}", bytes.len()))
}

/// The ledger writes the four 32-bit words of an IPv6 address in little-endian order.
fn ipv6_text(mut bytes: [u8; 16]) -> String {
    for word in bytes.chunks_exact_mut(4) {
        word.reverse();
    }
    iproute_ipv6(bytes.into())
}

/// The text of Haskell's `iproute`, which writes the last two groups as an IPv4 address also if all
/// but those are 0 (unless only the last is not), where Rust does so after `::ffff:` only.
pub(super) fn iproute_ipv6(ip: Ipv6Addr) -> String {
    match ip.segments() {
        [0, 0, 0, 0, 0, 0, high, _] if high != 0 => {
            let [.., a, b, c, e] = ip.octets();
            format!("::{}", Ipv4Addr::new(a, b, c, e))
        }
        _ => ip.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each text is what cardano-cli 11.7.0.0 printed for the address.
    #[test]
    fn ipv6_addresses_are_written_as_iproute_writes_them() {
        for (address, text) in [
            ("2001:db8::1", "2001:db8::1"),
            ("::", "::"),
            ("::1", "::1"),
            ("::ffff", "::ffff"),
            ("::1:0", "::0.1.0.0"),
            ("::102:304", "::1.2.3.4"),
            ("::ffff:102:304", "::ffff:1.2.3.4"),
            ("::ffff:0:0", "::ffff:0.0.0.0"),
            ("::ffff:0:102:304", "::ffff:0:102:304"),
            ("64:ff9b::102:304", "64:ff9b::102:304"),
            ("1:0:0:2:0:0:0:3", "1:0:0:2::3"),
            ("1:0:0:2:3:0:0:4", "1::2:3:0:0:4"),
            ("1:0:2:3:4:5:6:7", "1:0:2:3:4:5:6:7"),
            ("1:2:3:4:5:6:7:0", "1:2:3:4:5:6:7:0"),
            ("0:1::", "0:1::"),
        ] {
            let mut bytes = address.parse::<Ipv6Addr>().unwrap().octets();
            for word in bytes.chunks_exact_mut(4) {
                word.reverse();
            }
            assert_eq!(ipv6_text(bytes), text, "{address}");
        }
    }
}
