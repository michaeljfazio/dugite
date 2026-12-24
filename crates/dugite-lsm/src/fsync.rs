//! Making files, and the entries of a directory, survive a power loss.
//!
//! Some file systems refuse to sync a directory (network and FUSE mounts, so some
//! volumes of a container). cardano-node works there: it syncs files only (lsm-tree
//! 1.1.1.0 `synchroniseDirectoryRecursive`, blockio `API.hs` L253-275, syncs what is in
//! a snapshot's directory, not that directory). So a directory that cannot be synced is
//! no failure here, where a sync that went wrong is one.

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// Whether [`Way::Full`] and [`Way::Plain`] are different calls. Where they are the same,
/// a second try must not follow the first: Linux reports a failed write once per
/// descriptor, with the error code of the file system, and the next `fsync` succeeds
/// though the bytes are lost.
const TWO_WAYS: bool = cfg!(target_os = "macos");

/// The two syncs there are on macOS. Elsewhere they are the same.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Way {
    /// What the standard library does: `fsync`, on macOS `F_FULLFSYNC`, which also
    /// empties the cache of the drive.
    Full,
    /// `fsync`, as cardano-node calls it on every system.
    Plain,
}

impl Way {
    /// Sync `file` this way.
    pub fn sync(self, file: &File) -> io::Result<()> {
        #[cfg(unix)]
        if self == Way::Plain {
            use std::os::fd::AsRawFd;
            loop {
                // SAFETY: `file` keeps the descriptor open for the call.
                if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
                    return Ok(());
                }
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
        file.sync_all()
    }
}

/// Whether the file system does not offer the sync, as opposed to: the sync failed.
fn is_not_offered(e: &io::Error) -> bool {
    e.raw_os_error().is_some_and(|code| {
        [libc::EINVAL, libc::ENOTSUP, libc::EOPNOTSUPP].contains(&code)
            // `F_FULLFSYNC` is a request to the file system, and this is how one that
            // does not know a request answers.
            || (cfg!(target_os = "macos") && code == libc::ENOTTY)
    })
}

fn sync_by(file: &File, sync: &impl Fn(&File, Way) -> io::Result<()>) -> io::Result<()> {
    match sync(file, Way::Full) {
        Err(e) if TWO_WAYS && is_not_offered(&e) => sync(file, Way::Plain),
        done => done,
    }
}

/// Sync a file. Where macOS does not offer the full sync the plain one has to succeed.
pub fn sync_file(file: &File) -> io::Result<()> {
    sync_by(file, &|file, way| way.sync(file))
}

/// Sync a directory, so that the entries created, renamed or removed in it are
/// durable. Where the file system does not offer that, one warning per run says so and
/// the call succeeds. Every other error is returned.
///
/// A directory cannot be opened as a file on Windows, so there this does nothing.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    sync_dir_by(dir, |dir, way| {
        #[cfg(test)]
        if let Some(e) = crate::fault::dir_sync_error() {
            return Err(e);
        }
        way.sync(dir)
    })
}

/// [`sync_dir`] with the sync itself given, for tests of a file system that refuses it.
pub fn sync_dir_by(dir: &Path, sync: impl Fn(&File, Way) -> io::Result<()>) -> io::Result<()> {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if cfg!(not(unix)) {
        return Ok(());
    }
    match sync_by(&File::open(dir)?, &sync) {
        Err(e) if is_not_offered(&e) => {
            if !WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    dir = %dir.display(),
                    "This file system cannot sync a directory ({e}). The node goes on, but \
                     after a power loss the newest ledger snapshot may be missing"
                );
            }
            Ok(())
        }
        done => done,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const REFUSED: [i32; 3] = [libc::EINVAL, libc::ENOTSUP, libc::EOPNOTSUPP];

    /// What `sync` returns when the ways fail with these codes, and the ways it tried.
    fn outcome(
        sync: impl Fn(&dyn Fn(&File, Way) -> io::Result<()>) -> io::Result<()>,
        full: Option<i32>,
        plain: Option<i32>,
    ) -> (Option<i32>, Vec<Way>) {
        let tried = std::cell::RefCell::new(Vec::new());
        let result = sync(&|_, way| {
            tried.borrow_mut().push(way);
            let code = if way == Way::Full { full } else { plain };
            code.map_or(Ok(()), |code| Err(io::Error::from_raw_os_error(code)))
        });
        let code = result.err().map(|e| e.raw_os_error().unwrap());
        (code, tried.into_inner())
    }

    #[test]
    fn a_refused_sync_of_a_file_is_an_error_unless_a_plain_one_succeeds() {
        let file = tempfile::tempfile().unwrap();
        let sync = |full, plain| outcome(|by| sync_by(&file, &by), full, plain);
        assert_eq!(sync(None, None), (None, vec![Way::Full]));
        for code in REFUSED {
            for plain in [None, Some(code), Some(libc::EIO)] {
                let expected = if TWO_WAYS {
                    (plain, vec![Way::Full, Way::Plain])
                } else {
                    // The same call again could hide that bytes are lost.
                    (Some(code), vec![Way::Full])
                };
                assert_eq!(sync(Some(code), plain), expected);
            }
        }
        for code in [libc::EIO, libc::ENOSPC, libc::EBADF] {
            assert_eq!(sync(Some(code), None), (Some(code), vec![Way::Full]));
        }
    }

    #[test]
    fn only_a_refused_sync_of_a_directory_is_no_error() {
        let dir = tempfile::tempdir().unwrap();
        let sync = |full, plain| outcome(|by| sync_dir_by(dir.path(), by), full, plain).0;
        assert_eq!(sync(None, None), None);
        for code in REFUSED {
            assert_eq!(sync(Some(code), Some(code)), None);
            let failed = TWO_WAYS.then_some(libc::EIO);
            assert_eq!(sync(Some(code), Some(libc::EIO)), failed);
        }
        for code in [libc::EIO, libc::ENOSPC, libc::EBADF] {
            assert_eq!(sync(Some(code), None), Some(code));
        }
        let gone = sync_dir(&dir.path().join("gone")).unwrap_err();
        assert_eq!(gone.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn both_ways_work_on_a_real_file_and_a_real_directory() {
        let dir = tempfile::tempdir().unwrap();
        let file = File::create(dir.path().join("f")).unwrap();
        for way in [Way::Full, Way::Plain] {
            way.sync(&file).unwrap();
            way.sync(&File::open(dir.path()).unwrap()).unwrap();
        }
    }
}
