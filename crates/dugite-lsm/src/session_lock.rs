//! File-based exclusive session lock.
//!
//! Prevents multiple processes from opening the same LSM database
//! simultaneously, which would cause data corruption.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use fs2::FileExt;

use crate::error::{Error, Result};

/// `NotFound`, or `NotADirectory` (a path component is a file).
fn is_absent(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// Take the flock. Only a contended lock means another session holds the
/// database; any other failure (EACCES, EIO, ENOLCK, a file system without
/// flock) is reported as what it is, never as "locked by another process".
fn lock_or_report(file: &File, lock_path: &Path) -> Result<()> {
    match file.try_lock_exclusive() {
        Ok(()) => Ok(()),
        Err(e)
            if e.kind() == fs2::lock_contended_error().kind()
                && e.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
        {
            Err(Error::DatabaseLocked(format!(
                "{}: {e}",
                lock_path.display()
            )))
        }
        Err(e) => Err(Error::LockFailed(format!("{}: {e}", lock_path.display()))),
    }
}

/// An exclusive lock on a database directory.
///
/// The lock is held for the lifetime of this struct. Dropping it releases
/// the lock, allowing other processes to open the database.
pub struct SessionLock {
    _file: File,
    path: PathBuf,
}

#[allow(dead_code)]
impl SessionLock {
    /// Acquire an exclusive lock on the database at the given path.
    ///
    /// Creates a `lock` file in the directory and acquires an exclusive flock on it.
    /// Returns an error if another process already holds the lock.
    pub fn acquire(db_path: &Path) -> Result<Self> {
        let lock_path = db_path.join("lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|e| Error::LockFailed(format!("{}: {e}", lock_path.display())))?;

        lock_or_report(&file, &lock_path)?;

        Ok(SessionLock {
            _file: file,
            path: lock_path,
        })
    }

    /// Take the lock of the database at `db_path` only if it has one: `None`
    /// when there is no lock file, or no directory to hold one (nothing can
    /// hold it, and none is created). `Err(DatabaseLocked)` when another
    /// session holds it, `Err(LockFailed)` when that cannot be told. For a
    /// caller that must keep the database unopened by others while it moves
    /// or deletes it.
    pub fn acquire_existing(db_path: &Path) -> Result<Option<Self>> {
        let lock_path = db_path.join("lock");
        let file = match OpenOptions::new().read(true).write(true).open(&lock_path) {
            Ok(file) => file,
            Err(e) if is_absent(&e) => return Ok(None),
            Err(e) => return Err(Error::LockFailed(format!("{}: {e}", lock_path.display()))),
        };
        lock_or_report(&file, &lock_path)?;
        Ok(Some(SessionLock {
            _file: file,
            path: lock_path,
        }))
    }

    /// Whether a live session holds the database at `db_path`, without
    /// keeping it: see [`SessionLock::acquire_existing`]. The lock is released
    /// again before this returns.
    pub fn check_free(db_path: &Path) -> Result<()> {
        Self::acquire_existing(db_path).map(|_| ())
    }

    /// Get the path to the lock file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SessionLock {
    /// Unlock before the file is closed. The `flock` belongs to the open file,
    /// not to our descriptor: a child process that another thread has just
    /// forked holds a copy of the descriptor until its `exec` closes it, and
    /// closing ours alone would leave the database locked until then.
    fn drop(&mut self) {
        // Should this fail, the close that follows releases the lock.
        let _ = FileExt::unlock(&self._file);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_acquire_lock() {
        let dir = tempfile::tempdir().unwrap();
        let lock = SessionLock::acquire(dir.path()).unwrap();
        assert!(lock.path().exists());
    }

    #[test]
    fn test_double_lock_fails() {
        let dir = tempfile::tempdir().unwrap();
        let _lock1 = SessionLock::acquire(dir.path()).unwrap();
        let result = SessionLock::acquire(dir.path());
        assert!(result.is_err());
    }

    #[test]
    fn test_lock_released_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        {
            let _lock = SessionLock::acquire(dir.path()).unwrap();
        }
        // After drop, a new lock should succeed
        let _lock2 = SessionLock::acquire(dir.path()).unwrap();
    }

    /// A second descriptor of the same open file is what a forked child has.
    #[test]
    fn released_on_drop_though_a_child_has_the_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let lock = SessionLock::acquire(dir.path()).unwrap();
        let _in_the_child = lock._file.try_clone().unwrap();
        assert!(SessionLock::acquire(dir.path()).is_err(), "control: held");
        drop(lock);
        let _lock2 = SessionLock::acquire(dir.path()).unwrap();
    }

    #[test]
    fn test_check_free_sees_a_live_session_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        // No lock file: free, and none is created.
        SessionLock::check_free(dir.path()).unwrap();
        assert!(!dir.path().join("lock").exists());
        {
            let _held = SessionLock::acquire(dir.path()).unwrap();
            assert!(matches!(
                SessionLock::check_free(dir.path()),
                Err(Error::DatabaseLocked(_))
            ));
            // The check did not release the holder's lock.
            assert!(SessionLock::acquire(dir.path()).is_err());
        }
        // Released: free again, and the check did not keep the lock.
        SessionLock::check_free(dir.path()).unwrap();
        SessionLock::acquire(dir.path()).unwrap();
    }

    #[test]
    fn test_acquire_existing_holds_the_lock_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(SessionLock::acquire_existing(dir.path()).unwrap().is_none());
        assert!(!dir.path().join("lock").exists());
        // A path under a file has no lock either.
        let file = dir.path().join("f");
        std::fs::write(&file, b"x").unwrap();
        assert!(SessionLock::acquire_existing(&file).unwrap().is_none());
        drop(SessionLock::acquire(dir.path()).unwrap());
        let held = SessionLock::acquire_existing(dir.path()).unwrap().unwrap();
        // Held across the caller's work: nobody else gets in.
        assert!(matches!(
            SessionLock::acquire(dir.path()),
            Err(Error::DatabaseLocked(_))
        ));
        drop(held);
        SessionLock::acquire(dir.path()).unwrap();
    }
}
