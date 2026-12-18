//! Where big ledger peers come from, as cardano-node 11.2.4 decides it.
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
use num_traits::{One, Zero};
use rand::{Rng, RngCore};

// ── Configuration: useLedgerAfterSlot ────────────────────────────────────────

/// The topology's `useLedgerAfterSlot`, decoded as cardano-node does
/// (ON `orphan-instances/Ouroboros/Network/OrphanInstances.hs` L250-257):
/// a positive slot is `After slot`, `0` is `Always`, a negative value is
/// `DontUseLedgerPeers`, and an absent key is `DontUseLedgerPeers` (L215).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UseLedgerPeers {
    /// `DontUseLedgerPeers`.
    Dont,
    /// `UseLedgerPeers Always`.
    Always,
    /// `UseLedgerPeers (After slot)`.
    After(u64),
}

impl UseLedgerPeers {
    /// Decode the topology value.
    pub fn from_topology(use_ledger_after_slot: Option<i64>) -> Self {
        match use_ledger_after_slot {
            None => UseLedgerPeers::Dont,
            Some(s) if s < 0 => UseLedgerPeers::Dont,
            Some(0) => UseLedgerPeers::Always,
            Some(s) => UseLedgerPeers::After(s as u64),
        }
    }

    /// `isLedgerPeersEnabled`.
    pub fn is_enabled(self) -> bool {
        !matches!(self, UseLedgerPeers::Dont)
    }

    /// `getLedgerPeers`' gate (ON `LedgerPeers.hs` L97-113): `Always`
    /// regardless of the slot, `After slot` once the immutable tip is AT a
    /// slot `>= slot`. Origin never passes an `After` gate.
    pub fn ledger_peers_available(self, immutable_tip_slot: Option<u64>) -> bool {
        match (self, immutable_tip_slot) {
            (UseLedgerPeers::Always, _) => true,
            (UseLedgerPeers::After(after), Some(cur)) => cur >= after,
            _ => false,
        }
    }
}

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
    for pool in pools {
        if before * 10 > total * 9 {
            break;
        }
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

/// An exact decimal literal (a JSON number's text) as a rational: aeson reads
/// `Rational` from the number's `Scientific` value, with no float rounding.
pub fn parse_decimal_rational(text: &str) -> Option<BigRational> {
    let text = text.trim();
    let (mantissa, exponent) = match text.find(['e', 'E']) {
        Some(i) => (&text[..i], text[i + 1..].parse::<i64>().ok()?),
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
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
        || (mantissa.contains('.') && frac_part.is_empty())
    {
        return None;
    }
    // A huge exponent is a resource attack on the bignum, not a stake.
    let exponent = exponent.checked_sub(frac_part.len() as i64)?;
    if exponent.unsigned_abs() > 400 {
        return None;
    }
    let digits: BigInt = format!("{int_part}{frac_part}").parse().ok()?;
    let ten = BigInt::from(10);
    let scale = num_traits::pow(ten, exponent.unsigned_abs() as usize);
    let mut value = if exponent >= 0 {
        BigRational::from_integer(digits * scale)
    } else {
        BigRational::new(digits, scale)
    };
    if negative {
        value = -value;
    }
    Some(value)
}

/// A stake field, read from the number's TEXT: going through
/// `serde_json::Value` would round it to an f64.
fn json_rational(raw: &serde_json::value::RawValue, what: &str) -> Result<BigRational, String> {
    let text = raw.get().trim();
    if !text.starts_with(|c: char| c == '-' || c.is_ascii_digit()) {
        return Err(format!("{what}: expected a number"));
    }
    parse_decimal_rational(text).ok_or_else(|| format!("{what}: not a usable number: {text}"))
}

/// Parse a ledger relay of a snapshot (ON `RelayAccessPoint.hs` L208-225):
/// with a `port` an IP literal is an address and anything else a domain made
/// fully qualified; without a usable `port` the address is an SRV domain.
fn json_relay(v: &serde_json::Value, what: &str) -> Result<RelayAccessPoint, String> {
    let obj = v
        .as_object()
        .ok_or_else(|| format!("{what}: expected an object"))?;
    let address = obj
        .get("address")
        .and_then(|a| a.as_str())
        .ok_or_else(|| format!("{what}: missing \"address\""))?;
    let fully_qualified = |d: &str| {
        if d.ends_with('.') {
            d.to_string()
        } else {
            format!("{d}.")
        }
    };
    // `o .: "port"` as an `Int`; any failure makes the relay an SRV domain.
    let port = obj.get("port").and_then(|p| match p {
        serde_json::Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64)),
        _ => None,
    });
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
    type RawObject = std::collections::HashMap<String, Box<serde_json::value::RawValue>>;
    let top: RawObject = serde_json::from_str(text)
        .map_err(|e| format!("LedgerPeerSnapshot: expected an object: {e}"))?;
    let value = |key: &str| -> Option<serde_json::Value> {
        top.get(key)
            .and_then(|r| serde_json::from_str(r.get()).ok())
    };
    let obj: serde_json::Map<String, serde_json::Value> =
        ["NodeToClientVersion", "Point", "NetworkMagic"]
            .into_iter()
            .filter_map(|k| value(k).map(|v| (k.to_string(), v)))
            .collect();
    let version = obj
        .get("NodeToClientVersion")
        .and_then(|n| n.as_i64())
        .ok_or("LedgerPeerSnapshot: missing \"NodeToClientVersion\"")?;
    if version != 23 {
        return Err(format!(
            "Network.LedgerPeers.Type: parseJSON: failed to parse unsupported version {version}"
        ));
    }
    let point = match obj.get("Point") {
        Some(serde_json::Value::String(s)) if s == "origin" => SnapshotPoint::Genesis,
        Some(serde_json::Value::Object(p)) => {
            let slot = p
                .get("blockPointSlot")
                .and_then(|s| s.as_u64())
                .ok_or("Point: missing \"blockPointSlot\"")?;
            let hash = p
                .get("blockPointHash")
                .and_then(|h| h.as_str())
                .ok_or("Point: missing \"blockPointHash\"")?;
            let hash = hex::decode(hash).map_err(|e| format!("Point: blockPointHash: {e}"))?;
            SnapshotPoint::Block { slot, hash }
        }
        _ => return Err("LedgerPeerSnapshot: missing or invalid \"Point\"".into()),
    };
    let network_magic = obj
        .get("NetworkMagic")
        .and_then(|m| m.as_u64())
        .and_then(|m| u32::try_from(m).ok())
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
        let relays: Vec<serde_json::Value> = p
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

/// The big-ledger-peer map: accumulated stake -> relays. Built like
/// `Map.fromAscList` (a later entry with an equal key wins).
pub type BigPeerMap = BTreeMap<BigRational, Vec<RelayAccessPoint>>;

/// The two maps `ledgerPeersThread` keeps, reduced to what big-ledger-peer
/// requests read: whether the all-ledger-peers map is empty (`pickPeers`
/// returns nothing when it is) and the big-ledger-peer map.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceMaps {
    /// Whether the all-ledger-peers map has an entry.
    pub all_peers_nonempty: bool,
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
                        all_peers_nonempty: !snapshot.pools.is_empty(),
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
                all_peers_nonempty: !pools.is_empty(),
                big: big_map(accumulate_big_ledger_stake(&pools)),
                cached_slot: None,
            },
            Source::Ledger,
        );
    }
    (SourceMaps::default(), Source::None)
}

/// `pickPeers` for big ledger peers (ON `LedgerPeers.hs` L169-193): `n` draws
/// WITH replacement, each `x = r / maxBound @Word64 * 0.9` for a uniform
/// `r`, the pool at `Map.lookupGE x`, then one of its relays uniformly. No
/// picks when the all-ledger-peers map is empty.
pub fn pick_big_ledger_peers(
    rng: &mut impl RngCore,
    maps: &SourceMaps,
    n: usize,
) -> Vec<RelayAccessPoint> {
    if !maps.all_peers_nonempty {
        return Vec::new();
    }
    let quota = big_ledger_peer_quota();
    let max = BigInt::from(u64::MAX);
    let mut picked = Vec::with_capacity(n);
    for _ in 0..n {
        let r: u64 = rng.next_u64();
        let x = BigRational::new(BigInt::from(r), max.clone()) * &quota;
        if let Some((_, relays)) = maps.big.range(x..).next() {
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
}

impl Default for DnsLimits {
    fn default() -> Self {
        Self {
            max_concurrency: 8,
            query_timeout: Duration::from_secs(3),
            max_srv_records: 4096,
        }
    }
}

/// `srvRecordLookupWithTTL`'s choice of target (ON `DNSActions.hs`
/// L416-488): drop root (`.`) targets, keep only the lowest priority, and
/// draw one record by weight: `pick = randomR (0, sum)`, then the first
/// record whose running weight sum is `>= pick`.
fn choose_srv_target(rng: &mut impl RngCore, mut records: Vec<SrvRecord>) -> Option<SrvRecord> {
    records.retain(|r| !(r.target.is_empty() || r.target == "."));
    let top = records.iter().map(|r| r.priority).min()?;
    let group: Vec<SrvRecord> = records.into_iter().filter(|r| r.priority == top).collect();
    if group.len() == 1 {
        return group.into_iter().next();
    }
    let mut cdf: BTreeMap<u64, usize> = BTreeMap::new();
    let mut upper: u64 = 0;
    for (i, r) in group.iter().enumerate() {
        upper += u64::from(r.weight);
        cdf.entry(upper).or_insert(i);
    }
    let pick = rng.random_range(0..=upper);
    let (_, &i) = cdf.range(pick..).next()?;
    group.into_iter().nth(i)
}

async fn timed<T>(limit: Duration, fut: impl std::future::Future<Output = T>) -> Option<T> {
    tokio::time::timeout(limit, fut).await.ok()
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
        RelayAccessPoint::Domain { name, port } => {
            timed(limits.query_timeout, resolver.a_aaaa_lookup(name))
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|ip| SocketAddr::new(ip, *port))
                .collect()
        }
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
            timed(limits.query_timeout, resolver.a_aaaa_lookup(&target.target))
                .await
                .unwrap_or_default()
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

/// `ledgerPeersThread`'s state and its handling of one big-ledger-peer
/// request (ON `LedgerPeers.hs` L225-357).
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

    /// The source the current maps came from.
    pub fn source(&self) -> Source {
        self.last_source
    }

    /// The current maps.
    pub fn maps(&self) -> &SourceMaps {
        &self.maps
    }

    fn life_time(&self) -> Duration {
        if !self.maps.all_peers_nonempty && self.use_ledger_peers.is_enabled() {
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

    /// Answer a request for `n` big ledger peers: `None` when both maps are
    /// empty (the governor then gets public roots instead), else the picked
    /// addresses, domains resolved and one address kept per domain, with the
    /// TTL of [`LEDGER_PEERS_TTL`].
    pub async fn request(
        &mut self,
        now: Instant,
        n: usize,
        ledger: &dyn ImmutableLedger,
    ) -> Option<(BTreeSet<SocketAddr>, Duration)> {
        self.refresh(now, ledger);
        self.answer(n).await
    }

    /// The answer from the current maps (call [`Self::refresh`] first). The
    /// split lets a caller hold its ledger lock only for the refresh, not
    /// across DNS.
    pub async fn answer(&mut self, n: usize) -> Option<(BTreeSet<SocketAddr>, Duration)> {
        if !self.maps.all_peers_nonempty && self.maps.big.is_empty() {
            return None;
        }
        let picked = pick_big_ledger_peers(&mut self.rng, &self.maps, n);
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
