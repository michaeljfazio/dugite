//! Exclusive advisory lock on the ChainDB database directory (issue #929).
//!
//! Two dugite-node processes pointed at the same `--database-path` would
//! both obtain writable handles to the same chunk files, secondary indexes,
//! `tip.meta`, and `hash_index.dat`, and interleave writes with no error.
//! The ImmutableDB write path is stateful in-process (`ActiveChunk` buffered
//! index, `current_offset`, `BufWriter`), so a second writer is guaranteed
//! corruption, not merely contention.
//!
//! cardano-node locks its DB directory at open — ouroboros-consensus
//! `Ouroboros.Consensus.Node.DbLock.withLockDB` takes an OS file lock on a
//! `lock` file at the database-path root and fails with `The db is used by
//! another process` on conflict. This is the dugite equivalent: an advisory
//! `flock(2)` on `<db>/lock`, acquired in `ChainDB::open` before any other
//! file is touched and held for the lifetime of the [`crate::ChainDB`].
//! Advisory locks are released by the OS on process death, so a crashed
//! process never leaves a stale lock behind.

use std::fs::OpenOptions;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};

use fs2::FileExt;
use tracing::debug;

use crate::chain_db::ChainDBError;

/// An exclusive advisory lock on a database directory.
///
/// Held for the lifetime of the owning `ChainDB`. Dropping it releases the
/// `flock`, allowing another process (or a later open in this process) to
/// acquire the database.
pub struct DbDirLock {
    _file: std::fs::File,
    path: PathBuf,
}

impl DbDirLock {
    /// Acquire an exclusive lock on the database directory.
    ///
    /// Creates (or reuses) `<db_path>/lock` and takes a non-blocking
    /// exclusive `flock` on it. On success the holder's pid is written into
    /// the file so a conflicting open can name it. On conflict returns
    /// [`ChainDBError::DatabaseLocked`] naming the lock file and, when
    /// readable, the pid of the last node that had it.
    pub fn acquire(db_path: &Path) -> Result<Self, ChainDBError> {
        let lock_path = db_path.join("lock");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)?;

        let taken = file.try_lock_exclusive().is_ok();
        refuse_unless(taken, &mut file, &lock_path)?;

        // Record our pid for the conflict message of a later contender.
        // Advisory-informational only — failures here must not fail the open.
        let _ = file.set_len(0);
        let _ = file.rewind();
        let _ = write!(file, "{}", std::process::id());
        let _ = file.flush();

        debug!(lock = %lock_path.display(), pid = std::process::id(), "ChainDB: database directory lock acquired");

        Ok(DbDirLock {
            _file: file,
            path: lock_path,
        })
    }

    /// Take the lock for a tool that only reads, if there is a lock file: `None`
    /// without one, since then no node has the database open. Such tools share the
    /// lock with each other, never with a node. The file is neither created nor
    /// written, so meanwhile it still names the last node's pid.
    pub fn acquire_existing(db_path: &Path) -> Result<Option<Self>, ChainDBError> {
        let lock_path = db_path.join("lock");
        let mut file = match std::fs::File::open(&lock_path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let taken = FileExt::try_lock_shared(&file).is_ok();
        refuse_unless(taken, &mut file, &lock_path)?;
        Ok(Some(DbDirLock {
            _file: file,
            path: lock_path,
        }))
    }

    /// Path of the lock file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// The error for a lock that was not `taken` names the pid in the file, if there is one.
/// It is the last node's, which need not be the holder.
fn refuse_unless(
    taken: bool,
    file: &mut std::fs::File,
    lock_path: &Path,
) -> Result<(), ChainDBError> {
    if taken {
        return Ok(());
    }
    let mut contents = String::new();
    let _ = file.read_to_string(&mut contents);
    let holder_pid = contents.trim();
    Err(ChainDBError::DatabaseLocked {
        lock_path: lock_path.display().to_string(),
        holder: if holder_pid.is_empty() {
            "a node with an unknown pid".to_string()
        } else {
            format!("the last node started there (pid {holder_pid})")
        },
    })
}

impl Drop for DbDirLock {
    /// Unlock before the file is closed. The `flock` belongs to the open file,
    /// not to our descriptor: a child process that another thread has just
    /// forked holds a copy of the descriptor until its `exec` closes it, and
    /// closing ours alone would leave the database locked until then.
    fn drop(&mut self) {
        // Should this fail, the close that follows releases the lock.
        let _ = FileExt::unlock(&self._file);
    }
}

// The lock file itself is deliberately left in place — unlinking it would open
// an acquire/unlink race between two contenders.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquire_writes_pid_and_conflict_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let _lock = DbDirLock::acquire(dir.path()).unwrap();
        let err = match DbDirLock::acquire(dir.path()) {
            Ok(_) => panic!("second acquire must fail"),
            Err(e) => e,
        };
        let msg = err.to_string();
        assert!(
            msg.contains(&std::process::id().to_string()),
            "conflict error must carry the holder pid: {msg}"
        );
    }

    #[test]
    fn released_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        {
            let _lock = DbDirLock::acquire(dir.path()).unwrap();
        }
        let _lock2 = DbDirLock::acquire(dir.path()).expect("reacquire after drop");
    }

    /// A second descriptor of the same open file is what a forked child has.
    #[test]
    fn released_on_drop_though_a_child_has_the_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let lock = DbDirLock::acquire(dir.path()).unwrap();
        let _in_the_child = lock._file.try_clone().unwrap();
        assert!(DbDirLock::acquire(dir.path()).is_err(), "control: held");
        drop(lock);
        let _lock2 = DbDirLock::acquire(dir.path()).expect("reacquire after drop");
    }
}
