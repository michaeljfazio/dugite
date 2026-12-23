//! Where ledger peers come from, as cardano-node 11.2.4 decides it.
//!
//! Everything here mirrors ouroboros-network 2.1.1.0 / cardano-diffusion
//! 1.4.1.0 (revision f4bf3dd066553e48695800a4df0c5b0870060400, the pins of
//! cardano-node 11.2.4), ouroboros-consensus 5.5.0.0 and cardano-ledger-api
//! 1.15.0.0. "ON" below is `ouroboros-network/` in that revision.
//!
//! - The big-ledger-pool list from the ledger: [`ledger_pools`] and
//!   [`accumulate_big_ledger_stake`] (consensus `getPeers`, ledger
//!   `queryStakePoolRelays`, ON `LedgerPeers/Utils.hs`), computed in exact
//!   integers and rationals, never floats.
//! - The peer snapshot file: [`parse_peer_snapshot`] (ON `LedgerPeers/Type.hs`
//!   `FromJSON (LedgerPeerSnapshot BigLedgerPeers)`) and the startup checks
//!   [`check_peer_snapshot`] (cardano-node `Run.hs` `updateLedgerPeerSnapshot`).
//! - The choice between the two: [`stake_map_over_source`] (ON
//!   `LedgerPeers.hs` `stakeMapWithSlotOverSource`), keyed on the IMMUTABLE
//!   tip (`lpGetLatestSlot = getImmTipSlot`, consensus `Node.hs` L615).
//! - The answer to one request: [`LedgerPeersWorker::request`] (ON
//!   `LedgerPeers.hs` `ledgerPeersThread`: map lifetime, `pickPeers`, DNS,
//!   one address per domain, TTL 5 s).
//! - Bounded DNS: [`resolve_ledger_peers`] (ON `RootPeersDNS/`).
//!
//! Pool relay records are attacker-controlled: anyone can register a pool.
//! Every lookup here is bounded in time, in concurrency and in the number of
//! records it will look at; see [`DnsLimits`].

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dugite_ledger::state::LedgerState;
use dugite_network::peer::discovery::{DnsResolver, SrvRecord};
use dugite_primitives::transaction::Relay;
use num_bigint::BigInt;
use num_rational::BigRational;
use num_traits::{One, ToPrimitive, Zero};
use rand::{Rng, RngCore};

mod big_pool_count;
mod use_ledger_peers;
pub use big_pool_count::big_ledger_pool_count;
pub use use_ledger_peers::UseLedgerPeers;

// ── Relay access points ──────────────────────────────────────────────────────

/// A ledger relay access point (ON `PeerSelection/RelayAccessPoint.hs`
/// `LedgerRelayAccessPoint`): an address, a domain to look up with a fixed
/// port, or a domain to look up through `_cardano._tcp` SRV records.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RelayAccessPoint {
    /// `LedgerRelayAccessAddress ip port`.
    Address(SocketAddr),
    /// `LedgerRelayAccessDomain domain port`: A/AAAA, the given port.
    Domain { name: String, port: u16 },
    /// `LedgerRelayAccessSRVDomain domain`: SRV under `_cardano._tcp`.
    SrvDomain { name: String },
}

/// Map one registered relay as consensus `getPeers` does
/// (ouroboros-consensus 5.5.0.0 `Shelley/Ledger/PeerSelection.hs`):
///
/// - `SingleHostAddr` needs a port and an address. When it has both an IPv4
///   and an IPv6 address only the IPv4 one is used (the IPv4 clause matches
///   first); the IPv6 one is used only when there is no IPv4 address.
/// - `SingleHostName` with a port is a domain (A/AAAA, that port).
/// - `SingleHostName` without a port, and every `MultiHostName`, is an SRV
///   domain.
pub fn relay_access_point(relay: &Relay) -> Option<RelayAccessPoint> {
    match relay {
        Relay::SingleHostAddr {
            port: Some(port),
            ipv4: Some(v4),
            ..
        } => Some(RelayAccessPoint::Address(SocketAddr::new(
            IpAddr::V4((*v4).into()),
            *port,
        ))),
        Relay::SingleHostAddr {
            port: Some(port),
            ipv4: None,
            ipv6: Some(v6),
        } => Some(RelayAccessPoint::Address(SocketAddr::new(
            IpAddr::V6(dugite_primitives::transaction::ipv6_from_ledger_bytes(v6)),
            *port,
        ))),
        Relay::SingleHostAddr { .. } => None,
        Relay::SingleHostName {
            port: Some(port),
            dns_name,
        } => Some(RelayAccessPoint::Domain {
            name: dns_name.clone(),
            port: *port,
        }),
        Relay::SingleHostName {
            port: None,
            dns_name,
        } => Some(RelayAccessPoint::SrvDomain {
            name: dns_name.clone(),
        }),
        Relay::MultiHostName { dns_name } => Some(RelayAccessPoint::SrvDomain {
            name: dns_name.clone(),
        }),
    }
}

// ── The ledger as a source ───────────────────────────────────────────────────

/// One pool of the ledger's pool distribution that has a usable relay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerPool {
    /// The pool's stake in the SET snapshot, in lovelace. Only ratios of
    /// these matter: the cutoff renormalises over the pools listed.
    pub stake: u64,
    /// The pool's relays, current registration first, then the future
    /// (re-)registration's, each mapped by [`relay_access_point`]. Never empty.
    pub relays: Vec<RelayAccessPoint>,
}

/// The ledger's pools, as consensus `getPeers` lists them from the ledger
/// state it is given (the IMMUTABLE tip's, `getPeersFromCurrentLedger`).
///
/// cardano-ledger-api 1.15.0.0 `queryStakePoolRelays` (Query.hs L730-746)
/// iterates `nesPd`, the SET snapshot's pool distribution
/// (`Shelley/Rules/NewEpoch.hs` L169-194), and gives each pool the relays of
/// its current registration followed by its future one's; a pool with none is
/// left out. `getPeers` maps each relay, drops pools with no usable relay, and
/// sorts by stake descending, stable over `Map.toList` (pool key hash
/// ascending).
///
/// Without a SET snapshot there are none, though a MARK may exist: `nesPd` is the
/// mark from BEFORE the last boundary (`Conway/Rules/NewEpoch.hs` L178-187), so in
/// the first epoch after a Byron era, or after a genesis without stake, it is empty
/// too. A genesis with stake and a Mithril snapshot have a SET from the start.
pub fn ledger_pools(ls: &LedgerState) -> Vec<LedgerPool> {
    let Some(set) = ls.epochs.snapshots.set.as_ref() else {
        return Vec::new();
    };
    let ordered: BTreeMap<_, _> = set.pool_stake.iter().collect();
    let mut pools: Vec<LedgerPool> = ordered
        .into_iter()
        .filter_map(|(pool_id, stake)| {
            let current = ls.certs.pool_params.get(pool_id).map(|p| p.relays.iter());
            let future = ls
                .certs
                .future_pool_params
                .get(pool_id)
                .map(|p| p.relays.iter());
            let relays: Vec<RelayAccessPoint> = current
                .into_iter()
                .flatten()
                .chain(future.into_iter().flatten())
                .filter_map(relay_access_point)
                .collect();
            if relays.is_empty() {
                None
            } else {
                Some(LedgerPool {
                    stake: stake.0,
                    relays,
                })
            }
        })
        .collect();
    pools.sort_by_key(|p| std::cmp::Reverse(p.stake));
    pools
}

/// One big ledger pool: its accumulated relative stake (the map key in
/// cardano-node), its relative stake, and its relays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BigPool {
    /// `AccPoolStake`: relative stake of this pool and every pool before it.
    pub accumulated: BigRational,
    /// `PoolStake`: this pool's relative stake.
    pub relative: BigRational,
    /// Never empty.
    pub relays: Vec<RelayAccessPoint>,
}

/// `accumulateBigLedgerStake` (ON `api/lib/.../LedgerPeers/Utils.hs`
/// L28-57), exactly:
///
/// ```haskell
/// bigLedgerPeerQuota = 0.9
/// accumulateBigLedgerStake =
///     takeWhilePrev (\(acc, _) -> acc <= bigLedgerPeerQuota)
///     . go 0 . sortOn (Down . fst) . recomputeRelativeStake SingBigLedgerPeers
/// ```
///
/// The stakes are renormalised over the pools given, and a pool is kept iff
/// the accumulated stake of the pools BEFORE it is at most 9/10: the pool
/// that crosses 90% is kept, and when the pools before it reach exactly 90%
/// the next one is kept too. In integers: pool k is big iff
/// `10 * (stake of pools 1..k-1) <= 9 * total`. 60 equal pools give 55.
///
/// `pools` must be in [`ledger_pools`] order (stake descending, stable). With
/// a zero total cardano-node divides by zero; nothing is big here.
pub fn accumulate_big_ledger_stake(pools: &[LedgerPool]) -> Vec<BigPool> {
    let total: u128 = pools.iter().map(|p| u128::from(p.stake)).sum();
    if total == 0 {
        return Vec::new();
    }
    let total_big = BigInt::from(total);
    let mut out = Vec::new();
    let mut before: u128 = 0;
    for pool in &pools[..big_ledger_pool_count(pools.iter().map(|p| p.stake))] {
        let stake = u128::from(pool.stake);
        before += stake;
        out.push(BigPool {
            accumulated: BigRational::new(BigInt::from(before), total_big.clone()),
            relative: BigRational::new(BigInt::from(stake), total_big.clone()),
            relays: pool.relays.clone(),
        });
    }
    out
}

/// `bigLedgerPeerQuota`, 9/10.
pub fn big_ledger_peer_quota() -> BigRational {
    BigRational::new(BigInt::from(9), BigInt::from(10))
}

// ── The peer snapshot file ───────────────────────────────────────────────────

/// The `Point` of a peer snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotPoint {
    /// `"origin"`: cardano-node refuses it.
    Genesis,
    /// `{"blockPointSlot": s, "blockPointHash": h}`.
    Block { slot: u64, hash: Vec<u8> },
}

/// A parsed `LedgerBigPeerSnapshotV23`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerSnapshot {
    pub point: SnapshotPoint,
    pub network_magic: u32,
    /// The pools AS GIVEN: cardano-node neither re-sorts nor re-cuts them.
    pub pools: Vec<BigPool>,
}

impl PeerSnapshot {
    /// `pointSlot`: `None` for the genesis point.
    pub fn slot(&self) -> Option<u64> {
        match self.point {
            SnapshotPoint::Genesis => None,
            SnapshotPoint::Block { slot, .. } => Some(slot),
        }
    }
}

/// A JSON number's text as aeson's `Scientific`: the coefficient (all the
/// digits, signed) and the base-10 exponent (the `e` part minus the number
/// of fraction digits), with no normalisation, as aeson's decoder builds it.
/// `None` for text that is not a JSON number.
fn scientific(text: &str) -> Option<(BigInt, i64)> {
    let text = text.trim();
    let (mantissa, exponent) = match text.find(['e', 'E']) {
        Some(i) => {
            let e = &text[i + 1..];
            let digits = e.strip_prefix(['+', '-']).unwrap_or(e);
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            // An exponent past i64 is past every bound below.
            (
                &text[..i],
                e.parse::<i64>().unwrap_or(if e.starts_with('-') {
                    i64::MIN / 2
                } else {
                    i64::MAX / 2
                }),
            )
        }
        None => (text, 0),
    };
    let (negative, mantissa) = match mantissa.strip_prefix('-') {
        Some(m) => (true, m),
        None => (false, mantissa),
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, f),
        None => (mantissa, ""),
    };
    if int_part.is_empty()
        || !int_part.bytes().all(|b| b.is_ascii_digit())
        || (int_part.len() > 1 && int_part.starts_with('0'))
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
        || (mantissa.contains('.') && frac_part.is_empty())
    {
        return None;
    }
    let exponent = exponent.checked_sub(i64::try_from(frac_part.len()).ok()?)?;
    let mut coefficient: BigInt = format!("{int_part}{frac_part}").parse().ok()?;
    if negative {
        coefficient = -coefficient;
    }
    Some((coefficient, exponent))
}

fn pow10(n: u64) -> BigInt {
    num_traits::pow(BigInt::from(10), n as usize)
}

/// aeson's `FromJSON (Ratio a)` on a number (aeson 2.2.3.0
/// `Types/FromJSON.hs` L1708-1715): exact, when the base-10 exponent is in
/// [-1024, 1024].
fn scientific_rational((c, e): (BigInt, i64)) -> Option<BigRational> {
    if !(-1024..=1024).contains(&e) {
        return None;
    }
    Some(if e >= 0 {
        BigRational::from_integer(c * pow10(e as u64))
    } else {
        BigRational::new(c, pow10(e.unsigned_abs()))
    })
}

/// The integer a `Scientific` is, if it is one (`floatingOrInteger`).
fn scientific_integer((c, e): (BigInt, i64), max_digits: u64) -> Option<BigInt> {
    if c.is_zero() {
        return Some(c);
    }
    let digits = c.magnitude().to_string().len() as u64;
    if e >= 0 {
        // Past `max_digits` the value is out of every range asked for.
        if digits.saturating_add(e as u64) > max_digits {
            return None;
        }
        return Some(c * pow10(e as u64));
    }
    let shift = e.unsigned_abs();
    if shift >= digits.saturating_add(1) {
        return None; // 0 < |value| < 1
    }
    let scale = pow10(shift);
    (&c % &scale).is_zero().then(|| c / scale)
}

/// aeson's bounded integral instances (`Int`, `Word16`, `Word32`,
/// `Word64`: `parseBoundedIntegral`, `toBoundedInteger`): an integral
/// number in the type's range, whatever its spelling (`23`, `23.0`,
/// `2.3e1`).
fn json_bounded<T: TryFrom<BigInt>>(raw: &serde_json::value::RawValue) -> Option<T> {
    let value = scientific_integer(scientific(raw.get())?, 40)?;
    T::try_from(value).ok()
}

/// aeson's `Integer` instance (`parseIntegral`): an integral number whose
/// base-10 exponent is at most 1024.
fn json_integer(raw: &serde_json::value::RawValue) -> Option<BigInt> {
    let (c, e) = scientific(raw.get())?;
    if e > 1024 {
        return None;
    }
    // The exponent is the only bound: a number written out in full may be longer.
    scientific_integer((c, e), u64::MAX)
}

/// A stake: aeson's `FromJSON Rational`, read from the number's TEXT (going
/// through `serde_json::Value` would round it to an f64). A number with a
/// base-10 exponent in [-1024, 1024], or an object
/// `{"numerator": n, "denominator": d}` of integers with `d /= 0`.
fn json_rational(raw: &serde_json::value::RawValue, what: &str) -> Result<BigRational, String> {
    let text = raw.get().trim();
    if text.starts_with('{') {
        let obj: RawObject = serde_json::from_str(text)
            .map_err(|_| format!("{what}: expected a number or a ratio"))?;
        let part = |k: &str| {
            obj.get(k)
                .and_then(|r| json_integer(r))
                .ok_or_else(|| format!("{what}: \"{k}\" must be an integer"))
        };
        let (n, d) = (part("numerator")?, part("denominator")?);
        if d.is_zero() {
            return Err(format!("{what}: Ratio denominator was 0"));
        }
        return Ok(BigRational::new(n, d));
    }
    scientific(text)
        .and_then(scientific_rational)
        .ok_or_else(|| format!("{what}: not a usable number: {text}"))
}

type RawObject = std::collections::HashMap<String, Box<serde_json::value::RawValue>>;

/// Parse a ledger relay of a snapshot (ON `RelayAccessPoint.hs` L208-225):
/// with a `port` an IP literal is an address and anything else a domain made
/// fully qualified; without a usable `port` the address is an SRV domain.
fn json_relay(raw: &serde_json::value::RawValue, what: &str) -> Result<RelayAccessPoint, String> {
    let obj: RawObject =
        serde_json::from_str(raw.get()).map_err(|_| format!("{what}: expected an object"))?;
    let address: String = obj
        .get("address")
        .and_then(|a| serde_json::from_str(a.get()).ok())
        .ok_or_else(|| format!("{what}: missing \"address\""))?;
    let address = address.as_str();
    let fully_qualified = |d: &str| {
        if d.ends_with('.') {
            d.to_string()
        } else {
            format!("{d}.")
        }
    };
    // `o .: "port"` as an `Int`; any failure makes the relay an SRV domain.
    let port = obj.get("port").and_then(|p| json_bounded::<i64>(p));
    Ok(match port {
        // `fromIntegral :: Int -> PortNumber` wraps modulo 2^16.
        Some(port) => match address.parse::<IpAddr>() {
            Ok(ip) => RelayAccessPoint::Address(SocketAddr::new(ip, port as u16)),
            Err(_) => RelayAccessPoint::Domain {
                name: fully_qualified(address),
                port: port as u16,
            },
        },
        None => RelayAccessPoint::SrvDomain {
            name: fully_qualified(address),
        },
    })
}

/// Parse a peer snapshot file's contents as cardano-node does
/// (`FromJSON (LedgerPeerSnapshot BigLedgerPeers)`): `NodeToClientVersion`
/// must be 23; `Point`, `NetworkMagic` and `bigLedgerPools` are required; every
/// pool needs `accumulatedStake`, `relativeStake` (exact rationals) and a
/// non-empty `relays` list.
pub fn parse_peer_snapshot(text: &str) -> Result<PeerSnapshot, String> {
    let top: RawObject = serde_json::from_str(text)
        .map_err(|e| format!("LedgerPeerSnapshot: expected an object: {e}"))?;
    // `vNum :: Int <- v .: "NodeToClientVersion"`.
    let version = top
        .get("NodeToClientVersion")
        .and_then(|n| json_bounded::<i64>(n))
        .ok_or("LedgerPeerSnapshot: missing \"NodeToClientVersion\"")?;
    if version != 23 {
        return Err(format!(
            "Network.LedgerPeers.Type: parseJSON: failed to parse unsupported version {version}"
        ));
    }
    let point_raw = top
        .get("Point")
        .ok_or("LedgerPeerSnapshot: missing \"Point\"")?;
    let point = match serde_json::from_str::<String>(point_raw.get()) {
        Ok(s) if s == "origin" => SnapshotPoint::Genesis,
        Ok(_) => return Err("LedgerPeerSnapshot: invalid \"Point\"".into()),
        Err(_) => {
            let p: RawObject = serde_json::from_str(point_raw.get())
                .map_err(|_| "LedgerPeerSnapshot: invalid \"Point\"")?;
            // `SlotNo` is a `Word64`.
            let slot = p
                .get("blockPointSlot")
                .and_then(|s| json_bounded::<u64>(s))
                .ok_or("Point: missing or invalid \"blockPointSlot\"")?;
            let hash: String = p
                .get("blockPointHash")
                .and_then(|h| serde_json::from_str(h.get()).ok())
                .ok_or("Point: missing \"blockPointHash\"")?;
            let hash = hex::decode(hash).map_err(|e| format!("Point: blockPointHash: {e}"))?;
            SnapshotPoint::Block { slot, hash }
        }
    };
    // `NetworkMagic` is a `Word32`.
    let network_magic = top
        .get("NetworkMagic")
        .and_then(|m| json_bounded::<u32>(m))
        .ok_or("LedgerPeerSnapshot: missing or invalid \"NetworkMagic\"")?;
    let raw_pools: Vec<RawObject> = top
        .get("bigLedgerPools")
        .ok_or("LedgerPeerSnapshot: missing \"bigLedgerPools\"")
        .and_then(|r| {
            serde_json::from_str(r.get())
                .map_err(|_| "LedgerPeerSnapshot: \"bigLedgerPools\" must be a list of objects")
        })?;
    let mut pools = Vec::with_capacity(raw_pools.len());
    for (idx, p) in raw_pools.iter().enumerate() {
        let what = format!("bigLedgerPools[{idx}]");
        let accumulated = json_rational(
            p.get("accumulatedStake")
                .ok_or_else(|| format!("{what}: missing \"accumulatedStake\""))?,
            &what,
        )?;
        let relative = json_rational(
            p.get("relativeStake")
                .ok_or_else(|| format!("{what}: missing \"relativeStake\""))?,
            &what,
        )?;
        let relays: Vec<Box<serde_json::value::RawValue>> = p
            .get("relays")
            .and_then(|r| serde_json::from_str(r.get()).ok())
            .ok_or_else(|| format!("{what}: missing \"relays\""))?;
        if relays.is_empty() {
            return Err(format!("{what}: \"relays\" must not be empty"));
        }
        let relays = relays
            .iter()
            .map(|r| json_relay(r, &what))
            .collect::<Result<Vec<_>, _>>()?;
        pools.push(BigPool {
            accumulated,
            relative,
            relays,
        });
    }
    Ok(PeerSnapshot {
        point,
        network_magic,
        pools,
    })
}

/// Why cardano-node refuses to start with a peer snapshot.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PeerSnapshotError {
    /// The file could not be read or parsed (fatal in Genesis mode only).
    #[error("peer snapshot file {path}: {reason}")]
    Unreadable { path: String, reason: String },
    /// `GenesisPoint is not a valid value in the peer snapshot file`.
    #[error(
        "peer snapshot file {path}: GenesisPoint is not a valid value in the peer snapshot file"
    )]
    GenesisPoint { path: String },
    /// `NetworkMagic <ours> doesn't match peer snapshot NetworkMagic <file>`.
    #[error("peer snapshot file {path}: NetworkMagic {ours} doesn't match peer snapshot NetworkMagic {file}")]
    WrongMagic { path: String, ours: u32, file: u32 },
    /// `LedgerPeerSnapshotTooOld`.
    #[error(
        "peer snapshot file {path} is too old: it is at slot {file_slot}, \
         but useLedgerAfterSlot is {use_ledger_after}"
    )]
    TooOld {
        path: String,
        use_ledger_after: u64,
        file_slot: u64,
    },
}

/// What the node does with a configured peer snapshot.
#[derive(Debug)]
pub enum PeerSnapshotDecision {
    /// No snapshot: none configured, or ledger peers are off.
    None,
    /// Use this snapshot.
    Use(PeerSnapshot),
    /// Praos mode, unreadable file: log the error and run without it.
    DroppedUnreadable(PeerSnapshotError),
}

/// What a SIGHUP reload does with the peer snapshot.
#[derive(Debug)]
pub enum PeerSnapshotReload {
    /// Replace the snapshot (`None`: run without one).
    Set(Option<PeerSnapshot>),
    /// Keep the current one: the new file is older than
    /// `useLedgerAfterSlot`.
    Keep(PeerSnapshotError),
}

/// cardano-node 11.2.4 `Run.hs` `updateLedgerPeerSnapshot` on a SIGHUP
/// (`isStartup = False`, L748-794), after the topology is reread:
///
/// - `DontUseLedgerPeers`, or no `peerSnapshotFile`: no snapshot;
/// - unreadable, a `GenesisPoint`, or a wrong `NetworkMagic`: the error is
///   traced (`NetworkConfigUpdateError`) and the node runs without a snapshot,
///   in either mode (`oops` is `empty` off startup);
/// - `After n` with the file's slot below `n`: `LedgerPeerSnapshotTooOld` is
///   thrown in the signal handler's own thread (GHC runs handlers with
///   `forkIO`), so the node keeps running and the snapshot is not written:
///   the current one stays. Unlike at startup, it is not fatal.
///
/// `contents` is the file's text, or the read error; `None` when the
/// topology names no snapshot.
pub fn reload_peer_snapshot(
    path: &str,
    contents: Option<Result<String, String>>,
    use_ledger_peers: UseLedgerPeers,
    network_magic: u32,
) -> (PeerSnapshotReload, Option<PeerSnapshotError>) {
    let Some(contents) = contents else {
        return (PeerSnapshotReload::Set(None), None);
    };
    match check_peer_snapshot(path, contents, use_ledger_peers, network_magic, false) {
        Ok(PeerSnapshotDecision::Use(s)) => (PeerSnapshotReload::Set(Some(s)), None),
        Ok(PeerSnapshotDecision::None) => (PeerSnapshotReload::Set(None), None),
        Ok(PeerSnapshotDecision::DroppedUnreadable(e)) => (PeerSnapshotReload::Set(None), Some(e)),
        Err(e @ PeerSnapshotError::TooOld { .. }) => (PeerSnapshotReload::Keep(e), None),
        Err(e) => (PeerSnapshotReload::Set(None), Some(e)),
    }
}

/// cardano-node 11.2.4 `Run.hs` `updateLedgerPeerSnapshot` (L762-792), at
/// startup:
///
/// - `DontUseLedgerPeers`, or no `peerSnapshotFile`: no snapshot.
/// - unreadable: fatal in Genesis mode, dropped (traced) in Praos mode;
/// - `GenesisPoint`: fatal; wrong `NetworkMagic`: fatal;
/// - `After n` with the file's slot below `n`: fatal (`LedgerPeerSnapshotTooOld`
///   is thrown in either mode).
///
/// `contents` is the file's text, or the read error.
pub fn check_peer_snapshot(
    path: &str,
    contents: Result<String, String>,
    use_ledger_peers: UseLedgerPeers,
    network_magic: u32,
    genesis_mode: bool,
) -> Result<PeerSnapshotDecision, PeerSnapshotError> {
    let after = match use_ledger_peers {
        UseLedgerPeers::Dont => return Ok(PeerSnapshotDecision::None),
        UseLedgerPeers::Always => None,
        UseLedgerPeers::After(slot) => Some(slot),
    };
    let snapshot = match contents.and_then(|text| parse_peer_snapshot(&text)) {
        Ok(s) => s,
        Err(reason) => {
            let err = PeerSnapshotError::Unreadable {
                path: path.to_string(),
                reason,
            };
            return if genesis_mode {
                Err(err)
            } else {
                Ok(PeerSnapshotDecision::DroppedUnreadable(err))
            };
        }
    };
    let file_slot = match snapshot.point {
        SnapshotPoint::Block { slot, .. } if snapshot.network_magic == network_magic => slot,
        SnapshotPoint::Genesis => {
            return Err(PeerSnapshotError::GenesisPoint {
                path: path.to_string(),
            })
        }
        SnapshotPoint::Block { .. } => {
            return Err(PeerSnapshotError::WrongMagic {
                path: path.to_string(),
                ours: network_magic,
                file: snapshot.network_magic,
            })
        }
    };
    if let Some(after) = after {
        if file_slot < after {
            return Err(PeerSnapshotError::TooOld {
                path: path.to_string(),
                use_ledger_after: after,
                file_slot,
            });
        }
    }
    Ok(PeerSnapshotDecision::Use(snapshot))
}

// ── The source maps ──────────────────────────────────────────────────────────

/// Which ledger peers a request is for (`LedgerPeersKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerPeersKind {
    /// Any pool's, by the square root of its stake.
    All,
    /// A big pool's, by its stake.
    Big,
}

/// Accumulated stake -> relays. The one of the big ledger peers is built like
/// `Map.fromAscList` (a later entry with an equal key wins), the one of all is
/// [`all_map`].
pub type BigPeerMap = BTreeMap<BigRational, Vec<RelayAccessPoint>>;

/// The two maps `ledgerPeersThread` keeps.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceMaps {
    /// `peerMap`: every pool.
    pub all: BigPeerMap,
    /// `bigPeerMap`.
    pub big: BigPeerMap,
    /// `cachedSlot`: the snapshot slot the maps were built from, if any.
    pub cached_slot: Option<u64>,
}

/// Which source the maps came from (for tests and diagnostics).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Snapshot,
    Ledger,
    None,
}

fn big_map(pools: impl IntoIterator<Item = BigPool>) -> BigPeerMap {
    let mut m = BTreeMap::new();
    for p in pools {
        m.insert(p.accumulated, p.relays);
    }
    m
}

/// `accPoolStake` (ON `LedgerPeers.hs` L110-129) with `recomputeRelativeStake
/// SingAllLedgerPeers` (`LedgerPeers/Utils.hs` L62-89): each pool weighs the square
/// root of its stake, as a double. The stakes may be in any unit, as only their
/// ratios count. Of two equal keys the first pool's stays, so a pool with no stake is
/// not picked. If no pool has any, cardano-node divides by zero; the map is empty
/// here.
fn all_map(pools: impl Iterator<Item = (f64, Vec<RelayAccessPoint>)>) -> BigPeerMap {
    let mut total = BigRational::zero();
    let mut accumulated = Vec::new();
    for (stake, relays) in pools {
        let Some(weight) = BigRational::from_float(stake.sqrt()) else {
            continue;
        };
        total += weight;
        accumulated.push((total.clone(), relays));
    }
    let mut map = BigPeerMap::new();
    if !total.is_zero() {
        for (stake, relays) in accumulated {
            map.entry(stake / &total).or_insert(relays);
        }
    }
    map
}

/// `stakeMapWithSlotOverSource` (ON `LedgerPeers.hs` L403-445):
///
/// - the snapshot, if its slot is at or past the immutable tip's (Origin
///   counts as 0) and at or past `useLedgerAfterSlot` (`Always` counts as 0);
///   rebuilt only when its slot differs from the cached one;
/// - else the ledger, if `getLedgerPeers` makes it available
///   ([`UseLedgerPeers::ledger_peers_available`]);
/// - else nothing.
///
/// `ledger` is called only when the ledger is the source.
pub fn stake_map_over_source(
    previous: &SourceMaps,
    immutable_tip_slot: Option<u64>,
    use_ledger_peers: UseLedgerPeers,
    snapshot: Option<&PeerSnapshot>,
    ledger: impl FnOnce() -> Vec<LedgerPool>,
) -> (SourceMaps, Source) {
    let use_ledger_after = match use_ledger_peers {
        UseLedgerPeers::After(slot) => slot,
        _ => 0,
    };
    if let Some(snapshot) = snapshot {
        if let Some(snapshot_slot) = snapshot.slot() {
            if snapshot_slot >= immutable_tip_slot.unwrap_or(0) && snapshot_slot >= use_ledger_after
            {
                if previous.cached_slot == Some(snapshot_slot) {
                    return (previous.clone(), Source::Snapshot);
                }
                return (
                    SourceMaps {
                        all: all_map(
                            snapshot
                                .pools
                                .iter()
                                .map(|p| (p.relative.to_f64().unwrap_or(0.0), p.relays.clone())),
                        ),
                        big: big_map(snapshot.pools.iter().cloned()),
                        cached_slot: Some(snapshot_slot),
                    },
                    Source::Snapshot,
                );
            }
        }
    }
    if use_ledger_peers.ledger_peers_available(immutable_tip_slot) {
        let pools = ledger();
        return (
            SourceMaps {
                all: all_map(pools.iter().map(|p| (p.stake as f64, p.relays.clone()))),
                big: big_map(accumulate_big_ledger_stake(&pools)),
                cached_slot: None,
            },
            Source::Ledger,
        );
    }
    (SourceMaps::default(), Source::None)
}

/// `pickPeers` (ON `LedgerPeers.hs` L158-211): `n` draws WITH replacement, each
/// `x = r / maxBound @Word64` for a uniform `r`, times 0.9 for big ledger peers, the
/// pool at `Map.lookupGE x`, then one of its relays uniformly. No picks when the
/// all-ledger-peers map is empty.
pub fn pick_ledger_peers(
    rng: &mut impl RngCore,
    maps: &SourceMaps,
    kind: LedgerPeersKind,
    n: usize,
) -> Vec<RelayAccessPoint> {
    if maps.all.is_empty() {
        return Vec::new();
    }
    let (map, quota) = match kind {
        LedgerPeersKind::All => (&maps.all, BigRational::one()),
        LedgerPeersKind::Big => (&maps.big, big_ledger_peer_quota()),
    };
    let max = BigInt::from(u64::MAX);
    let mut picked = Vec::with_capacity(n);
    for _ in 0..n {
        let r: u64 = rng.next_u64();
        let x = BigRational::new(BigInt::from(r), max.clone()) * &quota;
        if let Some((_, relays)) = map.range(x..).next() {
            let ix = rng.random_range(0..relays.len());
            picked.push(relays[ix].clone());
        }
    }
    picked
}

// ── DNS ──────────────────────────────────────────────────────────────────────

/// Bounds on resolving ledger relays.
///
/// Haskell's are `maxDNSConcurrency = 8` lookups at once for ledger peers
/// (ON `RootPeersDNS/DNSSemaphore.hs` L16-17) and a per-query timeout of the
/// resolver's `resolvTimeout`, 3 s by default (`DNSActions.hs` L292-295). An
/// SRV answer is followed to exactly ONE target, then one A/AAAA lookup:
/// there is no recursion. Haskell sets no limit on the number of SRV records
/// in an answer; the DNS message size bounds it on the wire (a 64 KiB TCP
/// answer holds at most ~3,450 SRV records), so `max_srv_records` is a
/// resource guard set above that bound: it never trims a real answer and
/// bounds what an injected or misbehaving resolver can hand back.
#[derive(Debug, Clone, Copy)]
pub struct DnsLimits {
    pub max_concurrency: usize,
    pub query_timeout: Duration,
    pub max_srv_records: usize,
    pub lookup_type: DnsLookupType,
}

/// Which address queries a domain gets (ON `DNSActions.hs` L117-119
/// `DNSLookupType`), chosen by the sockets the node bound (ON
/// `Diffusion.hs` L447-451): an IPv4 socket only, A; IPv6 only, AAAA; both,
/// both, concurrently, each with its own timeout, keeping whichever
/// answered (`domainLookupWithTTL`, L543-563: the AAAA answers, then the A
/// answers).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DnsLookupType {
    AOnly,
    AaaaOnly,
    AAndAaaa,
}

impl DnsLookupType {
    /// The lookup type of a node listening on `listen` (dugite binds one
    /// socket).
    pub fn for_listen_addr(listen: SocketAddr) -> Self {
        match listen {
            SocketAddr::V4(_) => Self::AOnly,
            SocketAddr::V6(_) => Self::AaaaOnly,
        }
    }
}

impl Default for DnsLimits {
    fn default() -> Self {
        Self {
            max_concurrency: 8,
            query_timeout: Duration::from_secs(3),
            max_srv_records: 4096,
            lookup_type: DnsLookupType::AAndAaaa,
        }
    }
}

/// `srvRecordLookupWithTTL`'s choice of target (ON `DNSActions.hs`
/// L416-488): drop root (`.`) targets, keep only the lowest priority, and
/// draw one record by weight: `pick = randomR (0, sum)`, then the first
/// record whose running weight sum is `>= pick`. The sums are `Word16`
/// (`aggregate`, L474-476), so they wrap modulo 65536, and where two records
/// share a running sum the first keeps it (`Map.fromList` over the reversed
/// list keeps the last element, the earliest record).
fn choose_srv_target(rng: &mut impl RngCore, mut records: Vec<SrvRecord>) -> Option<SrvRecord> {
    records.retain(|r| !(r.target.is_empty() || r.target == "."));
    let top = records.iter().map(|r| r.priority).min()?;
    let group: Vec<SrvRecord> = records.into_iter().filter(|r| r.priority == top).collect();
    if group.len() == 1 {
        return group.into_iter().next();
    }
    let mut cdf: BTreeMap<u16, usize> = BTreeMap::new();
    let mut upper: u16 = 0;
    for (i, r) in group.iter().enumerate() {
        upper = upper.wrapping_add(r.weight);
        cdf.entry(upper).or_insert(i);
    }
    let pick = rng.random_range(0..=upper);
    let (_, &i) = cdf.range(pick..).next()?;
    group.into_iter().nth(i)
}

async fn timed<T>(limit: Duration, fut: impl std::future::Future<Output = T>) -> Option<T> {
    tokio::time::timeout(limit, fut).await.ok()
}

/// `domainLookupWithTTL` (ON `DNSActions.hs` L527-563): the queries of
/// `limits.lookup_type`, each bounded by `limits.query_timeout` on its own.
async fn lookup_addresses(
    resolver: &dyn DnsResolver,
    host: &str,
    limits: DnsLimits,
) -> Vec<IpAddr> {
    let t = limits.query_timeout;
    match limits.lookup_type {
        DnsLookupType::AOnly => timed(t, resolver.a_lookup(host)).await.unwrap_or_default(),
        DnsLookupType::AaaaOnly => timed(t, resolver.aaaa_lookup(host))
            .await
            .unwrap_or_default(),
        DnsLookupType::AAndAaaa => {
            let (v6, v4) = tokio::join!(
                timed(t, resolver.aaaa_lookup(host)),
                timed(t, resolver.a_lookup(host))
            );
            v6.unwrap_or_default()
                .into_iter()
                .chain(v4.unwrap_or_default())
                .collect()
        }
    }
}

/// Resolve one domain relay to its addresses, bounded by `limits`.
async fn resolve_one(
    resolver: &dyn DnsResolver,
    point: &RelayAccessPoint,
    limits: DnsLimits,
    rng_seed: u64,
) -> BTreeSet<SocketAddr> {
    use rand::SeedableRng;
    match point {
        RelayAccessPoint::Address(addr) => [*addr].into_iter().collect(),
        RelayAccessPoint::Domain { name, port } => lookup_addresses(resolver, name, limits)
            .await
            .into_iter()
            .map(|ip| SocketAddr::new(ip, *port))
            .collect(),
        RelayAccessPoint::SrvDomain { name } => {
            let Some(Ok(mut records)) =
                timed(limits.query_timeout, resolver.srv_lookup(name)).await
            else {
                return BTreeSet::new();
            };
            records.truncate(limits.max_srv_records);
            let mut rng = rand::rngs::StdRng::seed_from_u64(rng_seed);
            let Some(target) = choose_srv_target(&mut rng, records) else {
                return BTreeSet::new();
            };
            lookup_addresses(resolver, &target.target, limits)
                .await
                .into_iter()
                .map(|ip| SocketAddr::new(ip, target.port))
                .collect()
        }
    }
}

/// `resolveLedgerPeers` (ON `RootPeersDNS/LedgerPeers.hs`): look every domain
/// up concurrently, at most `limits.max_concurrency` at once, each query
/// bounded by `limits.query_timeout`. Returns each domain's address set
/// (a failed or timed-out lookup gives an empty set).
pub async fn resolve_ledger_peers(
    resolver: Arc<dyn DnsResolver>,
    domains: Vec<RelayAccessPoint>,
    limits: DnsLimits,
    rng: &mut impl RngCore,
) -> BTreeMap<RelayAccessPoint, BTreeSet<SocketAddr>> {
    let semaphore = Arc::new(tokio::sync::Semaphore::new(limits.max_concurrency.max(1)));
    let unique: BTreeSet<RelayAccessPoint> = domains.into_iter().collect();
    let mut tasks = tokio::task::JoinSet::new();
    for point in unique {
        let resolver = resolver.clone();
        let semaphore = semaphore.clone();
        let seed = rng.next_u64();
        tasks.spawn(async move {
            let _permit = semaphore.acquire_owned().await.ok();
            let addrs = resolve_one(resolver.as_ref(), &point, limits, seed).await;
            (point, addrs)
        });
    }
    let mut out = BTreeMap::new();
    while let Some(res) = tasks.join_next().await {
        if let Ok((point, addrs)) = res {
            out.insert(point, addrs);
        }
    }
    out
}

// ── The ledger-peers worker ──────────────────────────────────────────────────

/// `short_PEER_LIST_LIFE_TIME`: the source maps' lifetime while the
/// all-ledger-peers map is empty and ledger peers are enabled.
pub const SHORT_PEER_LIST_LIFE_TIME: Duration = Duration::from_secs(30);
/// `long_PEER_LIST_LIFE_TIME`: their lifetime otherwise.
pub const LONG_PEER_LIST_LIFE_TIME: Duration = Duration::from_secs(1847);
/// The TTL of an answer, "used as re-request interval by the governor".
pub const LEDGER_PEERS_TTL: Duration = Duration::from_secs(5);
/// The TTL of the public roots answered when there is no source:
/// `ttlForResults` (`RootPeersDNS/LocalRootPeers.hs` L327-333) is the largest
/// of the DNS answers' TTLs clipped to 60..900 s, and `minTTL` (60 s) with no
/// DNS answer (addresses given as IPs). dugite's resolver does not report
/// record TTLs, so names count as answering with the minimum.
pub const PUBLIC_ROOTS_TTL: Duration = Duration::from_secs(60);

/// What a request reads about the immutable tip.
pub trait ImmutableLedger: Send + Sync {
    /// The immutable tip's slot, `None` at Origin (`lpGetLatestSlot`).
    fn immutable_tip_slot(&self) -> Option<u64>;
    /// [`ledger_pools`] of the immutable tip's ledger state.
    fn immutable_ledger_pools(&self) -> Vec<LedgerPool>;
}

impl ImmutableLedger for dugite_ledger::ledger_seq::LedgerSeq {
    fn immutable_tip_slot(&self) -> Option<u64> {
        self.anchor_point().slot().map(|s| s.0)
    }
    fn immutable_ledger_pools(&self) -> Vec<LedgerPool> {
        ledger_pools(self.anchor_state())
    }
}

/// A resolver whose every query is bounded: one that is not answered in time has no
/// answer.
struct BoundedDnsResolver {
    inner: Arc<dyn DnsResolver>,
    query_timeout: Duration,
}

#[async_trait::async_trait]
impl DnsResolver for BoundedDnsResolver {
    async fn srv_lookup(&self, host: &str) -> Result<Vec<SrvRecord>, String> {
        timed(self.query_timeout, self.inner.srv_lookup(host))
            .await
            .unwrap_or_else(|| Err("no answer in time".to_string()))
    }
    async fn a_aaaa_lookup(&self, host: &str) -> Vec<IpAddr> {
        timed(self.query_timeout, self.inner.a_aaaa_lookup(host))
            .await
            .unwrap_or_default()
    }
}

/// `publicRootPeersProvider` (ouroboros-network 2.1.1.0
/// `RootPeersDNS/PublicRootPeers.hs` L92-131): every access point looked up, at
/// most `limits.max_concurrency` at once, every address kept, with `ttlForResults`
/// of the answers' TTLs. A name that is not answered in time gives no address and
/// takes none from the others.
///
/// Our lookup tries a name as an SRV record first and then as a host, so it can be
/// several queries, one after the other, each with its own time.
async fn resolve_public_roots(
    resolver: Arc<dyn DnsResolver>,
    roots: Vec<(String, u16)>,
    limits: DnsLimits,
) -> (BTreeSet<SocketAddr>, Duration) {
    use futures::StreamExt;
    let resolver = Arc::new(BoundedDnsResolver {
        inner: resolver,
        query_timeout: limits.query_timeout,
    });
    let addrs = futures::stream::iter(roots)
        .map(move |(host, port)| {
            let resolver = resolver.clone();
            async move {
                dugite_network::peer::discovery::resolve_with_srv(&*resolver, &host, port).await
            }
        })
        .buffer_unordered(limits.max_concurrency.max(1))
        .flat_map(futures::stream::iter)
        .collect()
        .await;
    (addrs, PUBLIC_ROOTS_TTL)
}

/// When cardano-node's governor compares the peer snapshot with the chain
/// (`jobVerifyPeerSnapshot`). It changes nothing: the result is logged.
///
/// A comparison starts when the ledger state judgement turns `TooOld` while a
/// snapshot is in use (`monitorLedgerStateJudgement`, cardano-diffusion 1.4.1.0
/// `Governor/Monitor.hs` L517-535, Genesis mode only). A snapshot with another point
/// sets the judgement known to the governor to `YoungEnough`
/// (`ledgerPeerSnapshotExtraStateChange`, `Governor/Types.hs` L172-173), so that a
/// node which is behind compares again. That is also how the first one starts.
#[derive(Default)]
pub struct PeerSnapshotCheck {
    /// The point of the last snapshot. It stays when the snapshot goes away.
    point: Option<SnapshotPoint>,
    /// The judgement known to the governor is `TooOld`.
    too_old: bool,
    /// The slot and hash of the comparisons that wait for their slot.
    waiting: Vec<(u64, Vec<u8>)>,
}

impl PeerSnapshotCheck {
    /// One round of the governor: the snapshot in use and the judgement now.
    pub fn observe(&mut self, point: Option<&SnapshotPoint>, too_old: bool) {
        if let Some(point) = point.filter(|p| self.point.as_ref() != Some(*p)) {
            self.point = Some(point.clone());
            self.too_old = false;
        }
        if too_old && !self.too_old {
            if let Some(SnapshotPoint::Block { slot, hash }) = &self.point {
                self.waiting.push((*slot, hash.clone()));
            }
        }
        self.too_old = too_old;
    }

    /// The comparisons whose slot the immutable tip has reached. Each is for the
    /// immutable block at that slot, or the first one after it
    /// (`waitForImmutableBlock`, ouroboros-consensus 5.5.0.0 `Impl/Query.hs`
    /// L510-534).
    pub fn take_due(&mut self, immutable_tip: u64) -> Vec<(u64, Vec<u8>)> {
        let (due, waiting) = std::mem::take(&mut self.waiting)
            .into_iter()
            .partition(|(slot, _)| *slot <= immutable_tip);
        self.waiting = waiting;
        due
    }
}

/// `ledgerPeersThread`'s state and its handling of one request (ON `LedgerPeers.hs` L225-357).
pub struct LedgerPeersWorker {
    use_ledger_peers: UseLedgerPeers,
    snapshot: Option<PeerSnapshot>,
    resolver: Arc<dyn DnsResolver>,
    limits: DnsLimits,
    maps: SourceMaps,
    /// When the maps were last rebuilt; `None` until the first request
    /// (`oldTs = Time 0`, so the first request always rebuilds).
    built_at: Option<Instant>,
    last_source: Source,
    rng: rand::rngs::StdRng,
}

impl LedgerPeersWorker {
    pub fn new(
        use_ledger_peers: UseLedgerPeers,
        snapshot: Option<PeerSnapshot>,
        resolver: Arc<dyn DnsResolver>,
        limits: DnsLimits,
        rng: rand::rngs::StdRng,
    ) -> Self {
        Self {
            use_ledger_peers,
            snapshot,
            resolver,
            limits,
            maps: SourceMaps::default(),
            built_at: None,
            last_source: Source::None,
            rng,
        }
    }

    /// Replace the peer snapshot (a SIGHUP reload: [`reload_peer_snapshot`]).
    /// The maps are not rebuilt before their lifetime is up, as cardano-node's
    /// worker reads the snapshot only when it rebuilds them.
    pub fn set_snapshot(&mut self, snapshot: Option<PeerSnapshot>) {
        self.snapshot = snapshot;
    }

    /// Replace `useLedgerAfterSlot` (a SIGHUP reload of the topology); the
    /// worker reads it at every request (`wlpGetUseLedgerPeers`).
    pub fn set_use_ledger_peers(&mut self, use_ledger_peers: UseLedgerPeers) {
        self.use_ledger_peers = use_ledger_peers;
    }

    /// The current peer snapshot.
    pub fn snapshot(&self) -> Option<&PeerSnapshot> {
        self.snapshot.as_ref()
    }

    /// The configured public roots for a request the worker answered
    /// `Nothing`. The lookups borrow nothing from the worker, so that they do not
    /// keep it locked.
    pub fn public_roots(
        &self,
        roots: Vec<(String, u16)>,
    ) -> impl std::future::Future<Output = (BTreeSet<SocketAddr>, Duration)> + Send + use<> {
        resolve_public_roots(self.resolver.clone(), roots, self.limits)
    }

    /// The source the current maps came from.
    pub fn source(&self) -> Source {
        self.last_source
    }

    /// The current maps.
    pub fn maps(&self) -> &SourceMaps {
        &self.maps
    }

    fn life_time(&self) -> Duration {
        if self.maps.all.is_empty() && self.use_ledger_peers.is_enabled() {
            SHORT_PEER_LIST_LIFE_TIME
        } else {
            LONG_PEER_LIST_LIFE_TIME
        }
    }

    /// Rebuild the maps if they are older than their lifetime.
    pub fn refresh(&mut self, now: Instant, ledger: &dyn ImmutableLedger) {
        let stale = match self.built_at {
            None => true,
            Some(at) => now.saturating_duration_since(at) > self.life_time(),
        };
        if !stale {
            return;
        }
        let (maps, source) = match self.use_ledger_peers {
            UseLedgerPeers::Dont => (SourceMaps::default(), Source::None),
            ulp => stake_map_over_source(
                &self.maps,
                ledger.immutable_tip_slot(),
                ulp,
                self.snapshot.as_ref(),
                || ledger.immutable_ledger_pools(),
            ),
        };
        self.maps = maps;
        self.last_source = source;
        self.built_at = Some(now);
    }

    /// Answer a request for `n` ledger peers: `None` when both maps are
    /// empty (the governor then gets public roots instead), else the picked
    /// addresses, domains resolved and one address kept per domain, with the
    /// TTL of [`LEDGER_PEERS_TTL`].
    pub async fn request(
        &mut self,
        now: Instant,
        kind: LedgerPeersKind,
        n: usize,
        ledger: &dyn ImmutableLedger,
    ) -> Option<(BTreeSet<SocketAddr>, Duration)> {
        self.refresh(now, ledger);
        self.answer(kind, n).await
    }

    /// The answer from the current maps (call [`Self::refresh`] first). The
    /// split lets a caller hold its ledger lock only for the refresh, not
    /// across DNS.
    pub async fn answer(
        &mut self,
        kind: LedgerPeersKind,
        n: usize,
    ) -> Option<(BTreeSet<SocketAddr>, Duration)> {
        if self.maps.all.is_empty() && self.maps.big.is_empty() {
            return None;
        }
        let picked = pick_ledger_peers(&mut self.rng, &self.maps, kind, n);
        let mut addrs: BTreeSet<SocketAddr> = BTreeSet::new();
        let mut domains = Vec::new();
        for p in picked {
            match p {
                RelayAccessPoint::Address(a) => {
                    addrs.insert(a);
                }
                other => domains.push(other),
            }
        }
        let resolved =
            resolve_ledger_peers(self.resolver.clone(), domains, self.limits, &mut self.rng).await;
        for set in resolved.into_values() {
            if set.is_empty() {
                continue;
            }
            let ix = self.rng.random_range(0..set.len());
            if let Some(a) = set.into_iter().nth(ix) {
                addrs.insert(a);
            }
        }
        Some((addrs, LEDGER_PEERS_TTL))
    }
}

/// A rational's exact value as `num/den`, for logs.
pub fn show_rational(r: &BigRational) -> String {
    if r.denom().is_one() {
        r.numer().to_string()
    } else if r.is_zero() {
        "0".into()
    } else {
        format!("{}/{}", r.numer(), r.denom())
    }
}

#[cfg(test)]
#[path = "ledger_peers_tests.rs"]
mod tests;
