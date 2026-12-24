//! Only bootstrap peers and trustable local roots, while the chain is too old.
//!
//! cardano-diffusion 1.4.1.0 `Cardano/Network/PeerSelection/Governor/Monitor.hs`
//! (cardano-node 11.2.4), in Praos mode with `bootstrapPeers` in the topology:
//!
//! - `monitorLedgerStateJudgement`: when the ledger becomes too old, every target is 0
//!   and the local roots are forgotten, so that every connection of ours is given up.
//!   When it is young enough again, the bootstrap peers that are not established are
//!   forgotten, and the others are peers like any other.
//! - `waitForSystemToQuiesce`: once nothing but bootstrap peers is established and no
//!   promotion is in progress the state is clean, and the node connects again, to
//!   bootstrap peers and trustable local roots only. If that takes 15 minutes the node
//!   ends itself (`BootstrapPeersCriticalTimeoutError`).
//! - `monitorBootstrapPeersFlag`: other `bootstrapPeers` after a SIGHUP start this over.
//!
//! A node that starts has nothing to give up: its state is clean at once.
//!
//! What we give up is our half of a connection. A peer that follows us keeps its own.
//!
//! Four differences. With all targets at 0 cardano-node gives up connections to bootstrap
//! peers as well, though the clean state does not need that; we keep them. Other known peers
//! that are not trusted stay known, where cardano-node waits until they are forgotten: we can
//! only be clean earlier for it, and none is dialled or activated. And a connected bootstrap
//! peer that a SIGHUP takes out of the topology is one no longer at once, where cardano-node
//! gets rid of it by way of the targets ([`NodePeerManager::retain_bootstrap_peers`]).
//! Last, cardano-node waits for a peer's hot protocols to stop before it closes. ChainSync
//! stops only with the peer's next header, so the wait lasts until then and at most 300 s
//! (`deactivateTimeout`); with no new block it runs to that limit. A connection that the
//! peer does not use we close at once. Our close is a clean one, and the peer is not dialled
//! again for the 60 s time wait; cardano-node skips that wait, and dials at once, if it
//! stopped the connection at its limit.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use dugite_network::peer::governor::Governor;
use tokio::sync::RwLock;
use tracing::{error, info};

use super::connection_lifecycle::LifecycleError;
use super::networking::{requires_bootstrap_peers, NodePeerManager};
use super::topology_roots::TopologyRoots;
use super::Node;
use crate::gsm::GenesisSyncState;

/// `governor_BOOTSTRAP_PEERS_TIMEOUT`.
pub(crate) const CLEAN_STATE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// The most time that one step counts for. The steps are made by the run loop, which also
/// ends the connections; time in which it was held up by other work is no time in which
/// they failed to end. cardano-node's governor has a thread of its own.
const LONGEST_STEP: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Phase {
    /// Every peer is allowed.
    #[default]
    NotRequired,
    /// Our connections are being given up, and none is made.
    GivingUp { waited: Duration, last: Instant },
    /// `hasOnlyBootstrapPeers`.
    Clean,
}

/// What a step has changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Change {
    None,
    /// Only bootstrap peers and trustable local roots from now on. `clean`: there was
    /// nothing to give up.
    Required {
        clean: bool,
    },
    /// Everything has been given up.
    Clean,
    /// Every peer is allowed again.
    Lifted,
    /// Not everything has been given up within [`CLEAN_STATE_TIMEOUT`].
    TimedOut,
}

/// The state of the rule, see the module.
#[derive(Debug, Default)]
pub(crate) struct BootstrapPeersOnly {
    phase: Phase,
    /// [`NodePeerManager::bootstrap_peers_changes`] as last seen.
    changes: u64,
}

impl BootstrapPeersOnly {
    /// `required`: `requiresBootstrapPeers` now. `quiet`: nothing is left to give up.
    /// PreSyncing and Syncing are one to this rule.
    pub(crate) fn step(&mut self, required: bool, quiet: bool, now: Instant) -> Change {
        if !required {
            return match std::mem::take(&mut self.phase) {
                Phase::NotRequired => Change::None,
                _ => Change::Lifted,
            };
        }
        match &mut self.phase {
            Phase::Clean => Change::None,
            Phase::NotRequired => {
                self.phase = if quiet {
                    Phase::Clean
                } else {
                    Phase::GivingUp {
                        waited: Duration::ZERO,
                        last: now,
                    }
                };
                Change::Required { clean: quiet }
            }
            Phase::GivingUp { .. } if quiet => {
                self.phase = Phase::Clean;
                Change::Clean
            }
            Phase::GivingUp { waited, last } => {
                *waited += now.saturating_duration_since(*last).min(LONGEST_STEP);
                *last = now;
                if *waited >= CLEAN_STATE_TIMEOUT {
                    Change::TimedOut
                } else {
                    Change::None
                }
            }
        }
    }

    /// `monitorBootstrapPeersFlag`: the bootstrap peers in force are others now, and a node
    /// that still needs some starts over. Whether they are.
    pub(crate) fn follow_changes(&mut self, changes: u64) -> bool {
        let changed = self.changes != changes;
        if changed {
            self.changes = changes;
            self.phase = Phase::NotRequired;
        }
        changed
    }

    /// Whether only bootstrap peers and trustable local roots are allowed.
    pub(crate) fn required(&self) -> bool {
        self.phase != Phase::NotRequired
    }

    /// The peers that we may connect to and activate, or `None` for all of them.
    pub(crate) fn allowed(&self, pm: &NodePeerManager) -> Option<HashSet<SocketAddr>> {
        match self.phase {
            Phase::NotRequired => None,
            Phase::GivingUp { .. } => Some(HashSet::new()),
            Phase::Clean => Some(pm.trusted_peer_addrs()),
        }
    }

    /// The peers whose connections are ours to give up. A trustable local root is one of
    /// them until the state is clean, a bootstrap peer never is.
    pub(crate) fn given_up(&self, pm: &NodePeerManager) -> HashSet<SocketAddr> {
        match self.phase {
            Phase::NotRequired => HashSet::new(),
            Phase::GivingUp { .. } => pm.established_but_bootstrap_peers(),
            Phase::Clean => pm.untrusted_established_outbound().into_iter().collect(),
        }
    }
}

impl Node {
    /// `requiresBootstrapPeers` in `state`. In Genesis mode the topology has none.
    pub(crate) fn bootstrap_peers_required(&self, state: GenesisSyncState) -> bool {
        requires_bootstrap_peers(self.topology.use_bootstrap_peers(), state.ledger_too_old())
    }

    /// One step of the rule: at the start, when the GSM's state changes and at each tick
    /// of the governor, before it decides. `in_flight`: the connects in progress.
    pub(crate) async fn follow_bootstrap_peers_rule(
        &mut self,
        rule: &mut BootstrapPeersOnly,
        state: GenesisSyncState,
        peer_manager: &RwLock<NodePeerManager>,
        roots: &TopologyRoots,
        governor: &mut Governor,
        in_flight: &HashSet<SocketAddr>,
    ) {
        if rule.follow_changes(peer_manager.read().await.bootstrap_peers_changes()) {
            self.topology.bootstrap_peers = roots.topology().bootstrap_peers;
        }
        let required = self.bootstrap_peers_required(state);
        let changed = peer_manager
            .write()
            .await
            .use_bootstrap_peers(required, in_flight);
        if changed {
            // They are peers again, or one that is forgotten is a root of another kind too.
            roots.publish(peer_manager).await;
        }

        let mut pm = peer_manager.write().await;
        let quiet = in_flight.is_empty() && pm.established_but_bootstrap_peers().is_empty();
        let change = rule.step(required, quiet, Instant::now());
        let allowed = rule.allowed(&pm);
        // Both layers: the governor chooses among the allowed ones, and the lifecycle
        // refuses the others whoever asks.
        if let Some(ref lc) = self.connection_lifecycle {
            lc.store_sync_trusted_clamp(allowed.clone());
        }
        pm.set_sync_trusted_clamp_active(allowed.is_some());
        governor.set_sync_trusted_restriction(allowed);

        match change {
            Change::None => {}
            Change::Required { clean } => {
                pm.ask_for_public_roots_now();
                let give_up = rule.given_up(&pm);
                info!(
                    %state,
                    clean,
                    connections = give_up.len(),
                    "The chain is too old: only bootstrap peers and trustable local roots are \
                     used. Other connections are given up first"
                );
                self.give_up_connections(give_up, &mut pm).await;
            }
            Change::Clean => {
                info!("All connections given up: connecting to bootstrap peers and trustable local roots");
            }
            Change::Lifted => {
                pm.ask_for_public_roots_now();
                info!("The chain is recent, or bootstrap peers are off: all peers are used again");
            }
            Change::TimedOut => self.halt_for_connections_that_stay(&rule.given_up(&pm), in_flight),
        }
    }

    /// Give up our half of each connection now. Hot protocols need a while to stop; the
    /// governor asks again at every tick.
    async fn give_up_connections(&mut self, peers: HashSet<SocketAddr>, pm: &mut NodePeerManager) {
        if peers.is_empty() {
            return;
        }
        if let Some(ref mut lifecycle) = self.connection_lifecycle {
            for addr in peers {
                // Gone already for the lifecycle, but not for the peer manager.
                if let Err(LifecycleError::NotConnected(_)) =
                    lifecycle.release_outbound(addr, pm).await
                {
                    pm.peer_disconnected(&addr);
                }
            }
        }
        self.update_peer_metrics(pm);
    }

    /// cardano-node's `BootstrapPeersCriticalTimeoutError`.
    fn halt_for_connections_that_stay(
        &self,
        established: &HashSet<SocketAddr>,
        in_flight: &HashSet<SocketAddr>,
    ) {
        let remedy = "Restart the node: it then starts with its bootstrap peers and trustable \
                      local roots only, and has nothing to give up. If this comes back, check \
                      the network and the name servers, and report this message.";
        let reason = format!(
            "the chain is too old, so the node may use bootstrap peers and trustable local \
             roots only, but its other connections did not end within {} minutes \
             ({} established, {} being made)",
            CLEAN_STATE_TIMEOUT.as_secs() / 60,
            established.len(),
            in_flight.len(),
        );
        if super::halt_node(&self.ledger_halt, format!("{reason}. {remedy}")) {
            error!(
                sample = ?established.iter().chain(in_flight).take(5).collect::<Vec<_>>(),
                "PEER HALT: {reason}. Shutting down. {remedy}"
            );
        }
    }
}
