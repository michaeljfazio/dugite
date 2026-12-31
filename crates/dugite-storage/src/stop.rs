//! Why the ChainDB is no longer written.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use dugite_primitives::leios::LeiosPoint;
use tokio::sync::watch;
use tracing::{error, warn};

use crate::immutable_db::{remove_clean_marker, StorageFailure, CLEAN_MARKER};
use crate::write_failure::WriteFailure;

/// The first thing that went wrong with the ChainDB. Neither of its databases is
/// written after it, and the node must stop.
///
/// cardano-node does the same (ouroboros-consensus 5.5.0.0): `modifyOpenState`
/// (`VolatileDB/Impl/State.hs`, `ImmutableDB/Impl/State.hs`) and `withOpenState`
/// close the database on an exception, and `Node/RethrowPolicy.hs` shuts the node
/// down: "If we have a storage layer failure, the node /must/ be restarted
/// (triggering recovery)".
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StopCause {
    /// Stored blocks that cannot be read.
    #[error("{0}")]
    Unreadable(StorageFailure),
    #[error("{0}")]
    WriteFailed(WriteFailure),
    /// The ImmutableDB does not take the next block, and no file is to blame.
    #[error("{0}")]
    Refused(String),
    /// A block of the ImmutableDB certifies it. The next start cuts the chain before the first
    /// such block (`ChainDbMissingEndorserBlock`, ouroboros-consensus 12.0.1 `ChainDB/API.hs`,
    /// which `Node/Exit.hs` counts as corruption).
    #[error("the endorser block {0}, which a block of the ImmutableDB certifies, is not stored")]
    MissingEndorserBlock(LeiosPoint),
    #[error("a change to the ChainDB was cut off by a panic")]
    Panicked,
}

impl StopCause {
    /// Whether the next start has to check the whole database, so that no clean
    /// marker may vouch for it. cardano-node keeps its marker for a full disk and
    /// missing permissions alone (see [`WriteFailure::requires_recovery`]), and for
    /// what is no failure of the storage: `ImmutableDB.ApiMisuse`, its answer to a
    /// block it does not take, is `Other` in `toExitReason` (`Node/Exit.hs`).
    pub fn requires_recovery(&self) -> bool {
        match self {
            StopCause::WriteFailed(failure) => failure.requires_recovery(),
            StopCause::Refused(_) => false,
            StopCause::Unreadable(_) | StopCause::MissingEndorserBlock(_) | StopCause::Panicked => {
                true
            }
        }
    }

    pub fn unreadable(&self) -> Option<&StorageFailure> {
        match self {
            StopCause::Unreadable(failure) => Some(failure),
            _ => None,
        }
    }

    pub fn write_failure(&self) -> Option<&WriteFailure> {
        match self {
            StopCause::WriteFailed(failure) => Some(failure),
            _ => None,
        }
    }
}

impl From<StopCause> for std::io::Error {
    fn from(cause: StopCause) -> Self {
        let kind = cause
            .write_failure()
            .map_or(std::io::ErrorKind::Other, |f| f.kind);
        std::io::Error::new(kind, cause)
    }
}

/// The one place that says whether the ChainDB may still be written. The ChainDB
/// and its two databases hold the same one.
#[derive(Debug, Clone)]
pub(crate) struct StopState {
    cause: watch::Sender<Option<StopCause>>,
    /// Something that went wrong, the first or a later one, requires recovery.
    recovery: Arc<AtomicBool>,
    /// The directory of the clean marker, once the ImmutableDB is open for writing.
    marker_dir: Arc<OnceLock<PathBuf>>,
}

impl StopState {
    pub(crate) fn new() -> Self {
        Self {
            cause: watch::Sender::new(None),
            recovery: Arc::new(AtomicBool::new(false)),
            marker_dir: Arc::default(),
        }
    }

    /// Remove the clean marker in `dir` when something requires recovery. A database
    /// that is open only for reading is somebody else's, and keeps it.
    pub(crate) fn remove_marker_in(&self, dir: &Path) {
        // Set once: the database is opened for writing once.
        let _ = self.marker_dir.set(dir.to_path_buf());
    }

    fn remove_marker(&self) {
        let Some(dir) = self.marker_dir.get() else {
            return;
        };
        if let Err(e) = remove_clean_marker(dir) {
            error!(
                "ImmutableDB: the clean marker cannot be removed ({e}). Delete {} by hand, so \
                 that the next start checks every stored block",
                dir.join(CLEAN_MARKER).display()
            );
        }
    }

    /// Write nothing from here on. The first cause is kept, and never cleared.
    /// Returns the one that is kept. A later one still counts for
    /// [`Self::requires_recovery`]: a change cut off by a panic after a full disk
    /// is not covered by what makes a full disk harmless.
    ///
    /// A cause that requires recovery removes the clean marker at once: a node that is
    /// killed before its orderly stop checks everything at the next start. A full disk
    /// or a missing permission leaves what is there. That is a true marker until the
    /// first append of a run, and none after it. It would not come back otherwise when
    /// the database cannot even be opened, on a disk that is still full.
    pub(crate) fn set(&self, cause: StopCause) -> StopCause {
        // Once: every lookup of a damaged chunk comes here, and no marker is written
        // again after a cause that requires recovery.
        if cause.requires_recovery() && !self.requires_recovery() {
            self.require_recovery();
        }
        self.cause.send_if_modified(|kept| {
            if kept.is_some() {
                return false;
            }
            match &cause {
                StopCause::Unreadable(_) => warn!("{cause}"),
                _ => error!("{cause}"),
            }
            *kept = Some(cause.clone());
            true
        });
        self.cause().unwrap_or(cause)
    }

    pub(crate) fn cause(&self) -> Option<StopCause> {
        self.cause.borrow().clone()
    }

    /// No clean marker from here on: the next start must check everything. Called
    /// again, it tries again to remove one that could not be removed.
    pub(crate) fn require_recovery(&self) {
        self.recovery.store(true, Ordering::Release);
        self.remove_marker();
    }

    pub(crate) fn requires_recovery(&self) -> bool {
        self.recovery.load(Ordering::Acquire)
    }

    /// The check before every change.
    pub(crate) fn check(&self) -> Result<(), StopCause> {
        self.cause().map_or(Ok(()), Err)
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Option<StopCause>> {
        self.cause.subscribe()
    }
}
