//! `query pool-state` and its older name `query pool-params`, written as cardano-cli 12.0.0.0 writes
//! them, and the parts of a pool that other states have too. The fixtures in
//! `tests/fixtures/n2c_pool_state_12.json` hold what it printed.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};

use anyhow::{anyhow, bail, ensure, Result};
use dugite_primitives::transaction::PoolBlsKey;
use dugite_serialization::decode::{check_bls_possession_proof, check_bls_public_key};
use minicbor::Decoder;

use super::gov_state::account_json;
use super::ledger_json::{
    account, credential, fields, hash, hash_bytes, list, map, nullable, number, object, or_null,
    set, string, unit_interval, Credential,
};
use super::tx_metadata::Json;

/// The index of the Dijkstra era.
pub(super) const DIJKSTRA: u8 = 7;
/// The size of the hash of a BLS key.
pub(super) const BLS_KEY_HASH: usize = 32;

/// The BLS key of a pool in force, and the epoch from which its age counts.
pub(super) struct BlsKeyState {
    pub(super) key: String,
    pub(super) registered_in: u64,
}

impl BlsKeyState {
    /// The two fields have other names in the ledger's state than in the reply to a query.
    pub(super) fn json(&self, key: &str, registered_in: &str) -> Json {
        object([
            (key, string(&self.key)),
            (registered_in, number(self.registered_in)),
        ])
    }
}

/// The public BLS key of a pool, in hex.
pub(super) fn bls_key(d: &mut Decoder<'_>) -> Result<String> {
    let bytes = hash_bytes::<{ PoolBlsKey::PUBLIC_KEY_SIZE }>(d)?;
    check_bls_public_key(&bytes).map_err(|e| anyhow!("a BLS key: {e}"))?;
    Ok(hex::encode(bytes))
}

/// `BlsKeyState`.
pub(super) fn bls_key_state(d: &mut Decoder<'_>) -> Result<BlsKeyState> {
    fields(d, 2, "BlsKeyState")?;
    Ok(BlsKeyState {
        key: bls_key(d)?,
        registered_in: d.u64()?,
    })
}

/// The reply to `GetStakePoolState`: a `QueryResultStakePoolState` of each pool (cardano-ledger
/// 12.0.1, `Api/State/Query.hs` L578-633).
pub(super) fn pool_state(d: &mut Decoder<'_>, era: u8) -> Result<Json> {
    let pools = map(d, |d| Ok((hash::<28>(d)?, queried_pool(d, era)?)))?;
    Ok(Json::Object(pools))
}

fn queried_pool(d: &mut Decoder<'_>, era: u8) -> Result<Json> {
    fields(d, 14, "stake pool state")?;
    let vrf = string(hash::<32>(d)?);
    let bls_key = nullable(d, bls_key_state)?.map(|key| key.json("key", "registeredIn"));
    let (pledge, cost) = (d.u64()?, d.u64()?);
    let margin = unit_interval(d)?;
    let account = credential(d)?.json();
    let mut owners = set(d, hash::<28>)?;
    owners.sort();
    let relays = list(d, relay)?;
    let metadata = nullable(d, metadata)?;
    let deposit = d.u64()?;
    let delegator_count = d.u64()?;
    let delegators = nullable(d, |d| {
        let mut delegators = set(d, credential)?;
        delegators.sort();
        let delegators = delegators.into_iter().map(|c| c.json());
        Ok(Json::Array(delegators.collect()))
    })?;
    let retiring = nullable(d, |d| Ok(number(d.u64()?)))?;
    let future = nullable(d, |d| Ok(pool_params(d, era)?.params_json()))?;
    Ok(object([
        ("vrf", vrf),
        ("blsKey", or_null(bls_key)),
        ("pledge", number(pledge)),
        ("cost", number(cost)),
        ("margin", margin),
        ("accountId", account),
        (
            "owners",
            Json::Array(owners.into_iter().map(Json::String).collect()),
        ),
        ("relays", Json::Array(relays)),
        ("metadata", or_null(metadata)),
        ("deposit", number(deposit)),
        ("numDelegators", number(delegator_count)),
        ("delegators", or_null(delegators)),
        ("retiring", or_null(retiring)),
        ("futureStakePoolParams", or_null(future)),
    ]))
}

/// The credential of each pool's reward account by the parameters in force, from the reply to
/// `GetPoolState`: `[parameters, future parameters, retiring, deposits]`, each a map from the pool.
pub(super) fn reward_accounts(
    d: &mut Decoder<'_>,
    era: u8,
) -> Result<BTreeMap<String, Credential>> {
    fields(d, 4, "pool state")?;
    let current = map(d, |d| Ok((hash::<28>(d)?, pool_params(d, era)?)))?;
    map(d, |d| {
        Ok((hash::<28>(d)?, pool_params(d, era).map(|_| ())?))
    })?;
    for _ in ["retiring", "deposits"] {
        map(d, |d| Ok((hash::<28>(d)?, d.u64()?)))?;
    }
    let accounts = current.into_iter();
    Ok(accounts
        .map(|(pool, params)| (pool, params.account.1))
        .collect())
}

pub(super) struct Params {
    pool: String,
    vrf: String,
    /// With its proof of possession, `null` if there is none.
    bls_key: Json,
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
    /// `StakePoolParams`.
    pub(super) fn params_json(self) -> Json {
        object([
            ("poolId", string(self.pool)),
            ("vrf", string(self.vrf)),
            ("blsKey", self.bls_key),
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

/// `era` is the index of the era that the reply is of, here and above.
pub(super) fn pool_params(d: &mut Decoder<'_>, era: u8) -> Result<Params> {
    // A pool with a BLS key has a field more, from Dijkstra on.
    let len = d.array()?;
    ensure!(
        len == Some(9) || (len == Some(10) && era >= DIJKSTRA),
        "pool parameters: expected 9 fields, got {len:?}"
    );
    let pool = hash::<28>(d)?;
    let vrf = hash::<32>(d)?;
    let bls_key = if len == Some(10) {
        nullable(d, |d| {
            fields(d, 2, "BLS key")?;
            let key = string(bls_key(d)?);
            let proof = hash_bytes::<{ PoolBlsKey::POSSESSION_PROOF_SIZE }>(d)?;
            check_bls_possession_proof(&proof).map_err(|e| anyhow!("a BLS proof: {e}"))?;
            let proof = string(hex::encode(proof));
            Ok(object([("blsPubKey", key), ("blsPossessionProof", proof)]))
        })?
    } else {
        None
    };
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
        bls_key: or_null(bls_key),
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
