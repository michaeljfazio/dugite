//! The node's long-running tasks: the end of one ends the node.
//!
//! A panic ends only the task it happens in, and nobody waits for these tasks,
//! so without this the node would run on without one of them: with no block
//! runner, for one, it never follows the chain again. cardano-node links such
//! threads to the thread that started them (`forkLinkedThread`, for the block
//! runner in ouroboros-consensus `ChainDB/Impl/Background.hs`), so an exception
//! in one of them ends the node.
//!
//! A task of one connection is not started here: its panic ends the connection.
//! Nor is the UTxO RPC server ([`run_rpc_part`]).

use std::any::Any;
use std::future::Future;
use std::panic::AssertUnwindSafe;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use futures::FutureExt;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{error, warn};

use super::halt_node;
use crate::metrics::NodeMetrics;

/// Starts tasks whose end halts the node.
#[derive(Clone)]
pub(crate) struct LinkedTasks {
    halt: watch::Sender<Option<String>>,
    /// The names of all that were started.
    #[cfg(test)]
    pub(crate) started: Arc<std::sync::Mutex<std::collections::BTreeSet<&'static str>>>,
    /// The ledger-peers worker panics at its next request.
    #[cfg(test)]
    pub(crate) ledger_peers_panic: Arc<AtomicBool>,
}

impl LinkedTasks {
    /// `halt` is the node's one halt: the first cause to reach it is the one the
    /// node stops with.
    pub(crate) fn new(halt: watch::Sender<Option<String>>) -> Self {
        Self {
            halt,
            #[cfg(test)]
            started: Arc::default(),
            #[cfg(test)]
            ledger_peers_panic: Arc::default(),
        }
    }

    /// Start a task that runs until `shutdown` is set. The node halts when it
    /// panics, or ends before that.
    pub(crate) fn spawn(
        &self,
        name: &'static str,
        shutdown: &watch::Receiver<bool>,
        task: impl Future<Output = ()> + Send + 'static,
    ) -> JoinHandle<()> {
        tokio::spawn(self.clone().run(name, Some(shutdown.clone()), task))
    }

    /// Start a task that may end by itself. The node halts only when it panics.
    pub(crate) fn spawn_may_end(
        &self,
        name: &'static str,
        task: impl Future<Output = ()> + Send + 'static,
    ) -> JoinHandle<()> {
        tokio::spawn(self.clone().run(name, None, task))
    }

    async fn run(
        self,
        name: &'static str,
        shutdown: Option<watch::Receiver<bool>>,
        task: impl Future<Output = ()>,
    ) {
        #[cfg(test)]
        self.started.lock().unwrap().insert(name);
        let Some(reason) = unexpected_end(name, shutdown, task).await else {
            return;
        };
        if halt_node(&self.halt, reason.clone()) {
            error!("TASK HALT: {reason}. The node cannot run without it. Shutting down.");
        } else {
            warn!("{reason}. The node was already halted.");
        }
    }
}

/// Run a part of the UTxO RPC server. The node goes on without it, as
/// cardano-node does without its own: `Cardano/Node/Run.hs` (11.2.4) L495 starts
/// the server with `withAsync` and does not link it, and after a failure turns it
/// off (L812-817).
pub(crate) async fn run_rpc_part(
    name: &'static str,
    shutdown: watch::Receiver<bool>,
    metrics: Arc<NodeMetrics>,
    task: impl Future<Output = ()>,
) {
    if let Some(reason) = unexpected_end(name, Some(shutdown), task).await {
        metrics.inc_rpc_server_failed();
        error!("{reason}. The node goes on without it: UTxO RPC is back after a restart.");
    }
}

/// Run `task`. Returns what went wrong if it panicked, or ended before `shutdown`
/// was set. Without a `shutdown` it may end.
async fn unexpected_end(
    name: &'static str,
    shutdown: Option<watch::Receiver<bool>>,
    task: impl Future<Output = ()>,
) -> Option<String> {
    match AssertUnwindSafe(task).catch_unwind().await {
        Err(panic) => Some(format!(
            "the task '{name}' panicked: {}",
            message(panic.as_ref())
        )),
        // A sender that is gone means that the node itself is.
        Ok(()) if shutdown.is_none_or(|stop| *stop.borrow() || stop.has_changed().is_err()) => None,
        Ok(()) => Some(format!(
            "the task '{name}' ended while the node was running"
        )),
    }
}

fn message(panic: &(dyn Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message")
}

/// Wait for a task that was started elsewhere, and panic if it panicked.
pub(crate) async fn joined<T>(task: JoinHandle<T>) -> Option<T> {
    match task.await {
        Ok(output) => Some(output),
        Err(e) => {
            if let Ok(panic) = e.try_into_panic() {
                std::panic::resume_unwind(panic);
            }
            None
        }
    }
}

/// Makes a real task of a node panic.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct PanicForTest {
    /// The block runner, while it holds the ChainDB.
    pub(crate) block_runner: tokio::sync::Notify,
    /// The next connection that is accepted, of either kind.
    pub(crate) next_connection: AtomicBool,
    /// The task that waits for the UTxO RPC server.
    pub(crate) rpc_server: AtomicBool,
    /// The forger, while it checks a slot.
    pub(crate) forger: AtomicBool,
}

#[cfg(test)]
impl PanicForTest {
    pub(crate) fn in_rpc_server(&self) {
        if self.rpc_server.load(Ordering::SeqCst) {
            panic!("test: the UTxO RPC server");
        }
    }

    pub(crate) fn in_forger(&self) {
        if self.forger.load(Ordering::SeqCst) {
            panic!("test: the forger");
        }
    }

    pub(crate) fn in_connection(&self) {
        if self.next_connection.swap(false, Ordering::SeqCst) {
            panic!("test: a connection task");
        }
    }
}
