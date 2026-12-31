//! Writing files that hold a secret key.
//!
//! A secret must never be readable by another user, not even for the moment between a write and
//! a `chmod`, and a file must never hold half a key. So the text goes to a new file next to the
//! target, created with mode 0600, is synced, and is then renamed over the target. This is what
//! cardano-api 11.12 does in `handleFileForWritingWithOwnerPermissionImpl`
//! (`Cardano/Api/IO/Internal/Compat/Posix.hs`).
//!
//! cardano-cli 11.7 uses that function for KES and VRF keys and a plain write for the others.
//! A new file has mode 0600 either way, but a plain write keeps the rights of a file that is
//! already there, and so leaves a new key in a world-readable file. Here every key replaces the
//! file. What the plain write does besides is kept, see [`write_key`].

use anyhow::{Context, Result};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Write a payment, stake, cold, genesis, DRep or committee signing key.
///
/// As with cardano-cli's plain write, a file without write permission is an error and is not
/// touched (`chmod 400` protects a cold key), a symbolic link is followed, and a target that is
/// not a regular file (`/dev/stdout`) is written directly.
pub fn write_key(path: &Path, text: impl AsRef<[u8]>) -> Result<()> {
    write_through(path, text.as_ref())
        .with_context(|| format!("failed to write {}", path.display()))
}

/// Write a KES or VRF signing key: whatever is at `path` is replaced, also a file without write
/// permission or a symbolic link, as cardano-cli does.
pub fn write_node_key(path: &Path, text: impl AsRef<[u8]>) -> Result<()> {
    replace(path, text.as_ref()).with_context(|| format!("failed to write {}", path.display()))
}

/// Write a KES, VRF or BLS signing key into the file itself (cardano-cli's
/// `--signing-key-file-in-place`): one that is there keeps its owner, rights and links. A new one
/// is for the owner alone.
pub fn write_in_place(path: &Path, text: impl AsRef<[u8]>) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(path)
        .and_then(|mut file| file.write_all(text.as_ref()))
        .with_context(|| format!("failed to write {}", path.display()))
}

fn write_through(path: &Path, text: &[u8]) -> io::Result<()> {
    if path.symlink_metadata().is_err() {
        return replace(path, text);
    }
    // Opening for writing, without truncating, is the check of the permission.
    let mut file = std::fs::OpenOptions::new().write(true).open(path)?;
    if file.metadata()?.is_file() {
        drop(file);
        replace(&path.canonicalize()?, text)
    } else {
        file.write_all(text)
    }
}

fn replace(path: &Path, text: &[u8]) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a file name"))?;
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let (mut file, tmp) = create_owner_only(dir, name)?;
    let written = file
        .write_all(text)
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&tmp, path));
    if let Err(e) = written {
        // The error to report is the first one.
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // The rename itself has to survive a power failure too.
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// A new file in `dir` that only the owner can read, from its creation on.
fn create_owner_only(dir: &Path, name: &std::ffi::OsStr) -> io::Result<(std::fs::File, PathBuf)> {
    let mut options = std::fs::OpenOptions::new();
    // `create_new` never opens a file or follows a link that is already there.
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    loop {
        let mut tmp_name = name.to_os_string();
        tmp_name.push(format!(".tmp{:016x}", rand::random::<u64>()));
        let tmp = dir.join(tmp_name);
        match options.open(&tmp) {
            Ok(file) => return Ok((file, tmp)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &Path) -> u32 {
        path.symlink_metadata().unwrap().permissions().mode() & 0o777
    }

    fn put(path: &Path, text: &str, mode: u32) {
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Someone who opened the old, world-readable file must not see the new key: the new key is
    /// in another file.
    #[test]
    fn an_open_handle_on_the_old_file_never_sees_the_new_key() {
        use std::io::Read;
        let both: [fn(&Path, &'static str) -> Result<()>; 2] = [write_key, write_node_key];
        for write in both {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("k");
            put(&path, "old", 0o666);
            let mut spy = std::fs::File::open(&path).unwrap();
            write(&path, "secret").unwrap();
            let mut seen = String::new();
            spy.read_to_string(&mut seen).unwrap();
            assert_eq!(seen, "old");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "secret");
            assert_eq!(mode(&path), 0o600);
            assert_eq!(names(dir.path()), ["k"], "no temporary file is left");
        }
    }

    #[test]
    fn the_new_file_is_owner_only_before_anything_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let (_file, tmp) = create_owner_only(dir.path(), "k".as_ref()).unwrap();
        assert_eq!(mode(&tmp), 0o600);
        assert_eq!(std::fs::metadata(&tmp).unwrap().len(), 0);
    }

    #[test]
    fn a_read_only_file_protects_a_key_but_not_a_kes_or_vrf_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cold.skey");
        put(&path, "the only cold key", 0o400);
        write_key(&path, "new").unwrap_err();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "the only cold key");
        assert_eq!(names(dir.path()), ["cold.skey"]);
        write_node_key(&path, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn a_key_goes_through_a_link_and_a_kes_or_vrf_key_replaces_it() {
        let (dir, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (link, target) = (dir.path().join("k"), elsewhere.path().join("real"));
        put(&target, "old", 0o644);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        write_key(&link, "one").unwrap();
        assert!(link.symlink_metadata().unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "one");
        assert_eq!(mode(&target), 0o600);
        write_node_key(&link, "two").unwrap();
        assert!(link.symlink_metadata().unwrap().is_file());
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "two");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "one");
    }

    /// A failure after the temporary file exists: the target is a directory.
    #[test]
    fn a_failed_write_leaves_the_target_and_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("k");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("inside"), "").unwrap();
        write_node_key(&path, "new").unwrap_err();
        assert_eq!(names(dir.path()), ["k"]);
        assert_eq!(names(&path), ["inside"]);
    }

    #[test]
    fn a_target_that_is_no_regular_file_is_written_directly() {
        write_key(Path::new("/dev/null"), "x").unwrap();
        assert!(!Path::new("/dev/null").metadata().unwrap().is_file());
    }
}
