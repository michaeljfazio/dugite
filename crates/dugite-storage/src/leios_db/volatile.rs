//! The endorser blocks that are not final: one file each.
//!
//! ```text
//! <slot>-<hash>.eb = magic (8) | body length (4) | transactions (4) | closure length (8)
//!                  | body | one byte per transaction | closure
//! ```
//!
//! All numbers are big-endian. The file has its full length from the start, so a transaction has
//! its place whatever comes first. Its byte is set to 1 after the transaction is written.
//!
//! The file is made durable when the last transaction is written, and then its bytes are set. So
//! an endorser block that is complete after a power cut has all of its transactions. What a power
//! cut takes of an incomplete one is fetched again. It can also leave a byte set whose transaction
//! never reached the disk. So whoever reads a transaction checks its hash, and one that is not
//! right counts as missing from then on.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dugite_primitives::hash::{blake2b_256, Hash32};
use dugite_primitives::leios::{EbReference, LeiosPoint};
use dugite_primitives::time::SlotNo;
use parking_lot::Mutex;
use tracing::{info, warn};

use super::{check_body, check_transactions, create_dir, files_in, read_error, read_transactions};
use super::{step, write_at, write_error};
use super::{Closure, EbStoreError, Progress};
use crate::immutable_db::sync_dir;

const MAGIC: &[u8; 8] = b"dugiteEB";
const HEADER: u64 = 24;
const SUFFIX: &str = "eb";
/// A file whose creation was cut off.
const UNFINISHED: &str = "tmp";

/// How much is kept of what no stored block certifies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub bytes: u64,
    pub files: usize,
}

impl Default for Limits {
    /// Room for 340 endorser blocks of the largest size (12.5 MB), which is about two hours of
    /// blocks that all announce one. Real ones are certified after a few blocks, or never.
    fn default() -> Self {
        Self {
            bytes: 4 << 30,
            files: 4_096,
        }
    }
}

#[derive(Debug, Clone)]
struct Entry {
    body_len: u32,
    closure_len: u64,
    written: Vec<bool>,
    missing: usize,
}

impl Entry {
    fn closure_at(&self) -> u64 {
        self.marks_at() + self.written.len() as u64
    }

    fn marks_at(&self) -> u64 {
        HEADER + u64::from(self.body_len)
    }

    fn file_len(&self) -> u64 {
        self.closure_at() + self.closure_len
    }

    fn has(&self, indices: &[usize]) -> bool {
        indices.iter().all(|&i| self.written.get(i) == Some(&true))
    }

    fn progress(&self) -> Progress {
        match self.missing {
            0 => Progress::Complete,
            _ => Progress::Incomplete,
        }
    }

    fn header(&self) -> Vec<u8> {
        let mut header = MAGIC.to_vec();
        header.extend(self.body_len.to_be_bytes());
        header.extend((self.written.len() as u32).to_be_bytes());
        header.extend(self.closure_len.to_be_bytes());
        header
    }
}

#[derive(Debug)]
pub(super) struct Volatile {
    dir: PathBuf,
    pub(super) limits: Limits,
    entries: BTreeMap<LeiosPoint, Entry>,
    complete: Complete,
    /// Those that a stored block certifies, whether they are here or not.
    certified: BTreeSet<LeiosPoint>,
}

/// Those of which nothing is missing. It has a lock of its own, which nobody holds while the disk
/// works, so whoever cannot wait for the store can ask here.
pub(super) type Complete = Arc<Mutex<BTreeSet<LeiosPoint>>>;

/// A body as it is stored, and what is in it.
type Body = (Vec<u8>, Vec<EbReference>);

/// One of them, to be read while others use the store. The file stays readable if it is deleted.
/// What is written in it stays, except what is damaged: so what is found damaged here has to be
/// looked at again in the store.
pub(super) struct Open {
    point: LeiosPoint,
    path: PathBuf,
    file: File,
    body_len: u32,
    closure_at: u64,
}

impl Open {
    fn read(&self, at: u64, len: u64) -> Result<Vec<u8>, EbStoreError> {
        let mut bytes = vec![0; len as usize];
        let read = self.file.read_exact_at(&mut bytes, at);
        read.map(|()| bytes).map_err(|e| read_error(&self.path, &e))
    }

    /// `None`: it is damaged, or cannot be read.
    pub(super) fn body(&self) -> Option<Body> {
        let body = self.read(HEADER, self.body_len.into()).ok()?;
        let references = check_body(self.point, &body).ok()?;
        Some((body, references))
    }

    /// Those that [`Volatile::open_one`] was asked for. `None`: one is damaged, or cannot be read.
    pub(super) fn transactions(&self, indices: &[usize]) -> Option<Vec<Vec<u8>>> {
        let (_, references) = self.body()?;
        let in_range = indices.iter().all(|&index| index < references.len());
        let read = |at, len| self.read(self.closure_at + at, len);
        let read = in_range.then(|| read_transactions(&references, indices, read));
        read?.ok()?
    }
}

/// Where each transaction begins in the closure.
pub(super) fn offsets(references: &[EbReference]) -> Vec<u64> {
    let mut at = 0;
    let begin = references.iter().map(|reference| {
        let begin = at;
        at += u64::from(reference.size);
        begin
    });
    begin.collect()
}

impl Volatile {
    /// A file that is not whole is deleted: its creation was cut off, or it is damaged.
    pub(super) fn open(dir: &Path, limits: Limits) -> Result<Self, EbStoreError> {
        let read_error = |e: io::Error| read_error(dir, &e);
        let mut entries = BTreeMap::new();
        for path in files_in(dir).map_err(read_error)? {
            let suffix = path.extension().and_then(|e| e.to_str());
            if suffix != Some(SUFFIX) && suffix != Some(UNFINISHED) {
                continue;
            }
            match point_of(&path).zip(read_entry(&path).map_err(read_error)?) {
                Some((point, entry)) => {
                    entries.insert(point, entry);
                }
                None => {
                    if suffix == Some(SUFFIX) {
                        warn!(path = %path.display(), "Deleted the file of an endorser block that is not whole");
                    }
                    std::fs::remove_file(&path).map_err(|e| write_error("deleted", &path, &e))?;
                }
            }
        }
        let complete = entries.iter().filter(|(_, entry)| entry.missing == 0);
        let complete = complete.map(|(point, _)| *point).collect();
        Ok(Self {
            dir: dir.to_path_buf(),
            limits,
            entries,
            complete: Arc::new(Mutex::new(complete)),
            certified: BTreeSet::new(),
        })
    }

    fn path(&self, point: LeiosPoint) -> PathBuf {
        let name = format!("{}-{}.{SUFFIX}", point.slot.0, point.hash.to_hex());
        self.dir.join(name)
    }

    pub(super) fn holds(&self, point: LeiosPoint) -> bool {
        self.entries.contains_key(&point)
    }

    pub(super) fn complete(&self) -> Complete {
        Arc::clone(&self.complete)
    }

    pub(super) fn is_complete(&self, point: LeiosPoint) -> bool {
        self.complete.lock().contains(&point)
    }

    pub(super) fn complete_points(&self, from: SlotNo) -> Vec<LeiosPoint> {
        let complete = self.complete.lock();
        let points = complete.iter().filter(|point| point.slot >= from);
        points.copied().collect()
    }

    pub(super) fn missing(&self, point: LeiosPoint) -> Option<Vec<usize>> {
        let written = self.entries.get(&point)?.written.iter().enumerate();
        Some(written.filter(|(_, w)| !**w).map(|(i, _)| i).collect())
    }

    /// A stored block certifies this one, so it is not deleted to make room, and there is always
    /// room for it.
    pub(super) fn certify(&mut self, point: LeiosPoint) {
        self.certified.insert(point);
    }

    pub(super) fn is_certified(&self, point: LeiosPoint) -> bool {
        self.certified.contains(&point)
    }

    pub(super) fn put_body(
        &mut self,
        point: LeiosPoint,
        body: &[u8],
    ) -> Result<Progress, EbStoreError> {
        let references = check_body(point, body)?;
        if let Some(entry) = self.entries.get(&point) {
            return Ok(entry.progress());
        }
        let entry = Entry {
            body_len: body.len() as u32,
            closure_len: references.iter().map(|r| u64::from(r.size)).sum(),
            missing: references.len(),
            written: vec![false; references.len()],
        };
        self.make_room(point, &entry)?;
        let path = self.path(point);
        let unfinished = path.with_extension(UNFINISHED);
        let written = create_dir(&self.dir).and_then(|()| {
            write_new(&unfinished, &entry, body)?;
            step()?;
            std::fs::rename(&unfinished, &path)
        });
        if let Err(e) = written {
            // To give the space back on a full disk. The next start does it otherwise.
            let _ = step().and_then(|()| std::fs::remove_file(&unfinished));
            return Err(write_error("written", &path, &e));
        }
        self.entries.insert(point, entry);
        Ok(Progress::Incomplete)
    }

    /// Delete the oldest ones that no stored block certifies, until there is room for the new
    /// one. It is itself the one to go if it is the oldest. So whoever floods the store with
    /// announcements can only push out what is older than these.
    fn make_room(&mut self, point: LeiosPoint, new: &Entry) -> Result<(), EbStoreError> {
        if self.certified.contains(&point) {
            return Ok(());
        }
        if new.file_len() > self.limits.bytes || self.limits.files == 0 {
            return Err(EbStoreError::Full);
        }
        let others = Vec::from_iter(
            self.entries
                .iter()
                .filter(|(other, _)| !self.certified.contains(other))
                .map(|(other, entry)| (*other, entry.file_len())),
        );
        let mut bytes = new.file_len() + others.iter().map(|(_, len)| len).sum::<u64>();
        let mut files = others.len() + 1;
        for (other, len) in others {
            if bytes <= self.limits.bytes && files <= self.limits.files {
                break;
            }
            if other > point {
                return Err(EbStoreError::Full);
            }
            self.delete(other)?;
            info!(endorser_block = %other, "Deleted an endorser block without a certificate to make room for a newer one");
            bytes -= len;
            files -= 1;
        }
        Ok(())
    }

    pub(super) fn delete(&mut self, point: LeiosPoint) -> Result<(), EbStoreError> {
        let path = self.path(point);
        self.complete.lock().remove(&point);
        let removed = step().and_then(|()| std::fs::remove_file(&path));
        match removed {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(write_error("deleted", &path, &e)),
            _ => {
                self.entries.remove(&point);
                Ok(())
            }
        }
    }

    pub(super) fn put_transactions(
        &mut self,
        point: LeiosPoint,
        transactions: &[(usize, &[u8])],
    ) -> Result<Progress, EbStoreError> {
        let Some((_, references)) = self.read_body(point)? else {
            return Err(EbStoreError::NoBody);
        };
        check_transactions(&references, transactions)?;
        let path = self.path(point);
        let entry = self.entries.get_mut(&point).ok_or(EbStoreError::NoBody)?;
        let offsets = offsets(&references);
        let mut new = BTreeMap::new();
        for &(index, tx) in transactions {
            if !entry.written[index] {
                new.insert(index, tx);
            }
        }
        if new.is_empty() {
            return Ok(entry.progress());
        }
        let completes = entry.missing == new.len();
        let write = || {
            let file = File::options().write(true).open(&path)?;
            for (&index, tx) in &new {
                write_at(&file, tx, entry.closure_at() + offsets[index])?;
            }
            if completes {
                step()?;
                file.sync_all()?;
            }
            for &index in new.keys() {
                write_at(&file, &[1], entry.marks_at() + index as u64)?;
            }
            if completes {
                step()?;
                file.sync_all()?;
                sync_dir(&self.dir)?;
            }
            Ok(())
        };
        // What was written before a failure is written again when it comes again.
        write().map_err(|e: io::Error| write_error("written", &path, &e))?;
        for &index in new.keys() {
            entry.written[index] = true;
        }
        entry.missing -= new.len();
        if completes {
            self.complete.lock().insert(point);
        }
        Ok(entry.progress())
    }

    /// `None` unless it has all of these transactions, or if its file cannot be opened.
    pub(super) fn open_one(&self, point: LeiosPoint, indices: &[usize]) -> Option<Open> {
        let entry = self.entries.get(&point)?;
        if !entry.has(indices) {
            return None;
        }
        let path = self.path(point);
        Some(Open {
            point,
            file: File::open(&path).ok()?,
            path,
            body_len: entry.body_len,
            closure_at: entry.closure_at(),
        })
    }

    /// The body, checked again. One that is damaged is deleted with its transactions.
    pub(super) fn read_body(&mut self, point: LeiosPoint) -> Result<Option<Body>, EbStoreError> {
        let Some(entry) = self.entries.get(&point) else {
            return Ok(None);
        };
        let path = self.path(point);
        let mut body = vec![0; entry.body_len as usize];
        read(&path, &mut body, HEADER)?;
        match check_body(point, &body) {
            Ok(references) if references.len() == entry.written.len() => {
                Ok(Some((body, references)))
            }
            _ => {
                warn!(endorser_block = %point, "The stored endorser block is damaged, and is deleted");
                self.delete(point)?;
                Ok(None)
            }
        }
    }

    /// The transactions at these positions. One that is damaged counts as missing from then on.
    pub(super) fn transactions(
        &mut self,
        point: LeiosPoint,
        indices: &[usize],
    ) -> Result<Option<Vec<Vec<u8>>>, EbStoreError> {
        if !self.entries.get(&point).is_some_and(|e| e.has(indices)) {
            return Ok(None);
        }
        let Some((_, references)) = self.read_body(point)? else {
            return Ok(None);
        };
        let entry = &self.entries[&point];
        let offsets = offsets(&references);
        let (path, closure_at) = (self.path(point), entry.closure_at());
        let mut txs = Vec::with_capacity(indices.len());
        for &index in indices {
            let mut tx = vec![0; references[index].size as usize];
            read(&path, &mut tx, closure_at + offsets[index])?;
            txs.push(tx);
        }
        let damaged = indices
            .iter()
            .zip(&txs)
            .filter(|(&index, tx)| blake2b_256(tx) != references[index].tx_hash);
        let damaged = Vec::from_iter(damaged.map(|(&index, _)| index));
        self.count_as_missing(point, &damaged)?;
        Ok(damaged.is_empty().then_some(txs))
    }

    pub(super) fn closure(&mut self, point: LeiosPoint) -> Result<Option<Closure>, EbStoreError> {
        if !self.is_complete(point) {
            return Ok(None);
        }
        let Some((body, references)) = self.read_body(point)? else {
            return Ok(None);
        };
        let entry = &self.entries[&point];
        let mut bytes = vec![0; entry.closure_len as usize];
        read(&self.path(point), &mut bytes, entry.closure_at())?;
        let closure = Closure {
            body,
            references,
            bytes,
        };
        let damaged = closure.damaged();
        self.count_as_missing(point, &damaged)?;
        Ok(damaged.is_empty().then_some(closure))
    }

    fn count_as_missing(
        &mut self,
        point: LeiosPoint,
        damaged: &[usize],
    ) -> Result<(), EbStoreError> {
        if damaged.is_empty() {
            return Ok(());
        }
        warn!(
            endorser_block = %point,
            transactions = damaged.len(),
            "Stored transactions of an endorser block are damaged. They are fetched again"
        );
        let path = self.path(point);
        self.complete.lock().remove(&point);
        let entry = self.entries.get_mut(&point).ok_or(EbStoreError::NoBody)?;
        for &index in damaged {
            if std::mem::replace(&mut entry.written[index], false) {
                entry.missing += 1;
            }
        }
        let clear = || {
            let file = File::options().write(true).open(&path)?;
            for &index in damaged {
                write_at(&file, &[0], entry.marks_at() + index as u64)?;
            }
            Ok(())
        };
        clear().map_err(|e: io::Error| write_error("written", &path, &e))
    }

    pub(super) fn has_before(&self, slot: SlotNo) -> bool {
        let oldest = self.entries.keys().next();
        oldest.is_some_and(|point| point.slot < slot)
    }

    /// Delete at most `max` of those announced before `slot`, oldest first. How many were.
    pub(super) fn collect(&mut self, slot: SlotNo, max: usize) -> Result<usize, EbStoreError> {
        self.certified.retain(|point| point.slot >= slot);
        let old = self.entries.keys().take_while(|point| point.slot < slot);
        let old = Vec::from_iter(old.take(max).copied());
        for point in &old {
            self.delete(*point)?;
        }
        Ok(old.len())
    }
}

fn point_of(path: &Path) -> Option<LeiosPoint> {
    if path.extension()? != SUFFIX {
        return None;
    }
    let (slot, hash) = path.file_stem()?.to_str()?.split_once('-')?;
    Some(LeiosPoint {
        slot: SlotNo(slot.parse().ok()?),
        hash: Hash32::from_hex(hash).ok()?,
    })
}

/// `None`: the file is not whole.
fn read_entry(path: &Path) -> io::Result<Option<Entry>> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut header = [0; HEADER as usize];
    if len < HEADER {
        return Ok(None);
    }
    file.read_exact(&mut header)?;
    let word = |at: usize| u32::from_be_bytes(header[at..at + 4].try_into().expect("4 bytes"));
    let closure_len = (u64::from(word(16)) << 32) | u64::from(word(20));
    let (body_len, count) = (word(8), word(12));
    let expected = (HEADER + u64::from(body_len) + u64::from(count)).checked_add(closure_len);
    if header[..8] != MAGIC[..] || expected != Some(len) {
        return Ok(None);
    }
    let mut marks = vec![0; count as usize];
    file.read_exact_at(&mut marks, HEADER + u64::from(body_len))?;
    let written = Vec::from_iter(marks.iter().map(|mark| *mark == 1));
    Ok(Some(Entry {
        body_len,
        closure_len,
        missing: written.iter().filter(|w| !**w).count(),
        written,
    }))
}

fn write_new(path: &Path, entry: &Entry, body: &[u8]) -> io::Result<()> {
    step()?;
    let file = File::create(path)?;
    write_at(&file, &entry.header(), 0)?;
    write_at(&file, body, HEADER)?;
    step()?;
    file.set_len(entry.file_len())
}

fn read(path: &Path, buffer: &mut [u8], at: u64) -> Result<(), EbStoreError> {
    let file = File::open(path);
    let read = file.and_then(|file| file.read_exact_at(buffer, at));
    read.map_err(|e| read_error(path, &e))
}
