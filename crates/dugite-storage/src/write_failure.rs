//! A write of the ImmutableDB or the VolatileDB that failed.

use std::io;
use std::path::PathBuf;

/// A write of either database that failed. It stops the node: see
/// [`crate::StopCause`]. It says nothing about the block that was being written:
/// that block is not marked invalid, and the peer that sent it is not punished.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the {database} {} cannot be {operation}: {reason}", .path.display())]
pub struct WriteFailure {
    /// "VolatileDB log" or "ImmutableDB".
    pub database: &'static str,
    /// What was being done, as in "appended to".
    pub operation: &'static str,
    pub path: PathBuf,
    pub reason: String,
    pub kind: io::ErrorKind,
    /// The file system's error number, if it reported one.
    pub os_error: Option<i32>,
}

impl WriteFailure {
    pub(crate) const IMMUTABLE_DB: &'static str = "ImmutableDB";
    pub(crate) const VOLATILE_DB: &'static str = "VolatileDB log";

    /// The disk is full, or the user's quota on it is used up.
    pub fn disk_full(&self) -> bool {
        matches!(
            self.kind,
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
        )
    }

    /// Whether the process or the system has no file descriptor left.
    pub fn out_of_file_descriptors(&self) -> bool {
        matches!(self.os_error, Some(libc::EMFILE | libc::ENFILE))
    }

    /// Whether the next start has to check the whole database. cardano-node leaves
    /// its clean-shutdown marker in place for a full disk and for missing
    /// permissions, and for no other `FsError` (`Node/Exit.hs` `toExitReason`,
    /// `Node/Recovery.hs` `exceptionRequiresRecovery`).
    pub fn requires_recovery(&self) -> bool {
        !self.disk_full() && self.kind != io::ErrorKind::PermissionDenied
    }
}

/// Failure injection for this crate's tests.
#[cfg(test)]
pub(crate) mod fault {
    use std::cell::Cell;
    use std::io;

    /// A place where the file system can refuse to write the log.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(crate) enum Step {
        /// Half of an entry is written, then it fails.
        Append,
        /// The entry is written, and its fsync fails.
        AppendSync,
        /// Cutting a half-written entry off again, in either database.
        Cut,
        /// Writing the new log under its temporary name.
        Rewrite,
        Truncate,
        Sync,
        /// The ImmutableDB has the block and a part of its index entry.
        ImmutableAppend,
        /// The fsync of the chunk and its index.
        ImmutableSync,
        /// A primary index is begun under its temporary name.
        PrimaryIndex,
        /// The files of a chunk without blocks are there, its index is begun.
        EmptyChunk,
        /// A part of `tip.meta` is written.
        TipMeta,
        /// Any change to the files of the endorser blocks. A write is done by half.
        Leios,
    }

    thread_local! {
        static ARMED: Cell<Option<(Step, i32, usize)>> = const { Cell::new(None) };
        static CUT_FAILS: Cell<bool> = const { Cell::new(false) };
    }

    /// Fail every pass through `step` on this thread with `errno`, until `disarm`.
    pub(crate) fn arm(step: Step, errno: i32) {
        arm_after(step, errno, 0);
    }

    /// As [`arm`], letting `skip` passes through first.
    pub(crate) fn arm_after(step: Step, errno: i32, skip: usize) {
        ARMED.set(Some((step, errno, skip)));
    }

    /// Fail the cut as well, whatever else is armed.
    pub(crate) fn arm_cut() {
        CUT_FAILS.set(true);
    }

    pub(crate) fn disarm() {
        ARMED.set(None);
        CUT_FAILS.set(false);
    }

    pub(crate) fn point(step: Step) -> io::Result<()> {
        match ARMED.get() {
            Some((armed, errno, 0)) if armed == step => Err(io::Error::from_raw_os_error(errno)),
            Some((armed, errno, skip)) if armed == step => {
                arm_after(step, errno, skip - 1);
                Ok(())
            }
            _ if step == Step::Cut && CUT_FAILS.get() => {
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
            _ => Ok(()),
        }
    }
}
