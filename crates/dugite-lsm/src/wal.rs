//! Write-ahead log (WAL) for crash recovery.
//!
//! Every write operation (insert/delete) is appended to the WAL before being
//! applied to the memtable. On crash recovery, the WAL is replayed to
//! reconstruct the memtable state that was lost.
//!
//! ## Entry format
//!
//! ```text
//! [total_len: u32 LE]     — byte count from op_tag to end of value (excl CRC)
//! [op_tag:    u8]         — 1 = insert, 2 = delete
//! [key_len:   u16 LE]
//! [key_bytes: key_len]
//! [value_len: u16 LE]     — only if op_tag == 1; the length modulo 65536
//! [value]                 — only if op_tag == 1; the rest of the entry
//! [crc32:     u32 LE]     — CRC of bytes from op_tag to end of value
//! ```
//!
//! `value_len` cannot hold the length of a value of 64 KiB or more. The value
//! is therefore what `total_len` leaves for it, and `value_len` only a check.
//! Logs that older versions wrote are read whole the same way.
//!
//! ## Segment rotation
//!
//! When a segment exceeds `wal_segment_size`, it is closed and a new segment
//! is started. Old segments are deleted after a successful memtable flush.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};

use crate::error::{Error, Result};
use crate::fault::{point, Step};
use crate::key::Key;
use crate::value::Value;

/// Op tag for insert operations.
const OP_INSERT: u8 = 1;
/// Op tag for delete operations.
const OP_DELETE: u8 = 2;

/// A WAL operation recovered from the log.
#[derive(Debug, Clone)]
pub enum WalOp {
    Insert(Key, Value),
    Delete(Key),
}

/// WAL writer: appends operations to the current segment.
pub struct WalWriter {
    /// Directory containing WAL segment files.
    wal_dir: PathBuf,
    /// The current segment. `None` before the first write after `clear` or a
    /// failure, and while a WAL opened disabled has not been written to.
    writer: Option<File>,
    /// The number of the last segment that was opened.
    segment_num: u64,
    /// Length of the current segment: whole entries only.
    segment_bytes: usize,
    /// The current segment ends in part of an entry that could not be removed.
    broken: bool,
    /// Maximum segment size before rotation.
    max_segment_size: usize,
    /// Whether WAL is enabled.
    enabled: bool,
}

impl WalWriter {
    /// Create a new WAL writer.
    ///
    /// If WAL is disabled, all write operations are no-ops.
    pub fn new(wal_dir: &Path, max_segment_size: usize, enabled: bool) -> Result<Self> {
        if enabled {
            fs::create_dir_all(wal_dir)?;
        }

        // Find the highest existing segment number
        let mut wal = WalWriter {
            wal_dir: wal_dir.to_path_buf(),
            writer: None,
            segment_num: if enabled {
                find_max_segment(wal_dir)?
            } else {
                0
            },
            segment_bytes: 0,
            broken: false,
            max_segment_size,
            enabled,
        };
        if enabled {
            wal.next_segment()?;
        }
        Ok(wal)
    }

    /// Open the segment after the last one.
    fn next_segment(&mut self) -> Result<()> {
        self.writer = None;
        fs::create_dir_all(&self.wal_dir)?;
        // The directory can hold higher numbers than this writer has used,
        // when it was opened with the WAL disabled.
        let segment_num = self.segment_num.max(find_max_segment(&self.wal_dir)?) + 1;
        self.writer = Some(open_segment(&self.wal_dir, segment_num)?);
        self.segment_num = segment_num;
        self.segment_bytes = 0;
        Ok(())
    }

    /// Append `buf`, which holds whole entries, to the current segment.
    ///
    /// All of it or nothing: replay stops at the first broken entry of a
    /// segment, so an entry behind a half-written one would be lost. What a
    /// failed write left is cut off again, and if that fails too, no further
    /// write is taken until the log is cleared.
    fn append(&mut self, buf: &[u8]) -> Result<()> {
        if self.broken {
            return Err(Error::WalBroken);
        }
        // Rotate before writing if the current segment is already full.
        if self.writer.is_none() || self.segment_bytes >= self.max_segment_size {
            self.next_segment()?;
        }
        let Some(file) = self.writer.as_mut() else {
            return Err(Error::WalBroken);
        };
        let written = match point(Step::WalAppend) {
            Ok(()) => file.write_all(buf),
            Err(e) => file.write_all(&buf[..buf.len() / 2]).and(Err(e)),
        };
        if let Err(e) = written {
            let cut =
                point(Step::WalTruncate).and_then(|()| file.set_len(self.segment_bytes as u64));
            self.broken = cut.is_err();
            return Err(e.into());
        }
        self.segment_bytes += buf.len();
        Ok(())
    }

    /// Enable or disable the WAL at runtime.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Append an insert operation to the WAL.
    ///
    /// Each call issues a `write_all` + `flush` for durability.  For bulk
    /// block-level writes prefer [`log_batch`] which serialises all entries
    /// into a single `write_all` + one `flush`, eliminating the per-entry
    /// syscall overhead (~10 µs context-switch per flush on Linux).
    pub fn log_insert(&mut self, key: &Key, value: &Value) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        let mut buf = Vec::new();
        encode_insert(&mut buf, key, value)?;
        self.append(&buf)
    }

    /// Append a delete operation to the WAL.
    ///
    /// Each call issues a `write_all` + `flush` for durability.  For bulk
    /// block-level writes prefer [`log_batch`] which serialises all entries
    /// into a single `write_all` + one `flush`.
    pub fn log_delete(&mut self, key: &Key) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        let mut buf = Vec::new();
        encode_delete(&mut buf, key)?;
        self.append(&buf)
    }

    /// Append a batch of insert and delete operations in a single `write_all` + `flush`.
    ///
    /// This is the preferred write path for block-level UTxO diffs.  Compared
    /// to calling [`log_insert`] / [`log_delete`] per entry, batching amortises
    /// the `flush()` syscall cost (≈10 µs context switch on Linux) across all
    /// entries in the batch — a ~300-entry Babbage block pays one flush instead
    /// of 300.
    ///
    /// ## Durability
    ///
    /// All entries are serialised into a single contiguous buffer and written
    /// atomically via one `write_all` call followed by one `flush`.  A crash
    /// between `write_all` and `flush` leaves a partial segment that the WAL
    /// replayer skips via CRC mismatch — exactly the same recovery path as a
    /// mid-entry crash in the single-entry path.  Within the batch the CRC is
    /// per entry (not per batch) so the replayer recovers as many complete
    /// entries as it can from the tail segment.
    ///
    /// ## Segment rotation
    ///
    /// Rotation is checked once before writing.  If the batch itself would
    /// overflow the segment limit the write still proceeds — the segment is
    /// allowed to exceed `max_segment_size` by at most one batch rather than
    /// splitting a batch across two segments (which would complicate the
    /// replayer).  The next single-entry write or batch will trigger rotation.
    pub fn log_batch(&mut self, inserts: &[(Key, Value)], deletes: &[Key]) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if inserts.is_empty() && deletes.is_empty() {
            return Ok(());
        }

        // Pre-compute total buffer size: one framed entry per insert/delete.
        //
        // Insert entry:  4 (total_len) + payload_len + 4 (crc)
        //   payload_len = 1 (op) + 2 (key_len) + key + 2 (value_len) + value
        // Delete entry:  4 (total_len) + payload_len + 4 (crc)
        //   payload_len = 1 (op) + 2 (key_len) + key
        let mut total_bytes: usize = 0;
        for (key, value) in inserts.iter() {
            let payload_len = 1 + 2 + key.len() + 2 + value.len();
            total_bytes += 4 + payload_len + 4;
        }
        for key in deletes.iter() {
            let payload_len = 1 + 2 + key.len();
            total_bytes += 4 + payload_len + 4;
        }

        let mut buf: Vec<u8> = Vec::with_capacity(total_bytes);

        for (key, value) in inserts {
            encode_insert(&mut buf, key, value)?;
        }
        for key in deletes {
            encode_delete(&mut buf, key)?;
        }

        // One write for the whole batch: the key performance gain over the
        // per-entry path.
        self.append(&buf)
    }

    /// Delete all WAL segments (called after successful memtable flush, and
    /// when the tree is restored from a snapshot).
    ///
    /// The segments are deleted even while the WAL is disabled. Every op in
    /// them is already in the memtable (replayed at open or applied since),
    /// so once the memtable is on disk, or discarded for a snapshot, they are
    /// obsolete. Leaving them would replay them on top of newer runs at the
    /// next open.
    ///
    /// They are deleted oldest first. When a delete fails, the segments that
    /// stay are the newest ones, and replaying those over the runs gives every
    /// key they name its last value again. With an older segment left behind
    /// a newer one, replay would bring back values that were overwritten.
    pub fn clear(&mut self) -> Result<()> {
        // Close current writer
        let had_writer = self.writer.take().is_some() || self.broken;

        for segment in list_segments(&self.wal_dir)? {
            match point(Step::WalDelete).and_then(|()| fs::remove_file(&segment)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.broken = false;

        // Start a fresh segment, unless the WAL never had a writer.
        if self.enabled || had_writer {
            self.next_segment()?;
        }
        Ok(())
    }

    /// fsync the WAL directory, making the deletes and creates of `clear`
    /// durable. A segment that comes back after a power loss would replay
    /// ops that belong to a state the caller has replaced.
    pub fn sync_dir(&self) -> Result<()> {
        if self.wal_dir.exists() {
            crate::run::sync_dir(&self.wal_dir)?;
        }
        Ok(())
    }
}

/// The length of a key is a `u16`, here and in the runs.
fn check_key_len(key: &Key) -> Result<()> {
    let (size, max) = (key.len(), u16::MAX as usize);
    if size > max {
        return Err(Error::KeyTooLarge { size, max });
    }
    Ok(())
}

/// Append the framed WAL entry of an insert to `buf`.
fn encode_insert(buf: &mut Vec<u8>, key: &Key, value: &Value) -> Result<()> {
    check_key_len(key)?;
    // op_tag(1) + key_len(2) + key + value_len(2) + value
    let mut payload = Vec::with_capacity(1 + 2 + key.len() + 2 + value.len());
    payload.push(OP_INSERT);
    payload.write_u16::<LittleEndian>(key.len() as u16)?;
    payload.extend_from_slice(key.as_ref());
    // Modulo 65536 for a larger value: see "Entry format".
    payload.write_u16::<LittleEndian>(value.len() as u16)?;
    payload.extend_from_slice(value.as_ref());
    frame(buf, &payload)
}

/// Append the framed WAL entry of a delete to `buf`.
fn encode_delete(buf: &mut Vec<u8>, key: &Key) -> Result<()> {
    check_key_len(key)?;
    // op_tag(1) + key_len(2) + key
    let mut payload = Vec::with_capacity(1 + 2 + key.len());
    payload.push(OP_DELETE);
    payload.write_u16::<LittleEndian>(key.len() as u16)?;
    payload.extend_from_slice(key.as_ref());
    frame(buf, &payload)
}

/// total_len + payload + crc
fn frame(buf: &mut Vec<u8>, payload: &[u8]) -> Result<()> {
    buf.write_u32::<LittleEndian>(payload.len() as u32)?;
    buf.extend_from_slice(payload);
    buf.write_u32::<LittleEndian>(crc32fast::hash(payload))?;
    Ok(())
}

/// The segment files in `wal_dir`, oldest first. A directory that does not
/// exist has none.
fn list_segments(wal_dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(wal_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut segments = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("wal-") && name.ends_with(".log") {
            segments.push(entry.path());
        }
    }
    segments.sort();
    Ok(segments)
}

/// Replay all WAL segments in a directory, returning operations in order.
///
/// Corrupted or truncated entries at the end of a segment are silently skipped
/// (this is expected after a crash — the partially written entry is discarded).
pub fn replay_wal(wal_dir: &Path) -> Result<Vec<WalOp>> {
    let mut ops = Vec::new();
    for segment_path in list_segments(wal_dir)? {
        replay_segment(&segment_path, &mut ops)?;
    }

    Ok(ops)
}

/// Replay a single WAL segment file.
fn replay_segment(path: &Path, ops: &mut Vec<WalOp>) -> Result<()> {
    let file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut reader = BufReader::new(file);
    let mut offset: u64 = 0;

    while offset < file_len {
        // Try to read the next entry. If we hit EOF or corruption, stop.
        match read_wal_entry(&mut reader, offset) {
            Ok((op, bytes_read)) => {
                ops.push(op);
                offset += bytes_read as u64;
            }
            Err(_) => {
                // Truncated/corrupted entry at end of segment — normal after crash
                break;
            }
        }
    }

    Ok(())
}

/// Read a single WAL entry from a reader.
/// Returns the operation and the total bytes consumed.
fn read_wal_entry<R: Read>(reader: &mut R, offset: u64) -> Result<(WalOp, usize)> {
    let total_len = reader
        .read_u32::<LittleEndian>()
        .map_err(|e| Error::WalCorruption {
            offset,
            detail: format!("failed to read entry length: {e}"),
        })? as usize;

    // Read the payload
    let mut payload = vec![0u8; total_len];
    reader
        .read_exact(&mut payload)
        .map_err(|e| Error::WalCorruption {
            offset,
            detail: format!("truncated payload: {e}"),
        })?;

    // Read and verify CRC
    let expected_crc = reader
        .read_u32::<LittleEndian>()
        .map_err(|e| Error::WalCorruption {
            offset,
            detail: format!("failed to read CRC: {e}"),
        })?;

    let actual_crc = crc32fast::hash(&payload);
    if actual_crc != expected_crc {
        return Err(Error::WalCorruption {
            offset,
            detail: format!("CRC mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"),
        });
    }

    // Parse the payload
    let mut cursor = io::Cursor::new(payload.as_slice());
    let op_tag = cursor.read_u8().map_err(|e| Error::WalCorruption {
        offset,
        detail: format!("failed to read op tag: {e}"),
    })?;

    let key_len = cursor
        .read_u16::<LittleEndian>()
        .map_err(|e| Error::WalCorruption {
            offset,
            detail: format!("failed to read key length: {e}"),
        })? as usize;

    let mut key_buf = vec![0u8; key_len];
    cursor
        .read_exact(&mut key_buf)
        .map_err(|e| Error::WalCorruption {
            offset,
            detail: format!("truncated key: {e}"),
        })?;

    let op = match op_tag {
        OP_INSERT => {
            let value_len =
                cursor
                    .read_u16::<LittleEndian>()
                    .map_err(|e| Error::WalCorruption {
                        offset,
                        detail: format!("failed to read value length: {e}"),
                    })?;
            let value_at = cursor.position() as usize;
            let value_buf = payload.split_off(value_at);
            if value_buf.len() as u16 != value_len {
                return Err(Error::WalCorruption {
                    offset,
                    detail: format!(
                        "a value of {} bytes with a stored length of {value_len}",
                        value_buf.len()
                    ),
                });
            }
            WalOp::Insert(Key::new(key_buf), Value::new(value_buf))
        }
        OP_DELETE => WalOp::Delete(Key::new(key_buf)),
        _ => {
            return Err(Error::WalCorruption {
                offset,
                detail: format!("unknown op tag: {op_tag}"),
            });
        }
    };

    let bytes_consumed = 4 + total_len + 4; // len + payload + crc
    Ok((op, bytes_consumed))
}

/// Find the highest segment number in the WAL directory.
fn find_max_segment(wal_dir: &Path) -> Result<u64> {
    let mut max = 0u64;
    for segment in list_segments(wal_dir)? {
        let num = segment
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix("wal-"))
            .and_then(|n| n.strip_suffix(".log"))
            .and_then(|n| n.parse::<u64>().ok());
        max = max.max(num.unwrap_or(0));
    }
    Ok(max)
}

/// Create a WAL segment file.
fn open_segment(wal_dir: &Path, segment_num: u64) -> Result<File> {
    point(Step::WalOpen)?;
    let path = wal_dir.join(format!("wal-{segment_num:06}.log"));
    Ok(OpenOptions::new().create(true).append(true).open(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The insert of `value` under the key `[7, 8]`, byte by byte as every
    /// version has written it: `value_len` wraps around at 65,536.
    fn old_insert(value: &[u8], value_len: u16) -> Vec<u8> {
        let mut payload = vec![1, 2, 0, 7, 8];
        payload.extend(value_len.to_le_bytes());
        payload.extend(value);
        let mut entry = (payload.len() as u32).to_le_bytes().to_vec();
        entry.extend(&payload);
        entry.extend(crc32fast::hash(&payload).to_le_bytes());
        entry
    }

    fn replay_bytes(log: &[u8]) -> Vec<WalOp> {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("wal-000001.log"), log).unwrap();
        replay_wal(dir.path()).unwrap()
    }

    /// A value comes back whole at any length, and so does the entry after it,
    /// also from a log an older version wrote.
    #[test]
    fn test_wal_keeps_values_of_64_kib_and_more() {
        for (len, stored) in [(65_535, 65_535), (65_536, 0), (70_000, 4_464)] {
            let value: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let (key, whole) = (Key::from([7, 8]), Value::from(value.clone()));

            let dir = tempfile::tempdir().unwrap();
            let mut wal = WalWriter::new(dir.path(), 1 << 20, true).unwrap();
            wal.log_insert(&key, &whole).unwrap();
            wal.log_batch(&[(key.clone(), whole)], &[key]).unwrap();
            let written = fs::read(dir.path().join("wal-000001.log")).unwrap();
            let old = old_insert(&value, stored);
            assert_eq!(
                written[..old.len()],
                old,
                "{len}: the format is the old one"
            );

            let ops = replay_bytes(&written);
            assert_eq!(ops.len(), 3, "{len}");
            for op in &ops[..2] {
                let WalOp::Insert(k, v) = op else {
                    panic!("{len}: {op:?}")
                };
                assert_eq!(k.as_ref(), [7, 8]);
                assert!(v.as_ref() == value, "{len}: {} bytes came back", v.len());
            }
            assert!(matches!(&ops[2], WalOp::Delete(k) if k.as_ref() == [7, 8]));
        }
    }

    /// The stored length is still a check: an entry it does not fit is damage.
    #[test]
    fn test_wal_refuses_a_value_that_does_not_fit_its_stored_length() {
        assert_eq!(
            replay_bytes(&old_insert(&[5; 300], 300)).len(),
            1,
            "control"
        );
        for stored in [0, 299, 301] {
            assert!(replay_bytes(&old_insert(&[5; 300], stored)).is_empty());
        }
    }

    /// A key whose length does not fit is not written.
    #[test]
    fn test_wal_refuses_a_key_it_cannot_store() {
        let dir = tempfile::tempdir().unwrap();
        let mut wal = WalWriter::new(dir.path(), 1 << 20, true).unwrap();
        let (longest, too_long) = (Key::from(vec![1; 65_535]), Key::from(vec![1; 65_536]));
        let value = Value::from([9]);
        wal.log_insert(&longest, &value).unwrap();
        for result in [wal.log_insert(&too_long, &value), wal.log_delete(&too_long)] {
            assert!(matches!(result, Err(Error::KeyTooLarge { .. })));
        }
        let ops = replay_wal(dir.path()).unwrap();
        assert!(matches!(&ops[..], [WalOp::Insert(k, _)] if k.len() == 65_535));
    }

    /// A WAL directory that cannot be listed fails `clear`; the segments in
    /// it are not known to be gone.
    #[test]
    fn test_clear_propagates_a_read_dir_error() {
        let dir = tempfile::tempdir().unwrap();
        let not_a_dir = dir.path().join("wal");
        fs::write(&not_a_dir, b"a file where the WAL directory should be").unwrap();
        let mut wal = WalWriter::new(&not_a_dir, 1024, false).unwrap();
        assert!(wal.clear().is_err());
    }

    // ── log_batch tests ──────────────────────────────────────────────────

    /// log_batch with inserts only: all entries replay correctly and
    /// produce the same result as individual log_insert calls.
    #[test]
    fn test_wal_log_batch_inserts_only() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("wal");

        let inserts: Vec<(Key, Value)> = (0u8..5)
            .map(|i| (Key::from([i]), Value::from([i * 10])))
            .collect();

        {
            let mut writer = WalWriter::new(&wal_dir, 64 * 1024 * 1024, true).unwrap();
            writer.log_batch(&inserts, &[]).unwrap();
        }

        let ops = replay_wal(&wal_dir).unwrap();
        assert_eq!(ops.len(), 5);
        for (idx, op) in ops.iter().enumerate() {
            match op {
                WalOp::Insert(k, v) => {
                    assert_eq!(k.as_ref(), &[idx as u8]);
                    assert_eq!(v.as_ref(), &[idx as u8 * 10]);
                }
                _ => panic!("expected insert at idx {idx}"),
            }
        }
    }

    /// log_batch with deletes only: tombstones replay correctly.
    #[test]
    fn test_wal_log_batch_deletes_only() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("wal");

        let deletes: Vec<Key> = (10u8..13).map(|i| Key::from([i])).collect();

        {
            let mut writer = WalWriter::new(&wal_dir, 64 * 1024 * 1024, true).unwrap();
            writer.log_batch(&[], &deletes).unwrap();
        }

        let ops = replay_wal(&wal_dir).unwrap();
        assert_eq!(ops.len(), 3);
        for (idx, op) in ops.iter().enumerate() {
            match op {
                WalOp::Delete(k) => {
                    assert_eq!(k.as_ref(), &[(10 + idx) as u8]);
                }
                _ => panic!("expected delete at idx {idx}"),
            }
        }
    }

    /// log_batch with mixed inserts and deletes: all entries present in
    /// declaration order (inserts first, then deletes — matching encode order).
    #[test]
    fn test_wal_log_batch_mixed() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("wal");

        let inserts = vec![
            (Key::from([1u8]), Value::from([100u8])),
            (Key::from([2u8]), Value::from([200u8])),
        ];
        let deletes = vec![Key::from([3u8]), Key::from([4u8])];

        {
            let mut writer = WalWriter::new(&wal_dir, 64 * 1024 * 1024, true).unwrap();
            writer.log_batch(&inserts, &deletes).unwrap();
        }

        let ops = replay_wal(&wal_dir).unwrap();
        assert_eq!(ops.len(), 4, "expected 2 inserts + 2 deletes");
        // inserts are encoded first
        match &ops[0] {
            WalOp::Insert(k, v) => {
                assert_eq!(k.as_ref(), &[1u8]);
                assert_eq!(v.as_ref(), &[100u8]);
            }
            _ => panic!("ops[0] should be insert"),
        }
        match &ops[1] {
            WalOp::Insert(k, v) => {
                assert_eq!(k.as_ref(), &[2u8]);
                assert_eq!(v.as_ref(), &[200u8]);
            }
            _ => panic!("ops[1] should be insert"),
        }
        match &ops[2] {
            WalOp::Delete(k) => assert_eq!(k.as_ref(), &[3u8]),
            _ => panic!("ops[2] should be delete"),
        }
        match &ops[3] {
            WalOp::Delete(k) => assert_eq!(k.as_ref(), &[4u8]),
            _ => panic!("ops[3] should be delete"),
        }
    }

    /// log_batch on a disabled WAL is a no-op (no file created, returns Ok).
    #[test]
    fn test_wal_log_batch_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("wal");

        let inserts = vec![(Key::from([1u8]), Value::from([99u8]))];
        let mut writer = WalWriter::new(&wal_dir, 64 * 1024 * 1024, false).unwrap();
        writer.log_batch(&inserts, &[]).unwrap();

        // No WAL directory should be created when WAL is disabled.
        assert!(!wal_dir.exists());
    }

    /// log_batch empty: no-op, no file created beyond the open segment.
    #[test]
    fn test_wal_log_batch_empty() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("wal");

        {
            let mut writer = WalWriter::new(&wal_dir, 64 * 1024 * 1024, true).unwrap();
            writer.log_batch(&[], &[]).unwrap();
        }

        // Replay should return 0 ops (empty batch is a no-op).
        let ops = replay_wal(&wal_dir).unwrap();
        assert!(ops.is_empty());
    }

    /// log_batch results are identical to individual log_insert / log_delete calls
    /// (round-trip parity).
    #[test]
    fn test_wal_log_batch_parity_with_individual() {
        let dir_batch = tempfile::tempdir().unwrap();
        let dir_individual = tempfile::tempdir().unwrap();

        let inserts: Vec<(Key, Value)> = (0u8..8)
            .map(|i| (Key::from([i, i + 1]), Value::from(vec![i; 4])))
            .collect();
        let deletes: Vec<Key> = (8u8..11).map(|i| Key::from([i])).collect();

        // Write via batch
        {
            let mut w = WalWriter::new(dir_batch.path(), 64 * 1024 * 1024, true).unwrap();
            w.log_batch(&inserts, &deletes).unwrap();
        }

        // Write via individual calls
        {
            let mut w = WalWriter::new(dir_individual.path(), 64 * 1024 * 1024, true).unwrap();
            for (k, v) in &inserts {
                w.log_insert(k, v).unwrap();
            }
            for k in &deletes {
                w.log_delete(k).unwrap();
            }
        }

        let batch_ops = replay_wal(dir_batch.path()).unwrap();
        let individual_ops = replay_wal(dir_individual.path()).unwrap();

        assert_eq!(batch_ops.len(), individual_ops.len(), "op count must match");
        for (b, i) in batch_ops.iter().zip(individual_ops.iter()) {
            match (b, i) {
                (WalOp::Insert(bk, bv), WalOp::Insert(ik, iv)) => {
                    assert_eq!(bk.as_ref(), ik.as_ref(), "insert key mismatch");
                    assert_eq!(bv.as_ref(), iv.as_ref(), "insert value mismatch");
                }
                (WalOp::Delete(bk), WalOp::Delete(ik)) => {
                    assert_eq!(bk.as_ref(), ik.as_ref(), "delete key mismatch");
                }
                _ => panic!("op type mismatch between batch and individual"),
            }
        }
    }

    #[test]
    fn test_wal_write_and_replay() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("wal");

        // Write some operations
        {
            let mut writer = WalWriter::new(&wal_dir, 64 * 1024 * 1024, true).unwrap();
            writer
                .log_insert(&Key::from([1, 2, 3]), &Value::from([10, 20, 30]))
                .unwrap();
            writer
                .log_insert(&Key::from([4, 5, 6]), &Value::from([40, 50, 60]))
                .unwrap();
            writer.log_delete(&Key::from([1, 2, 3])).unwrap();
        }

        // Replay
        let ops = replay_wal(&wal_dir).unwrap();
        assert_eq!(ops.len(), 3);

        match &ops[0] {
            WalOp::Insert(k, v) => {
                assert_eq!(k.as_ref(), &[1, 2, 3]);
                assert_eq!(v.as_ref(), &[10, 20, 30]);
            }
            _ => panic!("expected insert"),
        }
        match &ops[1] {
            WalOp::Insert(k, v) => {
                assert_eq!(k.as_ref(), &[4, 5, 6]);
                assert_eq!(v.as_ref(), &[40, 50, 60]);
            }
            _ => panic!("expected insert"),
        }
        match &ops[2] {
            WalOp::Delete(k) => {
                assert_eq!(k.as_ref(), &[1, 2, 3]);
            }
            _ => panic!("expected delete"),
        }
    }

    #[test]
    fn test_wal_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("wal");

        let mut writer = WalWriter::new(&wal_dir, 64 * 1024 * 1024, false).unwrap();
        writer
            .log_insert(&Key::from([1]), &Value::from([2]))
            .unwrap();

        // WAL dir should not exist
        assert!(!wal_dir.exists());
    }

    #[test]
    fn test_wal_truncated_entry() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("wal");
        fs::create_dir_all(&wal_dir).unwrap();

        // Write a valid entry then corrupt the file
        {
            let mut writer = WalWriter::new(&wal_dir, 64 * 1024 * 1024, true).unwrap();
            writer
                .log_insert(&Key::from([1, 2]), &Value::from([10, 20]))
                .unwrap();
        }

        // Append garbage (simulates partial write during crash)
        let segment_path = wal_dir.join("wal-000001.log");
        let mut file = OpenOptions::new().append(true).open(&segment_path).unwrap();
        file.write_all(&[0xFF, 0xFF, 0xFF]).unwrap();

        // Replay should recover the valid entry and skip the garbage
        let ops = replay_wal(&wal_dir).unwrap();
        assert_eq!(ops.len(), 1);
    }

    #[test]
    fn test_wal_clear() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("wal");

        let mut writer = WalWriter::new(&wal_dir, 64 * 1024 * 1024, true).unwrap();
        writer
            .log_insert(&Key::from([1]), &Value::from([10]))
            .unwrap();

        writer.clear().unwrap();

        // After clear, replay should return no operations
        let ops = replay_wal(&wal_dir).unwrap();
        assert!(ops.is_empty());
    }

    #[test]
    fn test_wal_segment_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("wal");

        // Very small segment size to force rotation
        let mut writer = WalWriter::new(&wal_dir, 50, true).unwrap();

        for i in 0u8..20 {
            writer
                .log_insert(&Key::from([i]), &Value::from(vec![i; 10]))
                .unwrap();
        }

        // Should have created multiple segments
        let segment_count = fs::read_dir(&wal_dir)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".log")
            })
            .count();
        assert!(
            segment_count > 1,
            "expected multiple segments, got {segment_count}"
        );

        // All operations should still replay correctly
        let ops = replay_wal(&wal_dir).unwrap();
        assert_eq!(ops.len(), 20);
    }

    #[test]
    fn test_wal_crc_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let wal_dir = dir.path().join("wal");
        fs::create_dir_all(&wal_dir).unwrap();

        // Write two entries
        {
            let mut writer = WalWriter::new(&wal_dir, 64 * 1024 * 1024, true).unwrap();
            writer
                .log_insert(&Key::from([1]), &Value::from([10]))
                .unwrap();
            writer
                .log_insert(&Key::from([2]), &Value::from([20]))
                .unwrap();
        }

        // Corrupt the CRC of the second entry (flip a byte in the middle of the file)
        let segment_path = wal_dir.join("wal-000001.log");
        let mut data = fs::read(&segment_path).unwrap();
        // Corrupt a byte in the second entry's payload area
        let mid = data.len() / 2 + 2;
        if mid < data.len() {
            data[mid] ^= 0xFF;
        }
        fs::write(&segment_path, &data).unwrap();

        // Replay should recover the first entry but stop at corruption
        let ops = replay_wal(&wal_dir).unwrap();
        assert_eq!(ops.len(), 1); // Only first entry survives
    }

    fn replayed(wal_dir: &Path) -> Vec<Vec<u8>> {
        let key = |op: &WalOp| match op {
            WalOp::Insert(k, _) | WalOp::Delete(k) => k.as_ref().to_vec(),
        };
        replay_wal(wal_dir).unwrap().iter().map(key).collect()
    }

    /// An append that stops half-way leaves no broken entry: replay ends at
    /// the first one, and would lose every entry written after it.
    #[test]
    fn test_entries_after_a_failed_append_are_replayed() {
        let dir = tempfile::tempdir().unwrap();
        let mut wal = WalWriter::new(dir.path(), 1 << 20, true).unwrap();
        let (k, v) = (|b: u8| Key::from([b]), Value::from([0u8; 20]));
        wal.log_insert(&k(1), &v).unwrap();
        crate::fault::arm(Step::WalAppend, 0);
        assert!(wal.log_insert(&k(2), &v).is_err());
        assert!(wal.log_delete(&k(3)).is_err());
        assert!(wal.log_batch(&[(k(4), v.clone())], &[k(5)]).is_err());
        assert_eq!(crate::fault::disarm(), 3);
        assert_eq!(replayed(dir.path()), [[1]], "nothing of the failed ones");
        wal.log_insert(&k(6), &v).unwrap();
        assert_eq!(replayed(dir.path()), [[1], [6]]);
    }

    /// When the half-written entry cannot be removed either, no write is taken
    /// until the log is cleared.
    #[test]
    fn test_a_log_that_ends_in_a_broken_entry_takes_no_write() {
        let dir = tempfile::tempdir().unwrap();
        let mut wal = WalWriter::new(dir.path(), 1 << 20, true).unwrap();
        wal.log_delete(&Key::from([1])).unwrap();
        crate::fault::arm(Step::WalAppend, 0);
        crate::fault::arm(Step::WalTruncate, 0);
        assert!(wal.log_delete(&Key::from([4])).is_err());
        assert_eq!(crate::fault::disarm(), 2);
        let refused = wal.log_delete(&Key::from([2]));
        assert!(matches!(refused, Err(Error::WalBroken)));
        wal.clear().unwrap();
        wal.log_delete(&Key::from([3])).unwrap();
        assert_eq!(replayed(dir.path()), [[3]]);
    }

    /// A writer opened with the WAL off can have it switched on.
    #[test]
    fn test_a_wal_enabled_later_writes_behind_the_segments_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        for i in 1u8..4 {
            let mut wal = WalWriter::new(dir.path(), 1 << 20, false).unwrap();
            wal.set_enabled(true);
            wal.log_delete(&Key::from([i])).unwrap();
        }
        assert_eq!(replayed(dir.path()), [[1], [2], [3]]);
    }
}
