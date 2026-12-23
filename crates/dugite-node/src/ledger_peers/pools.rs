//! The pools of `ledger_pools` and their relays.
//!
//! In a file of its own because the fuzz crate compiles it in, for the query encoder. It
//! may use nothing else of this crate.

use std::net::SocketAddr;

use num_rational::BigRational;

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

/// One pool of the ledger's pool distribution that has a usable relay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerPool {
    /// The pool's stake in the SET snapshot, in lovelace. Only ratios of
    /// these matter: the cutoff renormalises over the pools listed.
    pub stake: u64,
    /// The pool's relays, current registration first, then the future
    /// (re-)registration's, each mapped by `relay_access_point`. Never empty.
    pub relays: Vec<RelayAccessPoint>,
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
