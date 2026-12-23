//! The process's limit on open files against what the configuration can need.
//!
//! A connection a remote party opens costs the node file descriptors, and with
//! none left the node can no longer read its own files. The configured limits
//! bound the number of connections; this makes sure at startup that the process
//! may have that many files open, or lowers the limit on inbound connections.
//!
//! cardano-node never looks at its limit on open files. When an accept fails for
//! want of a descriptor, its server ends and the process with it
//! (ouroboros-network 2.1.1.0 `Ouroboros/Network/Server.hs` L225-231).

use crate::config::{AcceptedConnectionsLimit, DiffusionMode, NodeConfig};
use crate::topology::Topology;
use std::fmt;
use tracing::{info, warn};

/// The files an ImmutableDB lookup has open at a time: the chunk or an index
/// file, and the ring with io_uring.
const PER_LOOKUP: u64 = if cfg!(feature = "io-uring") { 2 } else { 1 };

/// A socket, and a lookup each for a ChainSync and a BlockFetch request. The
/// remote side can ask for blocks on a connection dugite opened as well.
const PER_N2N_CONNECTION: u64 = 1 + 2 * PER_LOOKUP;

/// The accept limit holds for the connections that are established, and once more
/// for those still in their handshake, which have a socket and no lookup.
const PER_INBOUND_CONNECTION: u64 = PER_N2N_CONNECTION + 1;

/// Connections past their handshake that no limit above counts: up to 32 that
/// wait to be registered, and 32 whose version query was answered.
const HANDED_OVER: u64 = 64;

/// The accept limit is never lowered below this. A node that accepts nobody cannot
/// be reached by its own block producer or relays, and at 5 connections from one
/// address, 16 is more than three hosts can take up. If there is no room even for
/// these, their 64 descriptors come out of [`OTHER`], which is estimated with more
/// than that to spare.
const MIN_ACCEPT_LIMIT: u32 = 16;

/// A socket, and a lookup for LocalChainSync.
const PER_N2C_CONNECTION: u64 = 1 + PER_LOOKUP;

/// A socket, and a lookup for a request for blocks. One connection can have several
/// requests, but all together do no more lookups at a time than there are worker
/// threads, for a lookup does not yield.
const PER_GRPC_CONNECTION: u64 = 1 + PER_LOOKUP;

/// For the LSM UTxO store. Today it opens a run's file for each read and needs
/// only a few. This anticipates the change that keeps the files open: then it can
/// have about (2 + live read views) x 40 + 8, and as nothing takes a read view, 84
/// to 88 at its peak. That is a model with a margin, not a hard bound. Raise this
/// when something takes one. A flush or compaction that gets no descriptor panics.
const UTXO_STORE: u64 = 128;

/// For all else that does not grow with the number of connections: the standard
/// streams, the runtime, the listeners, the VolatileDB's log, lock files and
/// directories, the files a flush to the ImmutableDB or a ledger snapshot reads
/// and writes, name lookups, connections being opened or closed, and what a
/// `/metrics` response opens: files in `/proc` on Linux; on macOS the pipes to `ps`
/// (twice) and `sysctl`, one after the other, for as many responses at a time as
/// there are worker threads. An estimate, chosen above what these add up to.
const OTHER: u64 = 128;

/// The most file descriptors the configured limits let the node need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Need {
    inbound: u64,
    outbound: u64,
    n2c: u64,
    metrics: u64,
    grpc: u64,
}

impl Need {
    pub(crate) fn of(config: &NodeConfig, topology: &Topology, metrics: bool, grpc: u32) -> Self {
        let inbound = match config.diffusion_mode {
            DiffusionMode::InitiatorAndResponder => {
                let limit = config.accepted_connections_limit.unwrap_or_default();
                u64::from(limit.hard_limit)
            }
            DiffusionMode::InitiatorOnly => 0,
        };
        // Which targets are in force depends on the sync state. The local roots
        // are kept connected even if they are more than the target.
        let local_roots: usize = topology
            .local_roots
            .iter()
            .map(|group| usize::from(group.effective_warm_valency()))
            .sum();
        let peers = config
            .target_number_of_established_peers
            .max(config.sync_target_number_of_established_peers)
            .max(local_roots);
        let big_ledger_peers = config
            .target_number_of_established_big_ledger_peers
            .max(config.sync_target_number_of_established_big_ledger_peers);
        let outbound = (peers as u64).saturating_add(big_ledger_peers as u64);
        let metrics = if metrics {
            crate::metrics::MAX_CONNECTIONS as u64
        } else {
            0
        };
        Self {
            inbound: inbound.saturating_mul(PER_INBOUND_CONNECTION),
            outbound: outbound.saturating_mul(PER_N2N_CONNECTION),
            n2c: (config.max_n2c_connections.max(1) as u64).saturating_mul(PER_N2C_CONNECTION),
            metrics,
            grpc: u64::from(grpc).saturating_mul(PER_GRPC_CONNECTION),
        }
    }

    /// All but the inbound connections.
    fn rest(&self) -> u64 {
        [
            self.outbound,
            self.n2c,
            self.metrics,
            self.grpc,
            HANDED_OVER,
            UTXO_STORE,
            OTHER,
        ]
        .iter()
        .fold(0, |sum: u64, n| sum.saturating_add(*n))
    }

    fn total(&self) -> u64 {
        self.rest().saturating_add(self.inbound)
    }

    /// The accept limit that leaves all else its share of `files`: `configured`,
    /// or less, with the soft limit in proportion.
    fn accept_limit(
        &self,
        configured: AcceptedConnectionsLimit,
        files: u64,
    ) -> AcceptedConnectionsLimit {
        if self.inbound == 0 {
            return configured;
        }
        let room = files.saturating_sub(self.rest()) / PER_INBOUND_CONNECTION;
        let hard = room
            .max(u64::from(MIN_ACCEPT_LIMIT))
            .min(u64::from(configured.hard_limit));
        let soft = u64::from(configured.soft_limit) * hard / u64::from(configured.hard_limit);
        AcceptedConnectionsLimit {
            // Neither is more than the configured one.
            hard_limit: hard as u32,
            soft_limit: soft as u32,
            delay: configured.delay,
        }
    }
}

impl fmt::Display for Need {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} inbound, {} outbound, {} local clients, {} metrics, {} gRPC, \
             {UTXO_STORE} UTxO store, {} other",
            self.inbound,
            self.outbound,
            self.n2c,
            self.metrics,
            self.grpc,
            HANDED_OVER + OTHER
        )
    }
}

/// The soft limit before and after [`raise`], and the hard limit.
#[derive(Debug, PartialEq, Eq)]
struct Limit {
    before: u64,
    now: u64,
    hard: u64,
}

fn limit() -> std::io::Result<libc::rlimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit(2) fills the struct it is given.
    match unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } {
        0 => Ok(limit),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// The most files the system lets a process open, whatever its limit says. macOS
/// accepts any limit up to `RLIM_INFINITY`, reports it back, and stops at this.
#[cfg(target_os = "macos")]
fn system_limit() -> u64 {
    let mut value: libc::c_int = 0;
    let mut size = std::mem::size_of_val(&value);
    // SAFETY: sysctlbyname(3) reads the name, a C string, and writes at most
    // `size` bytes to `value`.
    let result = unsafe {
        libc::sysctlbyname(
            c"kern.maxfilesperproc".as_ptr(),
            std::ptr::from_mut(&mut value).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    match u64::try_from(value) {
        Ok(value) if result == 0 && value > 0 => value,
        _ => u64::MAX,
    }
}

/// Linux lets no process set a limit above its own (`fs.nr_open`).
#[cfg(not(target_os = "macos"))]
fn system_limit() -> u64 {
    u64::MAX
}

/// Raise the soft limit to the hard limit if it is lower than `need`. A limit
/// that is high enough is left alone, and so is one the system refuses to raise.
/// Neither counts for more than [`system_limit`].
fn raise(need: u64) -> std::io::Result<Limit> {
    let set = limit()?;
    let most = system_limit();
    let (before, hard) = (set.rlim_cur.min(most), set.rlim_max.min(most));
    if before < need.min(hard) {
        let raised = libc::rlimit {
            rlim_cur: hard,
            rlim_max: set.rlim_max,
        };
        // SAFETY: setrlimit(2) reads the struct it is given. If it fails, the limit
        // read below is the old one.
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) };
    }
    Ok(Limit {
        before,
        now: limit()?.rlim_cur.min(most),
        hard,
    })
}

/// Raise the limit if the configuration can need more. If that is not enough,
/// lower the accept limit in `config` and warn. The node starts in any case. `grpc`
/// is the limit on gRPC connections, 0 without the server.
pub(crate) fn check(config: &mut NodeConfig, topology: &Topology, metrics: bool, grpc: u32) {
    let need = Need::of(config, topology, metrics, grpc);
    let total = need.total();
    let limit = match raise(total) {
        Ok(limit) => limit,
        Err(e) => {
            return warn!(
                needed = total,
                "Cannot read the limit on open files, which the configured connection limits \
                 can need ({need}): {e}"
            )
        }
    };
    if limit.now >= total {
        if limit.now == limit.before {
            info!(limit = limit.now, needed = total, "Open files");
        } else {
            info!(
                before = limit.before,
                now = limit.now,
                needed = total,
                "Raised the limit on open files: the configured connection limits can need \
                 more than it was ({need})"
            );
        }
        return;
    }
    let configured = config.accepted_connections_limit.unwrap_or_default();
    let effective = need.accept_limit(configured, limit.now);
    if effective.hard_limit < configured.hard_limit {
        config.accepted_connections_limit = Some(effective);
        warn!(
            limit = limit.now,
            hard_limit = limit.hard,
            needed = total,
            accept_limit = effective.hard_limit,
            accept_limit_configured = configured.hard_limit,
            accept_soft_limit = effective.soft_limit,
            accept_soft_limit_configured = configured.soft_limit,
            "The limit on open files is lower than what the configured connection limits can \
             need ({need}). The node accepts fewer inbound connections than configured, so that \
             it can still read its own files. For the configured number, raise the hard limit \
             on open files to at least {total} (`LimitNOFILE=` in a systemd unit, `ulimit -Hn` \
             in a shell)"
        );
    } else {
        warn!(
            limit = limit.now,
            hard_limit = limit.hard,
            needed = total,
            "The limit on open files is lower than what the configured connection limits can \
             need ({need}). Without a free file descriptor the node cannot read its own files. \
             Raise the hard limit on open files to at least {total} (`LimitNOFILE=` in a \
             systemd unit, `ulimit -Hn` in a shell) or lower the peer targets, \
             `MaxN2cConnections` or `Rpc.MaxConnections`"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::child_test;

    fn config(json: &str) -> NodeConfig {
        serde_json::from_str(json).unwrap()
    }

    /// The smallest topology that loads: both root lists are required.
    const NO_PEERS: &str = r#"{"localRoots": [], "publicRoots": []}"#;

    fn topology(json: &str) -> Topology {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn the_need_follows_the_configured_limits() {
        let lookups = 2 * PER_LOOKUP;
        let none = topology(NO_PEERS);
        let default = Need::of(&config("{}"), &none, true, 0);
        let expected = Need {
            inbound: 512 * (2 + lookups),
            // 30 established peers and 40 big ledger peers while syncing.
            outbound: 70 * (1 + lookups),
            n2c: 16 * (1 + PER_LOOKUP),
            metrics: 16,
            grpc: 0,
        };
        assert_eq!(default, expected);
        if PER_LOOKUP == 1 {
            assert_eq!(default.total(), 2048 + 210 + 32 + 16 + 64 + 128 + 128);
        }

        let set = config(
            r#"{"AcceptedConnectionsLimit": {"hardLimit": 100},
                "TargetNumberOfEstablishedPeers": 50,
                "SyncTargetNumberOfEstablishedPeers": 60,
                "TargetNumberOfEstablishedBigLedgerPeers": 45,
                "MaxN2cConnections": 3}"#,
        );
        let need = Need::of(&set, &none, false, 0);
        assert_eq!(need.inbound, 100 * (2 + lookups));
        assert_eq!(need.outbound, (60 + 45) * (1 + lookups));
        assert_eq!(need.n2c, 3 * (1 + PER_LOOKUP));
        assert_eq!(need.metrics, 0);
        let grpc = Need::of(&set, &none, false, 64);
        assert_eq!(grpc.total(), need.total() + 64 * (1 + PER_LOOKUP));

        // More local roots than the target for established peers.
        let roots = topology(
            r#"{"localRoots": [
                {"accessPoints": [], "advertise": false, "hotValency": 1, "warmValency": 90},
                {"accessPoints": [], "advertise": false, "hotValency": 9}],
                "publicRoots": []}"#,
        );
        let need = Need::of(&set, &roots, false, 0);
        assert_eq!(need.outbound, (100 + 45) * (1 + lookups));

        let outbound_only = config(r#"{"DiffusionMode": "InitiatorOnly"}"#);
        assert_eq!(Need::of(&outbound_only, &none, true, 0).inbound, 0);

        let huge = config(r#"{"MaxN2cConnections": 18446744073709551615}"#);
        assert_eq!(Need::of(&huge, &none, true, 0).total(), u64::MAX);
    }

    fn limits(limit: AcceptedConnectionsLimit) -> (u32, u32, f64) {
        (limit.hard_limit, limit.soft_limit, limit.delay)
    }

    /// Every other use keeps its share: of the files left over, each inbound
    /// connection gets what it can need.
    #[test]
    fn the_accept_limit_leaves_the_rest_its_share() {
        let configured = AcceptedConnectionsLimit {
            hard_limit: 400,
            soft_limit: 100,
            delay: 2.5,
        };
        let per_connection = 2 + 2 * PER_LOOKUP;
        let need = Need {
            inbound: 400 * per_connection,
            outbound: 1000,
            n2c: 200,
            metrics: 30,
            grpc: 40,
        };
        let rest = 1000 + 200 + 30 + 40 + 64 + 128 + 128;
        assert_eq!(need.total(), rest + 400 * per_connection);
        let at = |files| limits(need.accept_limit(configured, files));

        assert_eq!(at(u64::MAX), (400, 100, 2.5));
        assert_eq!(at(need.total()), (400, 100, 2.5));
        assert_eq!(at(need.total() - 1), (399, 99, 2.5));
        assert_eq!(at(rest + 200 * per_connection), (200, 50, 2.5));
        assert_eq!(at(rest + 17 * per_connection), (17, 4, 2.5));
        // The floor.
        assert_eq!(at(rest + 16 * per_connection), (16, 4, 2.5));
        assert_eq!(at(rest + 15 * per_connection), (16, 4, 2.5));
        assert_eq!(at(0), (16, 4, 2.5));

        // A configured limit below the floor is not raised to it.
        let few = AcceptedConnectionsLimit {
            hard_limit: 3,
            ..configured
        };
        assert_eq!(limits(need.accept_limit(few, 0)), (3, 100, 2.5));
        // Nothing to lower without inbound connections.
        let none = Need { inbound: 0, ..need };
        assert_eq!(limits(none.accept_limit(configured, 0)), (400, 100, 2.5));
    }

    /// `check` with the given hard limit, in a process of its own: the accept
    /// limit the node goes on with.
    fn checked_in_a_child(test: &str, hard: libc::rlim_t, expected: Option<(u32, u32, f64)>) {
        if child_test::child_dir().is_none() {
            let dir = tempfile::tempdir().unwrap();
            let name = format!("fd_limit::tests::{test}");
            return child_test::finish(child_test::start(&name, dir.path()));
        }
        child_test::set_limit(200, hard);
        let mut config = config("{}");
        check(&mut config, &topology(NO_PEERS), true, 0);
        assert_eq!(child_test::limit(), (hard, hard));
        assert_eq!(config.accepted_connections_limit.map(limits), expected);
    }

    #[test]
    fn a_hard_limit_of_1024_lowers_the_accept_limit() {
        // Of 1024 files 578 are for the rest, or 734 with a second file per lookup.
        let expected = if PER_LOOKUP == 1 {
            (111, 83, 5.0)
        } else {
            (48, 36, 5.0)
        };
        checked_in_a_child(
            "a_hard_limit_of_1024_lowers_the_accept_limit",
            1024,
            Some(expected),
        );
    }

    #[test]
    fn a_hard_limit_of_256_lowers_the_accept_limit_to_the_floor() {
        checked_in_a_child(
            "a_hard_limit_of_256_lowers_the_accept_limit_to_the_floor",
            256,
            Some((16, 12, 5.0)),
        );
    }

    #[test]
    fn a_high_hard_limit_changes_no_accept_limit() {
        checked_in_a_child("a_high_hard_limit_changes_no_accept_limit", 5000, None);
    }

    /// With the soft limit of a macOS shell, a configuration gets all it can need:
    /// a socket for every connection, and a file to read. Its need is below 1024,
    /// a common hard limit.
    #[test]
    fn a_low_soft_limit_is_raised_to_the_hard_limit() {
        if child_test::child_dir().is_none() {
            let dir = tempfile::tempdir().unwrap();
            return child_test::finish(child_test::start(
                "fd_limit::tests::a_low_soft_limit_is_raised_to_the_hard_limit",
                dir.path(),
            ));
        }
        let few = r#"{"AcceptedConnectionsLimit": {"hardLimit": 40}}"#;
        let need = Need::of(&config(few), &topology(NO_PEERS), true, 0);
        let hard = child_test::limit().1;
        assert!(
            hard > need.total(),
            "this test needs a hard limit on open files above {}, it is {hard}",
            need.total()
        );
        child_test::set_limit(256, hard);
        let open = |count: u64| -> std::io::Result<Vec<std::fs::File>> {
            (0..count)
                .map(|_| std::fs::File::open("/dev/null"))
                .collect()
        };
        assert!(open(need.total() - OTHER).is_err());
        check(&mut config(few), &topology(NO_PEERS), true, 0);
        let held = open(need.total() - OTHER).expect("a descriptor for each");
        assert!(std::fs::File::open("/dev/null").is_ok());
        drop(held);
        // What it reports is what the system will grant, also without a hard limit.
        assert_eq!(raise(u64::MAX).unwrap().now, hard.min(system_limit()));
        child_test::set_limit(hard, hard);
        assert_eq!(raise(1).unwrap().now, hard.min(system_limit()));

        // From here on with a hard limit, which cannot be raised again.
        child_test::set_limit(100, 250);
        let limit = |before, now| Limit {
            before,
            now,
            hard: 250,
        };
        // Enough: left alone.
        assert_eq!(raise(100).unwrap(), limit(100, 100));
        assert_eq!(raise(101).unwrap(), limit(100, 250));
        assert_eq!(child_test::limit(), (250, 250));
        // Never lowered, and not enough: as far as it goes.
        assert_eq!(raise(150).unwrap(), limit(250, 250));
        assert_eq!(raise(1000).unwrap(), limit(250, 250));
    }
}
