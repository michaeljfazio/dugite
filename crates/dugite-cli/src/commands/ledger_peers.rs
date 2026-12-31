//! `query ledger-peer-snapshot`: the node's pools with their stake and relays, as cardano-cli
//! 11.7.0.0 prints them. The cases in `tests/fixtures/n2c_ledger_peers.json` hold what it printed.

use std::net::Ipv4Addr;

use anyhow::{bail, ensure, Result};
use minicbor::Decoder;

use super::ledger_json::{fields, hash, list, number, object, string};
use super::pool_state::iproute_ipv6;
use super::query::ratio_to_f64;
use super::tx_metadata::Json;
use dugite_primitives::haskell_show::haskell_show_double;

/// The version that the file names is that of its format, and not that of the connection
/// (ouroboros-network `LedgerPeers/Type.hs` L187, L198). A node reads no other one (L215).
const FORMAT: u16 = 23;

/// `[2, [point, magic, pools]]` for the big pools, `[3, ..]` for all of them.
pub(super) fn snapshot(d: &mut Decoder<'_>, all: bool) -> Result<Json> {
    fields(d, 2, "ledger peer snapshot")?;
    let (wanted, name) = if all {
        (3, "allLedgerPools")
    } else {
        (2, "bigLedgerPools")
    };
    let kind = d.u8()?;
    ensure!(kind == wanted, "a snapshot of kind {kind}, not {wanted}");
    fields(d, 3, "ledger peer snapshot")?;
    let point = point(d)?;
    let magic = d.u32()?;
    let pools = indefinite(d, |d| pool(d, all))?;
    Ok(object([
        ("NetworkMagic", number(magic)),
        ("NodeToClientVersion", number(FORMAT)),
        ("Point", point),
        (name, Json::Array(pools)),
    ]))
}

fn point(d: &mut Decoder<'_>) -> Result<Json> {
    Ok(match (d.array()?, d.u8()?) {
        (Some(1), 0) => string("origin"),
        (Some(3), 1) => object([
            ("blockPointSlot", number(d.u64()?)),
            ("blockPointHash", string(hash::<32>(d)?)),
        ]),
        other => bail!("not a point: {other:?}"),
    })
}

/// `[accumulated stake, stake, relays]`, without the first among all the pools.
fn pool(d: &mut Decoder<'_>, all: bool) -> Result<Json> {
    fields(d, if all { 2 } else { 3 }, "pool")?;
    let accumulated = if all { None } else { Some(share(d)?) };
    let stake = share(d)?;
    let relays = indefinite(d, relay)?;
    ensure!(!relays.is_empty(), "a pool without relays");
    let relays = Json::Array(relays);
    Ok(match accumulated {
        None => object([("relativeStake", stake), ("relays", relays)]),
        Some(accumulated) => object([
            ("accumulatedStake", accumulated),
            ("relativeStake", stake),
            ("relays", relays),
        ]),
    })
}

/// A `Rational` without a tag, printed as a `Double`.
fn share(d: &mut Decoder<'_>) -> Result<Json> {
    fields(d, 2, "share of the stake")?;
    let (numerator, denominator) = (d.u64()?, d.u64()?);
    ensure!(denominator != 0, "a share with the denominator 0");
    let share = ratio_to_f64(numerator, denominator);
    Ok(Json::Number(if share.fract() == 0.0 {
        share.to_string()
    } else {
        haskell_show_double(share)
    }))
}

/// A number that does not fit into its type is cut, as `fromInteger` does in cardano-cli.
fn relay(d: &mut Decoder<'_>) -> Result<Json> {
    let address = |port: i64, address: String| {
        object([("address", string(address)), ("port", number(port as u16))])
    };
    Ok(match (d.array()?, d.u8()?) {
        (Some(3), 0) => address(d.i64()?, domain(d)?),
        (Some(3), 1) => {
            let port = d.i64()?;
            let octets = numbers::<4>(d)?.map(|octet| octet as u8);
            address(port, Ipv4Addr::from(octets).to_string())
        }
        (Some(3), 2) => {
            let port = d.i64()?;
            let groups = numbers::<8>(d)?.map(|group| group as u16);
            address(port, iproute_ipv6(groups.into()))
        }
        (Some(2), 3) => object([("address", string(domain(d)?))]),
        other => bail!("not a relay: {other:?}"),
    })
}

fn domain(d: &mut Decoder<'_>) -> Result<String> {
    Ok(String::from_utf8(d.bytes()?.to_vec())?)
}

fn numbers<const N: usize>(d: &mut Decoder<'_>) -> Result<[i64; N]> {
    let numbers = indefinite(d, |d| Ok(d.i64()?))?;
    let Ok(numbers) = <[i64; N]>::try_from(numbers) else {
        bail!("an IP address that does not have {N} parts");
    };
    Ok(numbers)
}

/// cardano-cli refuses these lists where they have a length.
fn indefinite<T>(
    d: &mut Decoder<'_>,
    item: impl FnMut(&mut Decoder<'_>) -> Result<T>,
) -> Result<Vec<T>> {
    let start = d.position();
    ensure!(d.array()?.is_none(), "a list with a length");
    d.set_position(start);
    list(d, item)
}
