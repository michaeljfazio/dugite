//! SIGHUP before the node has finished starting.
//!
//! cardano-node 11.2.4 installs a first SIGHUP handler as soon as its
//! configuration is loaded and before consensus initialises, which can take
//! long (`Run.hs` L436-460): it rereads the topology, the peer snapshot and the
//! RPC configuration into the variables the diffusion will read, and traces
//! `BlockForgingUpdate NotEffective`, because block forging can only be
//! reconsidered once consensus has started. `installSigHUPHandler` (L603-642)
//! replaces it when the node kernel exists.
//!
//! [`StartupSighup`] is that first handler. `Node::run` takes the reloaded
//! topology from it just before it uses the topology, rereading the peer
//! snapshot then, and later the signal listener itself, so a SIGHUP is handled
//! at every moment in between. dugite also rereads the node configuration on a
//! SIGHUP, which waits until the node runs.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::topology::Topology;

/// What the signals during startup left for the node to use.
#[derive(Default)]
struct Reloaded {
    /// A SIGHUP arrived: the node configuration is reread once the node runs.
    signalled: bool,
    /// One arrived since the node last read the topology, by
    /// [`StartupSighup::load_topology`] or [`StartupSighup::take_reload`].
    fresh: bool,
    /// The last readable topology of those signals.
    topology: Option<Topology>,
}

/// What is left to do, once the node runs, for a SIGHUP during startup. Never
/// block forging, which is `NotEffective` for it.
#[derive(Debug)]
pub(crate) enum Held {
    /// The node configuration: the topology and the peer snapshot are in use.
    Config,
    /// Those too: the signal arrived after the node had taken them. With the
    /// topology it read, which is used as it is: the file may be half written
    /// by now. `None` if it could not be read, which leaves the one in force.
    All(Option<Topology>),
}

pub(crate) struct StartupSighup {
    stop: oneshot::Sender<()>,
    task: JoinHandle<Signal>,
    reloaded: Arc<Mutex<Reloaded>>,
}

impl StartupSighup {
    /// Listen for SIGHUP. From the return of this function on, one no longer
    /// ends the process.
    pub(crate) fn install(topology_path: PathBuf) -> std::io::Result<Self> {
        let mut hup = signal(SignalKind::hangup())?;
        let (stop, mut stopped) = oneshot::channel();
        let reloaded = Arc::new(Mutex::new(Reloaded::default()));
        let shared = reloaded.clone();
        // Not linked to the node: `finish` waits for it, and after a panic the
        // node listens for SIGHUP itself.
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    Some(()) = hup.recv() => {
                        info!(
                            path = %topology_path.display(),
                            "SIGHUP received during startup — reloading topology"
                        );
                        {
                            // Held while reading: see `load_topology`.
                            let mut reloaded = shared.lock().unwrap_or_else(|e| e.into_inner());
                            reloaded.signalled = true;
                            reloaded.fresh = true;
                            match Topology::load(&topology_path) {
                                Ok(topology) => reloaded.topology = Some(topology),
                                Err(e) => error!("Failed to reload topology: {e:#}"),
                            }
                        }
                        warn!(
                            "Block forging is not reconfigured: the node is still starting. \
                             A producer whose credential files were moved away STILL FORGES \
                             when startup ends. Send SIGHUP again once the node has started, \
                             or stop it"
                        );
                    }
                    _ = &mut stopped => return hup,
                }
            }
        });
        Ok(Self {
            stop,
            task,
            reloaded,
        })
    }

    /// Load the topology the node starts with, in place of what any earlier
    /// SIGHUP read. The lock makes a signal's own read either older than this
    /// one, and dropped, or newer, and kept.
    pub(crate) fn load_topology(&self, path: &Path) -> anyhow::Result<Topology> {
        let mut reloaded = self.reloaded.lock().unwrap_or_else(|e| e.into_inner());
        reloaded.fresh = false;
        reloaded.topology = None;
        Topology::load(path)
    }

    /// `Some` if a SIGHUP arrived since the node last read the topology, with
    /// the topology it read; `None` inside if that could not be read.
    pub(crate) fn take_reload(&self) -> Option<Option<Topology>> {
        let mut reloaded = self.reloaded.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut reloaded.fresh).then(|| reloaded.topology.take())
    }

    #[cfg(test)]
    pub(crate) fn signalled(&self) -> bool {
        self.reloaded.lock().unwrap().signalled
    }

    #[cfg(test)]
    pub(crate) fn has_topology(&self) -> bool {
        self.reloaded.lock().unwrap().topology.is_some()
    }

    /// Whether a topology that a signal read waits to be taken, for a test that
    /// has given the handler to the node.
    #[cfg(test)]
    pub(crate) fn topology_watch(&self) -> impl Fn() -> bool {
        let reloaded = self.reloaded.clone();
        move || reloaded.lock().unwrap().topology.is_some()
    }

    /// End startup handling: the listener, which has missed no signal, and what
    /// is left to do for those that arrived.
    pub(crate) async fn finish(self) -> Option<(Signal, Option<Held>)> {
        let _ = self.stop.send(());
        let hup = self.task.await.ok()?;
        let mut reloaded = self.reloaded.lock().unwrap_or_else(|e| e.into_inner());
        let held = match (reloaded.signalled, reloaded.fresh) {
            (_, true) => Some(Held::All(reloaded.topology.take())),
            (true, false) => Some(Held::Config),
            (false, false) => None,
        };
        Some((hup, held))
    }
}

/// Wait for the next SIGHUP to handle. The first is what startup left `held`;
/// `None` is a signal that has just arrived.
pub(crate) async fn next_sighup(hup: &mut Signal, held: &mut Option<Held>) -> Option<Held> {
    if held.is_some() {
        return held.take();
    }
    if hup.recv().await.is_none() {
        std::future::pending::<()>().await;
    }
    None
}
