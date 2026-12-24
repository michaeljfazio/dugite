//! Persistent snapshots via hard links and metadata files.
//!
//! A snapshot captures the current state of the LSM tree by:
//! 1. Hard-linking all active run files into a snapshot directory
//! 2. Writing a metadata file that records which runs and their level assignments
//!
//! Snapshots are zero-copy (hard links share the same data on disk). Runs that
//! are still referenced by a snapshot are not deleted during compaction.

use std::fs;
use std::path::{Path, PathBuf};

use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use std::io::{Cursor, Write};

use crate::checksums::damaged;
use crate::error::{Error, Result};
use crate::fault::{point, Step};
use crate::fsync::{sync_dir, sync_file};
pub(crate) use crate::run::run_file_paths;

/// Metadata for a snapshot.
#[derive(Debug, Clone)]
pub struct SnapshotMetadata {
    /// Human-readable label.
    pub label: String,
    /// Run IDs included in this snapshot, with their level assignments.
    /// Vec of (level_number, run_id).
    pub runs: Vec<(usize, u64)>,
    /// The next_run_id at snapshot time (for restoring the counter).
    pub next_run_id: u64,
}

impl SnapshotMetadata {
    /// Serialize to bytes. The last four are the CRC32 of the ones before: it is
    /// in the file, so that a rename replaces both together.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut buf = Vec::new();

        // Label: length-prefixed string
        let label_bytes = self.label.as_bytes();
        buf.write_u16::<LittleEndian>(label_bytes.len() as u16)?;
        buf.write_all(label_bytes)?;

        // next_run_id
        buf.write_u64::<LittleEndian>(self.next_run_id)?;

        // Runs: count then (level, run_id) pairs
        buf.write_u32::<LittleEndian>(self.runs.len() as u32)?;
        for &(level, run_id) in &self.runs {
            buf.write_u32::<LittleEndian>(level as u32)?;
            buf.write_u64::<LittleEndian>(run_id)?;
        }
        let crc = crc32fast::hash(&buf);
        buf.write_u32::<LittleEndian>(crc)?;

        Ok(buf)
    }

    /// Deserialize from bytes. An error is damage: a checksum that does not match,
    /// or bytes that [`Self::to_bytes`] does not write.
    pub fn from_bytes(data: &[u8]) -> Result<Self> {
        let Some((data, crc)) = data.split_last_chunk::<4>() else {
            return Err(Error::Manifest(format!(
                "{} bytes are too few for a checksum",
                data.len()
            )));
        };
        let (expected, found) = (u32::from_le_bytes(*crc), crc32fast::hash(data));
        if expected != found {
            return Err(Error::Manifest(format!(
                "checksum mismatch: expected {expected:#010x}, found {found:#010x}"
            )));
        }
        let mut cursor = Cursor::new(data);

        let label_len = cursor.read_u16::<LittleEndian>()? as usize;
        let mut label_buf = vec![0u8; label_len];
        std::io::Read::read_exact(&mut cursor, &mut label_buf)?;
        let label = String::from_utf8(label_buf)
            .map_err(|e| Error::Manifest(format!("invalid snapshot label: {e}")))?;

        let next_run_id = cursor.read_u64::<LittleEndian>()?;

        let run_count = cursor.read_u32::<LittleEndian>()? as usize;
        let mut runs = Vec::with_capacity(run_count);
        for _ in 0..run_count {
            let level = cursor.read_u32::<LittleEndian>()? as usize;
            let run_id = cursor.read_u64::<LittleEndian>()?;
            runs.push((level, run_id));
        }
        if cursor.position() != data.len() as u64 {
            return Err(Error::Manifest("bytes after the last run".to_string()));
        }

        Ok(SnapshotMetadata {
            label,
            runs,
            next_run_id,
        })
    }
}

/// The suffix of the directory a snapshot is built in before it is renamed
/// into place. [`list_snapshots`] never returns such a directory.
pub const STAGING_SUFFIX: &str = ".staging";

/// The suffix of the directory a replaced snapshot is moved to until it is
/// deleted (see [`rename_snapshot`]). A crash or a failed delete leaves it, and
/// it keeps the files of its runs on disk, so whoever prunes snapshots must
/// prune it as the snapshot it was. It ends in [`STAGING_SUFFIX`].
pub const REPLACED_SUFFIX: &str = ".replaced.staging";

/// Save a snapshot by hard-linking run files and writing metadata.
///
/// The snapshot is built in `<name>.staging` and then renamed to `<name>`
/// (replacing any snapshot of that name), so `<name>` is always either the
/// previous snapshot, missing, or the complete new one: a process crash
/// part-way never leaves a `<name>` whose metadata names files it lacks.
///
/// With `fsync` a power loss after the return leaves the snapshot whole: its
/// files and its directory are synced before the rename, and the directory it is
/// in after it. (lsm-tree 1.1.1.0 `saveSnapshot` syncs the files last.) The files
/// of a run are synced when the run is written, and a link is the same file, so
/// only copies are synced here.
///
/// A call that fails before the rename removes what it built and leaves the
/// previous snapshot of that name in place. If only the last sync fails the new
/// one is in place, but may not survive a power loss.
pub fn save_snapshot(
    active_dir: &Path,
    snapshots_dir: &Path,
    name: &str,
    label: &str,
    metadata: &SnapshotMetadata,
    fsync: bool,
) -> Result<()> {
    let staging = format!("{name}{STAGING_SUFFIX}");
    let snap_dir = snapshots_dir.join(&staging);
    if snap_dir.exists() {
        fs::remove_dir_all(&snap_dir)?;
    }
    let built = build_snapshot(active_dir, &snap_dir, label, metadata, fsync)
        .and_then(|()| match snapshots_dir.parent() {
            // The directory of the snapshots may be new itself.
            Some(store) if fsync => Ok(sync_dir(store)?),
            _ => Ok(()),
        })
        .and_then(|()| rename_snapshot(snapshots_dir, &staging, name));
    if built.is_err() {
        let _ = fs::remove_dir_all(&snap_dir);
    }
    built
}

/// Fill the staging directory of [`save_snapshot`].
fn build_snapshot(
    active_dir: &Path,
    snap_dir: &Path,
    label: &str,
    metadata: &SnapshotMetadata,
    fsync: bool,
) -> Result<()> {
    fs::create_dir_all(snap_dir)?;

    // Hard-link all run files
    for &(_, run_id) in &metadata.runs {
        for copy in hard_link_run(active_dir, snap_dir, run_id)? {
            if fsync {
                sync_file(&fs::File::open(copy)?)?;
            }
        }
    }

    // Write the label as a convenience file
    write_file(&snap_dir.join("label.txt"), label.as_bytes(), fsync)?;

    // Write metadata last: a staging directory without it is never renamed.
    let meta_path = snap_dir.join("metadata.bin");
    let meta_bytes = metadata.to_bytes()?;
    point(Step::SnapshotMeta)?;
    write_file(&meta_path, &meta_bytes, fsync)?;
    if fsync {
        sync_dir(snap_dir)?;
    }
    Ok(())
}

fn write_file(path: &Path, bytes: &[u8], fsync: bool) -> Result<()> {
    let mut file = fs::File::create(path)?;
    file.write_all(bytes)?;
    if fsync {
        point(Step::SnapshotSync)?;
        sync_file(&file)?;
    }
    Ok(())
}

/// The names of the complete snapshots in `snapshots_dir`, sorted. A
/// directory still being built (see [`save_snapshot`]) is not one.
pub fn list_snapshots(snapshots_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(snapshots_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .filter(|n| !n.ends_with(STAGING_SUFFIX))
        .filter(|n| snapshots_dir.join(n).join("metadata.bin").exists())
        .collect();
    names.sort();
    names
}

/// The metadata file of the snapshot `name`.
pub(crate) fn metadata_path(snapshots_dir: &Path, name: &str) -> PathBuf {
    snapshots_dir.join(name).join("metadata.bin")
}

/// Load snapshot metadata.
pub fn load_snapshot_metadata(snapshots_dir: &Path, name: &str) -> Result<SnapshotMetadata> {
    let snap_dir = snapshots_dir.join(name);
    if !snap_dir.exists() {
        return Err(Error::SnapshotNotFound(name.to_string()));
    }

    let path = metadata_path(snapshots_dir, name);
    let meta_bytes = fs::read(&path)?;
    SnapshotMetadata::from_bytes(&meta_bytes).map_err(|e| damaged(&path, &e.to_string()))
}

/// See [`crate::find_snapshot_label`].
pub fn find_snapshot_label(snapshots_dir: &Path, name: &str) -> std::io::Result<Option<String>> {
    match fs::read(metadata_path(snapshots_dir, name)) {
        Ok(bytes) => match SnapshotMetadata::from_bytes(&bytes) {
            Ok(metadata) => Ok(Some(metadata.label)),
            Err(e) => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                e.to_string(),
            )),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Delete a snapshot directory and all its contents.
pub fn delete_snapshot(snapshots_dir: &Path, name: &str) -> Result<()> {
    let snap_dir = snapshots_dir.join(name);
    if snap_dir.exists() {
        // The metadata goes first: without it the directory is no snapshot,
        // so a delete that stops half-way leaves none that lacks run files.
        match fs::remove_file(snap_dir.join("metadata.bin")) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        fs::remove_dir_all(&snap_dir)?;
    }
    Ok(())
}

/// Rename snapshot `from` to `to`, replacing any snapshot already named `to`.
///
/// A snapshot is a directory of hard links plus its metadata, so a rename of
/// the directory moves it whole. The old `to` is moved aside first and deleted
/// last, and is moved back when the rename fails: deleting it first would leave
/// neither, or a half-deleted one that still has its metadata. A process crash
/// between the two renames leaves `to` missing and `from` intact. The directory
/// is synced after the renames and before the old one is deleted. When only that
/// sync fails, the new one is in place and the old one is left aside.
pub fn rename_snapshot(snapshots_dir: &Path, from: &str, to: &str) -> Result<()> {
    let src = snapshots_dir.join(from);
    if !src.exists() {
        return Err(Error::SnapshotNotFound(from.to_string()));
    }
    let dst = snapshots_dir.join(to);
    let aside = snapshots_dir.join(format!("{to}{REPLACED_SUFFIX}"));
    if aside.exists() {
        fs::remove_dir_all(&aside)?;
    }
    let replaces = dst.exists();
    if replaces {
        fs::rename(&dst, &aside)?;
    }
    if let Err(e) = point(Step::SnapshotRename).and_then(|()| fs::rename(&src, &dst)) {
        if replaces {
            fs::rename(&aside, &dst)?;
        }
        return Err(e.into());
    }
    point(Step::SnapshotDirSync)?;
    sync_dir(snapshots_dir)?;
    if replaces {
        // Out of the way under a staging name: never listed as a snapshot.
        let _ = fs::remove_dir_all(&aside);
    }
    Ok(())
}

/// Open a snapshot by copying its run files to the active directory.
///
/// Returns the snapshot metadata for level reconstruction.
pub fn open_snapshot(
    snapshots_dir: &Path,
    active_dir: &Path,
    name: &str,
) -> Result<SnapshotMetadata> {
    let snap_dir = snapshots_dir.join(name);
    if !snap_dir.exists() {
        return Err(Error::SnapshotNotFound(name.to_string()));
    }

    let metadata = load_snapshot_metadata(snapshots_dir, name)?;

    // Ensure active dir exists
    fs::create_dir_all(active_dir)?;

    // Hard-link (or copy) run files from snapshot to active
    for &(_, run_id) in &metadata.runs {
        hard_link_run(&snap_dir, active_dir, run_id)?;
    }

    Ok(metadata)
}

/// Make `dst_dir` hold exactly the snapshot's files for each of its runs,
/// for an in-place restore.
///
/// A file is replaced only when it is not already the snapshot's (same
/// inode on unix), and then through a temporary name and a rename, so the
/// path always names a complete file: a manifest that still names it stays
/// openable if the process dies here. A missing snapshot file is an error.
pub fn link_snapshot_runs_replacing(
    snapshots_dir: &Path,
    dst_dir: &Path,
    name: &str,
) -> Result<SnapshotMetadata> {
    let snap_dir = snapshots_dir.join(name);
    let metadata = load_snapshot_metadata(snapshots_dir, name)?;
    fs::create_dir_all(dst_dir)?;
    for &(_, run_id) in &metadata.runs {
        let files = run_file_paths(&snap_dir, run_id);
        for (src, dst) in files.iter().zip(run_file_paths(dst_dir, run_id)) {
            if !src.exists() {
                return Err(Error::Manifest(format!(
                    "snapshot {name} is missing {}",
                    src.display()
                )));
            }
            if same_file(src, &dst) {
                continue;
            }
            let tmp = dst.with_extension("restore-tmp");
            let _ = fs::remove_file(&tmp);
            point(Step::SnapshotLink)?;
            if fs::hard_link(src, &tmp).is_err() {
                fs::copy(src, &tmp)?;
            }
            fs::rename(&tmp, &dst)?;
        }
    }
    Ok(metadata)
}

/// Whether run `run_id` has the same files in both directories.
pub(crate) fn same_run_files(a: &Path, b: &Path, run_id: u64) -> bool {
    let (a, b) = (run_file_paths(a, run_id), run_file_paths(b, run_id));
    a.iter().zip(&b).all(|(a, b)| same_file(a, b))
}

#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_file(_a: &Path, _b: &Path) -> bool {
    false
}

/// Hard-link the files of a run from src_dir to dst_dir, and return those that
/// had to be copied. A file that is missing in src_dir is an error: the snapshot
/// would name a run it lacks.
fn hard_link_run(src_dir: &Path, dst_dir: &Path, run_id: u64) -> Result<Vec<PathBuf>> {
    let mut copies = Vec::new();
    let files = run_file_paths(src_dir, run_id);
    for (src, dst) in files.iter().zip(run_file_paths(dst_dir, run_id)) {
        if !dst.exists() {
            point(Step::SnapshotLink)?;
            // Try hard link first, fall back to copy (cross-device)
            if fs::hard_link(src, &dst).is_err() {
                fs::copy(src, &dst)?;
                copies.push(dst);
            }
        }
    }

    Ok(copies)
}

/// Get the snapshot directory path.
pub fn snapshot_dir(db_path: &Path) -> PathBuf {
    db_path.join("snapshots")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_snapshot_metadata_roundtrip() {
        let meta = SnapshotMetadata {
            label: "test-snap".to_string(),
            runs: vec![(0, 1), (0, 2), (1, 3)],
            next_run_id: 4,
        };

        let bytes = meta.to_bytes().unwrap();
        let restored = SnapshotMetadata::from_bytes(&bytes).unwrap();
        assert_eq!(restored.label, "test-snap");
        assert_eq!(restored.runs, vec![(0, 1), (0, 2), (1, 3)]);
        assert_eq!(restored.next_run_id, 4);
    }

    /// Whatever bit is changed, wherever the file is cut and whatever is added, the
    /// metadata is refused. So are the zeros a power loss can leave, which read as a
    /// snapshot of no runs before there was a checksum.
    #[test]
    fn changed_metadata_is_refused() {
        let good = SnapshotMetadata {
            label: "utxo tip=7".to_string(),
            runs: vec![(0, 5), (1, 3)],
            next_run_id: 6,
        }
        .to_bytes()
        .unwrap();
        assert!(SnapshotMetadata::from_bytes(&good).is_ok(), "control");
        for at in 0..good.len() {
            for bit in 0..8 {
                let mut bad = good.clone();
                bad[at] ^= 1 << bit;
                assert!(SnapshotMetadata::from_bytes(&bad).is_err(), "{at}/{bit}");
            }
            assert!(SnapshotMetadata::from_bytes(&good[..at]).is_err(), "{at}");
        }
        let longer = [&good[..], &[0]].concat();
        assert!(SnapshotMetadata::from_bytes(&longer).is_err());
        let zeros = vec![0; good.len()];
        assert!(SnapshotMetadata::from_bytes(&zeros).is_err());

        // Extra bytes under a checksum of their own are refused as well.
        let mut extra = good[..good.len() - 4].to_vec();
        extra.push(0);
        let crc = crc32fast::hash(&extra).to_le_bytes();
        extra.extend_from_slice(&crc);
        assert!(SnapshotMetadata::from_bytes(&extra).is_err());
    }

    #[test]
    fn test_save_and_load_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let active_dir = dir.path().join("active");
        let snaps_dir = dir.path().join("snapshots");
        fs::create_dir_all(&active_dir).unwrap();

        // Create dummy run files
        for file in run_file_paths(&active_dir, 1) {
            fs::write(file, b"x").unwrap();
        }

        let meta = SnapshotMetadata {
            label: "test".to_string(),
            runs: vec![(0, 1)],
            next_run_id: 2,
        };

        save_snapshot(&active_dir, &snaps_dir, "snap1", "test", &meta, true).unwrap();

        let loaded = load_snapshot_metadata(&snaps_dir, "snap1").unwrap();
        assert_eq!(loaded.label, "test");
        assert_eq!(loaded.runs, vec![(0, 1)]);

        // Verify hard-linked files exist
        for file in run_file_paths(&snaps_dir.join("snap1"), 1) {
            assert!(file.exists(), "{}", file.display());
        }
    }

    /// A crash during a save leaves `<name>.staging` (complete or not) or a
    /// directory without `metadata.bin`. Neither is listed, so nothing reads
    /// a snapshot that was never finished.
    /// Missing and undecodable metadata are "no snapshot"; a failed read is an
    /// error.
    #[test]
    fn find_snapshot_label_tells_a_failed_read_from_a_missing_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let meta = |name: &str| metadata_path(dir.path(), name);
        let find = |name: &str| find_snapshot_label(dir.path(), name);
        assert_eq!(find("absent").unwrap(), None);
        assert_eq!(
            find_snapshot_label(&dir.path().join("no-directory"), "x").unwrap(),
            None
        );
        for name in ["whole", "short", "unreadable"] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        let whole = SnapshotMetadata {
            label: "a label".to_string(),
            runs: vec![(0, 1)],
            next_run_id: 2,
        }
        .to_bytes()
        .unwrap();
        fs::write(meta("whole"), &whole).unwrap();
        assert_eq!(find("whole").unwrap().as_deref(), Some("a label"));
        fs::write(meta("short"), &whole[..5]).unwrap();
        let damaged = find("short").expect_err("damage is not a missing snapshot");
        assert_eq!(damaged.kind(), std::io::ErrorKind::InvalidData);
        // A directory in place of the file: the read fails for every user.
        fs::create_dir(meta("unreadable")).unwrap();
        find("unreadable").expect_err("a failed read is not a missing snapshot");
    }

    #[test]
    fn test_list_snapshots_skips_staging_and_incomplete_directories() {
        let dir = tempfile::tempdir().unwrap();
        let snaps_dir = dir.path().join("snapshots");
        for name in ["done", "partial", "done2.staging"] {
            fs::create_dir_all(snaps_dir.join(name)).unwrap();
        }
        // A staging directory that got as far as its metadata.
        fs::write(snaps_dir.join("done2.staging").join("metadata.bin"), b"m").unwrap();
        fs::write(snaps_dir.join("done").join("metadata.bin"), b"m").unwrap();
        // "partial" has no metadata.bin.
        assert_eq!(list_snapshots(&snaps_dir), vec!["done".to_string()]);
    }

    #[test]
    fn test_delete_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let snaps_dir = dir.path().join("snapshots");
        let snap_dir = snaps_dir.join("snap1");
        fs::create_dir_all(&snap_dir).unwrap();
        fs::write(snap_dir.join("metadata.bin"), b"test").unwrap();

        delete_snapshot(&snaps_dir, "snap1").unwrap();
        assert!(!snap_dir.exists());
    }

    #[test]
    fn test_snapshot_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let snaps_dir = dir.path().join("snapshots");
        fs::create_dir_all(&snaps_dir).unwrap();

        let result = load_snapshot_metadata(&snaps_dir, "nonexistent");
        assert!(result.is_err());
    }
}
