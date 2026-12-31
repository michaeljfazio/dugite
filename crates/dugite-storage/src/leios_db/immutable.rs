//! The endorser blocks that the ImmutableDB's blocks certify: two files per chunk of it, by the
//! slot of the announcement.
//!
//! ```text
//! <chunk>.eb    = { body | closure }
//! <chunk>.index = { slot (8) | hash (32) | offset (8) | body length (4) | closure length (8)
//!                 | crc32 of these 60 bytes (4) }
//! ```
//!
//! All numbers are big-endian, and the slots ascend. Both files only grow. The index entry is
//! written after the data is durable, so what an index names is there. What comes after it was
//! cut off, and is cut at the next start.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use dugite_primitives::hash::Hash32;
use dugite_primitives::leios::{EbReference, LeiosPoint};
use dugite_primitives::time::SlotNo;
use tracing::warn;

use super::{
    check_body, create_dir, files_in, read_error, read_transactions, step, write_at, write_error,
};
use super::{Closure, EbStoreError};
use crate::immutable_db::sync_dir;

const ENTRY: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    point: LeiosPoint,
    offset: u64,
    body_len: u32,
    closure_len: u64,
}

impl Entry {
    fn end(&self) -> u64 {
        self.offset + u64::from(self.body_len) + self.closure_len
    }

    fn encode(&self) -> [u8; ENTRY] {
        let mut bytes = [0; ENTRY];
        bytes[..8].copy_from_slice(&self.point.slot.0.to_be_bytes());
        bytes[8..40].copy_from_slice(self.point.hash.as_ref());
        bytes[40..48].copy_from_slice(&self.offset.to_be_bytes());
        bytes[48..52].copy_from_slice(&self.body_len.to_be_bytes());
        bytes[52..60].copy_from_slice(&self.closure_len.to_be_bytes());
        let crc = crc32fast::hash(&bytes[..60]);
        bytes[60..].copy_from_slice(&crc.to_be_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let crc = u32::from_be_bytes(bytes[60..64].try_into().ok()?);
        if crc32fast::hash(&bytes[..60]) != crc {
            return None;
        }
        let long = |at: usize| Some(u64::from_be_bytes(bytes[at..at + 8].try_into().ok()?));
        Some(Self {
            point: LeiosPoint {
                slot: SlotNo(long(0)?),
                hash: Hash32::from_bytes(bytes[8..40].try_into().ok()?),
            },
            offset: long(40)?,
            body_len: u32::from_be_bytes(bytes[48..52].try_into().ok()?),
            closure_len: long(52)?,
        })
    }
}

/// A final endorser block in its file. One that is damaged is an error: nobody can be asked for it
/// by its blocks again, which are final.
#[derive(Debug)]
pub(super) struct Located {
    path: PathBuf,
    entry: Entry,
}

impl Located {
    fn read(&self, file: &File, at: u64, len: u64) -> Result<Vec<u8>, EbStoreError> {
        let mut bytes = vec![0; len as usize];
        let read = file.read_exact_at(&mut bytes, self.entry.offset + at);
        read.map(|()| bytes).map_err(|e| read_error(&self.path, &e))
    }

    fn damaged(&self) -> EbStoreError {
        let (point, path) = (self.entry.point, self.path.display());
        EbStoreError::Read(format!("endorser block {point} in {path} is damaged"))
    }

    fn open(&self) -> Result<(File, Vec<u8>, Vec<EbReference>), EbStoreError> {
        let file = File::open(&self.path).map_err(|e| read_error(&self.path, &e))?;
        let body = self.read(&file, 0, self.entry.body_len.into())?;
        let references = check_body(self.entry.point, &body).map_err(|_| self.damaged())?;
        Ok((file, body, references))
    }

    pub(super) fn body(&self) -> Result<Vec<u8>, EbStoreError> {
        Ok(self.open()?.1)
    }

    /// The transactions at these positions. `None` if it has fewer.
    pub(super) fn transactions(
        &self,
        indices: &[usize],
    ) -> Result<Option<Vec<Vec<u8>>>, EbStoreError> {
        let (file, _, references) = self.open()?;
        if indices.iter().any(|&index| index >= references.len()) {
            return Ok(None);
        }
        let read = |at, len| self.read(&file, u64::from(self.entry.body_len) + at, len);
        let transactions = read_transactions(&references, indices, read)?;
        transactions.map(Some).ok_or_else(|| self.damaged())
    }

    pub(super) fn closure(&self) -> Result<Closure, EbStoreError> {
        let (file, body, references) = self.open()?;
        let bytes = self.read(&file, self.entry.body_len.into(), self.entry.closure_len)?;
        let closure = Closure {
            body,
            references,
            bytes,
        };
        match closure.damaged().is_empty() {
            true => Ok(closure),
            false => Err(self.damaged()),
        }
    }
}

#[derive(Debug)]
pub(super) struct Immutable {
    dir: PathBuf,
    chunk_slots: u64,
    /// The newest one.
    tip: Option<Entry>,
}

impl Immutable {
    /// Open, and cut off what the last append left unfinished.
    pub(super) fn open(dir: &Path, chunk_slots: u64) -> Result<Self, EbStoreError> {
        let mut db = Self {
            dir: dir.to_path_buf(),
            chunk_slots,
            tip: None,
        };
        db.cut_after(|_| true)?;
        Ok(db)
    }

    fn file(&self, chunk: u64, suffix: &str) -> PathBuf {
        self.dir.join(format!("{chunk:05}.{suffix}"))
    }

    fn chunk_of(&self, point: LeiosPoint) -> u64 {
        point.slot.0 / self.chunk_slots
    }

    /// The chunks with a file of either kind, ascending.
    fn chunks(&self) -> Result<Vec<u64>, EbStoreError> {
        let files = files_in(&self.dir).map_err(|e| read_error(&self.dir, &e))?;
        let chunks = files.iter().filter_map(|path| {
            let known = matches!(path.extension()?.to_str()?, "eb" | "index");
            path.file_stem()?.to_str()?.parse().ok().filter(|_| known)
        });
        let chunks = std::collections::BTreeSet::<u64>::from_iter(chunks);
        Ok(chunks.into_iter().collect())
    }

    /// The entries of a chunk that are right, each with its place in the index. A damaged one is
    /// left out, and says nothing about the ones after it.
    fn entries(&self, chunk: u64) -> Result<Vec<(usize, Entry)>, EbStoreError> {
        let path = self.file(chunk, "index");
        let index = match std::fs::read(&path) {
            Ok(index) => index,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(read_error(&path, &e)),
        };
        let mut entries: Vec<(usize, Entry)> = Vec::with_capacity(index.len() / ENTRY);
        for (at, bytes) in index.chunks_exact(ENTRY).enumerate() {
            let Some(entry) = Entry::decode(bytes) else {
                continue;
            };
            let follows = entries.last().is_none_or(|(_, last)| {
                entry.offset >= last.end() && entry.point.slot > last.point.slot
            });
            if follows && self.chunk_of(entry.point) == chunk {
                entries.push((at, entry));
            }
        }
        Ok(entries)
    }

    /// Keep the entries up to the last one that is whole and that `keep` wants, which holds for
    /// all before it. All is read before anything is cut. After an error the tip is the old one.
    fn cut_after(&mut self, keep: impl Fn(&Entry) -> bool) -> Result<(), EbStoreError> {
        let mut tip = None;
        // The chunk, and how much of its index and its data stays.
        let mut cuts = Vec::new();
        for chunk in self.chunks()?.into_iter().rev() {
            let data = self.file(chunk, "eb");
            let data_len = len_of(&data).map_err(|e| read_error(&data, &e))?;
            let data_len = data_len.unwrap_or(0);
            let mut entries = self.entries(chunk)?;
            entries.retain(|(_, entry)| entry.end() <= data_len && keep(entry));
            let (places, end) = match entries.last() {
                Some((at, last)) => (at + 1, last.end()),
                None => (0, 0),
            };
            if places > entries.len() {
                warn!(
                    index = %self.file(chunk, "index").display(),
                    damaged = places - entries.len(),
                    "The index of the final endorser blocks is damaged: some of them are not found"
                );
            }
            cuts.push((chunk, (places * ENTRY) as u64, end));
            tip = entries.last().map(|(_, last)| *last);
            if tip.is_some() {
                break;
            }
        }
        for (chunk, index_end, data_end) in cuts {
            // The index first, so it never names what is gone.
            let (index, data) = (self.file(chunk, "index"), self.file(chunk, "eb"));
            cut(&index, index_end)
                .and_then(|()| cut(&data, data_end))
                .and_then(|()| sync_dir(&self.dir))
                .map_err(|e| write_error("cut", &index, &e))?;
        }
        self.tip = tip;
        Ok(())
    }

    /// Delete those announced at `slot` or later.
    pub(super) fn truncate(&mut self, slot: SlotNo) -> Result<(), EbStoreError> {
        match self.tip {
            Some(tip) if tip.point.slot >= slot => self.cut_after(|entry| entry.point.slot < slot),
            _ => Ok(()),
        }
    }

    fn find(&self, point: LeiosPoint) -> Result<Option<Entry>, EbStoreError> {
        if self.tip.is_none_or(|tip| point.slot > tip.point.slot) {
            return Ok(None);
        }
        let entries = self.entries(self.chunk_of(point))?;
        let found = entries.binary_search_by_key(&point.slot, |(_, entry)| entry.point.slot);
        let found = found.ok().map(|at| entries[at].1);
        Ok(found.filter(|entry| entry.point == point))
    }

    pub(super) fn holds(&self, point: LeiosPoint) -> Result<bool, EbStoreError> {
        Ok(self.find(point)?.is_some())
    }

    /// Where it is, to be read without this store: what an index names stays as it is. `None`: it
    /// is not there.
    pub(super) fn locate(&self, point: LeiosPoint) -> Result<Option<Located>, EbStoreError> {
        let path = self.file(self.chunk_of(point), "eb");
        Ok(self.find(point)?.map(|entry| Located { path, entry }))
    }

    /// Append endorser blocks, ascending, and make them durable. After an error none of them is
    /// there. Ones that are there already are passed over.
    pub(super) fn append(
        &mut self,
        endorser_blocks: impl Iterator<Item = Result<(LeiosPoint, Closure), EbStoreError>>,
    ) -> Result<(), EbStoreError> {
        let before = self.tip;
        let result = self.append_all(endorser_blocks);
        if result.is_err() {
            // What cannot be cut now is cut at the next start. Until then it is after the tip.
            self.tip = before;
            let slot = before.map_or(SlotNo(0), |tip| SlotNo(tip.point.slot.0 + 1));
            let _ = self.cut_after(|entry| entry.point.slot < slot);
        }
        result
    }

    fn append_all(
        &mut self,
        endorser_blocks: impl Iterator<Item = Result<(LeiosPoint, Closure), EbStoreError>>,
    ) -> Result<(), EbStoreError> {
        let mut open: Option<Chunk> = None;
        for next in endorser_blocks {
            let (point, closure) = next?;
            let tip = open.as_ref().and_then(Chunk::tip).or(self.tip);
            if tip.is_some_and(|tip| point.slot <= tip.point.slot) {
                if tip.is_some_and(|tip| tip.point == point) || self.holds(point)? {
                    continue;
                }
                return Err(EbStoreError::OutOfOrder(point));
            }
            let chunk = self.chunk_of(point);
            if open.as_ref().is_some_and(|open| open.chunk != chunk) {
                self.finish(open.take())?;
            }
            if open.is_none() {
                open = Some(self.open_chunk(chunk)?);
            }
            let open = open.as_mut().expect("opened");
            open.add(point, &closure)
                .map_err(|e| write_error("appended to", &self.file(chunk, "eb"), &e))?;
        }
        self.finish(open)
    }

    fn open_chunk(&self, chunk: u64) -> Result<Chunk, EbStoreError> {
        let tip = self.tip.filter(|tip| self.chunk_of(tip.point) == chunk);
        let open = |suffix: &str| {
            step()?;
            let path = self.file(chunk, suffix);
            File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(path)
        };
        let places = self.entries(chunk)?.last().map_or(0, |(at, _)| at + 1);
        let created = create_dir(&self.dir);
        let files = created
            .and_then(|()| open("eb"))
            .and_then(|data| Ok((data, open("index")?)));
        let (data, index) =
            files.map_err(|e| write_error("opened", &self.file(chunk, "eb"), &e))?;
        Ok(Chunk {
            chunk,
            data,
            index,
            index_end: (places * ENTRY) as u64,
            end: tip.map_or(0, |tip| tip.end()),
            new: Vec::new(),
        })
    }

    fn finish(&mut self, open: Option<Chunk>) -> Result<(), EbStoreError> {
        let Some(open) = open else {
            return Ok(());
        };
        let write = || {
            step()?;
            open.data.sync_all()?;
            let entries = Vec::from_iter(open.new.iter().flat_map(Entry::encode));
            write_at(&open.index, &entries, open.index_end)?;
            step()?;
            open.index.sync_all()?;
            step()?;
            sync_dir(&self.dir)
        };
        write().map_err(|e| write_error("appended to", &self.file(open.chunk, "index"), &e))?;
        self.tip = open.tip().or(self.tip);
        Ok(())
    }
}

/// The chunk that is appended to.
struct Chunk {
    chunk: u64,
    data: File,
    index: File,
    index_end: u64,
    end: u64,
    /// Written to `data`, not yet to `index`.
    new: Vec<Entry>,
}

impl Chunk {
    fn tip(&self) -> Option<Entry> {
        self.new.last().copied()
    }

    fn add(&mut self, point: LeiosPoint, closure: &Closure) -> io::Result<()> {
        let entry = Entry {
            point,
            offset: self.end,
            body_len: closure.body.len() as u32,
            closure_len: closure.bytes.len() as u64,
        };
        write_at(&self.data, &closure.body, self.end)?;
        let closure_at = self.end + closure.body.len() as u64;
        write_at(&self.data, &closure.bytes, closure_at)?;
        self.end = entry.end();
        self.new.push(entry);
        Ok(())
    }
}

/// `None`: there is no such file. Any other error says nothing about it.
fn len_of(path: &Path) -> io::Result<Option<u64>> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(Some(meta.len())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Shorten the file at `path` to `len`, and delete it if that is 0.
fn cut(path: &Path, len: u64) -> io::Result<()> {
    let Some(old) = len_of(path)? else {
        return Ok(());
    };
    if len == 0 {
        step()?;
        return std::fs::remove_file(path);
    }
    if old > len {
        step()?;
        let file = File::options().write(true).open(path)?;
        file.set_len(len)?;
        file.sync_all()?;
    }
    Ok(())
}
