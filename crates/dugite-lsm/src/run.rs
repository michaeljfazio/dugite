//! Sorted run: an immutable on-disk SSTable with its bloom filter and fence index.
//!
//! A run is the atomic unit of the LSM tree. Each memtable flush or compaction
//! produces a new run. Runs are immutable once written — they are only deleted
//! when no longer referenced (after compaction or snapshot deletion).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::bloom::BloomFilter;
use crate::cache::{BlockCache, CacheKey};
use crate::checksums::{self, RunChecksums};
use crate::error::{Error, Result};
use crate::fault::{point, Step};
use crate::fence::FenceIndex;
use crate::fsync::{sync_dir, sync_file};
use crate::key::Key;
use crate::merge::Entry;
use crate::sstable::reader::{PagePosition, SsTableReader};
use crate::sstable::writer::{write_sstable, StreamingWriter, WriteResult};
use crate::value::Value;

/// A sorted run on disk.
pub struct Run {
    /// Unique identifier for this run (monotonically increasing).
    pub id: u64,
    /// Fence pointer index for page lookup.
    fence: FenceIndex,
    /// Bloom filter for probabilistic key check.
    bloom: BloomFilter,
    /// SSTable data file reader.
    reader: SsTableReader,
    /// Number of entries in this run.
    pub entry_count: usize,
    /// Number of pages in this run.
    pub page_count: usize,
    /// Page size in bytes.
    page_size: usize,
}

#[allow(dead_code)]
impl Run {
    /// Write a new sorted run from a slice of entries. See [`Run::write_from`].
    pub fn write(
        dir: &Path,
        id: u64,
        entries: &[(Key, Option<Value>)],
        page_size: usize,
        bloom_bits_per_key: usize,
    ) -> Result<Self> {
        let entries = entries.iter().map(|(k, v)| (k, v));
        Self::write_from(dir, id, entries, page_size, bloom_bits_per_key)
    }

    /// Write a new sorted run from the given entries.
    ///
    /// Creates four files: `run-{id:06}.data`, `.bloom`, `.index` and
    /// `.checksums`. On an error some of them may exist: the caller removes them
    /// with [`Run::delete_files`].
    pub fn write_from<'a>(
        dir: &Path,
        id: u64,
        entries: impl ExactSizeIterator<Item = (&'a Key, &'a Option<Value>)>,
        page_size: usize,
        bloom_bits_per_key: usize,
    ) -> Result<Self> {
        Self::write_with(dir, id, page_size, |data| {
            write_sstable(data, entries, page_size, bloom_bits_per_key)
        })
    }

    /// Write the data file with `write_data`, then the others.
    fn write_with(
        dir: &Path,
        id: u64,
        page_size: usize,
        write_data: impl FnOnce(&Path) -> Result<WriteResult>,
    ) -> Result<Self> {
        point(Step::RunData)?;
        let result = write_data(&run_data_path(dir, id))?;
        Self::write_others(dir, id, page_size, result)
    }

    /// Write the files that go with a finished data file.
    fn write_others(dir: &Path, id: u64, page_size: usize, result: WriteResult) -> Result<Self> {
        let data_path = run_data_path(dir, id);
        let bloom_path = run_bloom_path(dir, id);
        let index_path = run_index_path(dir, id);

        // Write bloom filter
        point(Step::RunBloom)?;
        let bloom_bytes = result.bloom.to_bytes();
        fs::write(&bloom_path, &bloom_bytes)?;

        // Write fence index
        point(Step::RunIndex)?;
        let index_bytes = result.fence.to_bytes()?;
        fs::write(&index_path, &index_bytes)?;

        // The checksums are of what was meant to be written, not of what is on disk.
        let sums = RunChecksums {
            data: result.data_crc,
            bloom: crc32fast::hash(&bloom_bytes),
            index: crc32fast::hash(&index_bytes),
        };
        point(Step::RunChecksums)?;
        fs::write(run_checksums_path(dir, id), sums.to_text())?;

        let reader = SsTableReader::open(&data_path, page_size)?;

        Ok(Run {
            id,
            fence: result.fence,
            bloom: result.bloom,
            reader,
            entry_count: result.entry_count,
            page_count: result.page_count,
            page_size,
        })
    }

    /// Open an existing run from disk. Every byte of its files is read and compared
    /// with the checksums written with it: [`Error::FileDamaged`].
    pub fn open(dir: &Path, id: u64, page_size: usize) -> Result<Self> {
        #[cfg(test)]
        OPENED.with(|n| n.set(n.get() + 1));
        let data_path = run_data_path(dir, id);
        let bloom_path = run_bloom_path(dir, id);
        let index_path = run_index_path(dir, id);

        let sums = RunChecksums::read(&run_checksums_path(dir, id))?;

        let bloom_data = fs::read(&bloom_path)?;
        checksums::check(&bloom_path, sums.bloom, crc32fast::hash(&bloom_data))?;
        let bloom = BloomFilter::from_bytes(&bloom_data).ok_or_else(|| {
            crate::error::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("corrupt bloom filter: {}", bloom_path.display()),
            ))
        })?;

        let index_data = fs::read(&index_path)?;
        checksums::check(&index_path, sums.index, crc32fast::hash(&index_data))?;
        let fence = FenceIndex::from_bytes(&index_data)?;

        let reader = SsTableReader::open(&data_path, page_size)?;
        let file_len = fs::metadata(&data_path)?.len();
        let page_count = (file_len / page_size as u64) as usize;

        // Read every page, which checks its checksum, and count the entries (only
        // done at open time). One page is held at a time.
        let (mut pages, mut entry_count) = (0usize, 0usize);
        let mut file = reader.pages_with_crc()?;
        for page in &mut file {
            entry_count += page?.entries.len();
            pages += 1;
        }
        let data_crc = file.file_crc();

        // The fence index names one page per fence entry, at an offset inside
        // the file. A data file cut at a page boundary (or to nothing) still
        // reads as a valid shorter file, so the page count and the last
        // fence offset must agree with the index that was saved with it.
        let invalid = |what: String| {
            crate::error::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{}: {what}", data_path.display()),
            ))
        };
        if pages != fence.len() {
            return Err(invalid(format!(
                "data file holds {pages} pages, the fence index names {}",
                fence.len()
            )));
        }
        if let Some(last) = fence.all_page_offsets().last() {
            if last + page_size as u64 > file_len {
                return Err(invalid(format!(
                    "fence index names a page at offset {last}, past the {file_len}-byte file"
                )));
            }
        }
        // The checksum of a page covers neither its number of entries nor the
        // bytes after them.
        checksums::check(&data_path, sums.data, data_crc)?;

        Ok(Run {
            id,
            fence,
            bloom,
            reader,
            entry_count,
            page_count,
            page_size,
        })
    }

    /// Look up a key in this run.
    ///
    /// Returns `Some(Some(value))` for a live entry, `Some(None)` for a tombstone,
    /// or `None` if the key is not in this run.
    pub fn get(&self, key: &Key, cache: Option<&mut BlockCache>) -> Result<Option<Option<Value>>> {
        // Check bloom filter first
        if !self.bloom.may_contain(key) {
            return Ok(None);
        }

        // Find the page via fence index
        let page_offset = match self.fence.find_page(key) {
            Some(offset) => offset,
            None => return Ok(None),
        };

        let page_index = (page_offset / self.page_size as u64) as u32;
        let cache_key = CacheKey {
            run_id: self.id,
            page_index,
        };

        // Check cache first
        if let Some(cache) = cache {
            if let Some(page) = cache.get(&cache_key) {
                return Ok(page.search(key).cloned());
            }
        }

        // Read from disk
        let page = self.reader.read_page(page_offset)?;
        let result = page.search(key).cloned();

        // We can't insert into cache here since we already consumed the
        // mutable reference above. The caller can handle caching separately.
        // For now, we accept the slight inefficiency.

        Ok(result)
    }

    /// Look up a key in this run with separate cache handling.
    pub fn get_with_cache_insert(
        &self,
        key: &Key,
        cache: &mut BlockCache,
    ) -> Result<Option<Option<Value>>> {
        // Check bloom filter first
        if !self.bloom.may_contain(key) {
            return Ok(None);
        }

        // Find the page via fence index
        let page_offset = match self.fence.find_page(key) {
            Some(offset) => offset,
            None => return Ok(None),
        };

        let page_index = (page_offset / self.page_size as u64) as u32;
        let cache_key = CacheKey {
            run_id: self.id,
            page_index,
        };

        // Check cache
        if let Some(page) = cache.get(&cache_key) {
            return Ok(page.search(key).cloned());
        }

        // Read from disk and cache
        let page = self.reader.read_page(page_offset)?;
        let result = page.search(key).cloned();
        cache.insert(cache_key, page);

        Ok(result)
    }

    /// The entries of this run in sorted order. One page is read at a time, and
    /// held until its last entry is taken.
    ///
    /// Yields an error, and nothing after it, when a page cannot be read or fails
    /// its checksum, and at the end when the file held another number of entries
    /// than the run: one cut at a page boundary reads as a shorter one.
    pub fn stream(self: &Arc<Self>) -> Result<RunStream> {
        Ok(RunStream {
            pages: self.reader.start()?,
            run: Arc::clone(self),
            page: Vec::new().into_iter(),
            taken: 0,
            done: false,
        })
    }

    /// Read all entries from this run in sorted order, into memory.
    #[cfg(test)]
    pub fn scan_all(&self) -> Result<Vec<(Key, Option<Value>)>> {
        let pages = self.reader.read_all_pages()?;
        let mut entries = Vec::with_capacity(self.entry_count);
        for page in pages {
            entries.extend(page.entries);
        }
        Ok(entries)
    }

    /// Read entries in the given key range [from, to] (inclusive both ends).
    pub fn scan_range(&self, from: &Key, to: &Key) -> Result<Vec<(Key, Option<Value>)>> {
        let page_offsets = self.fence.find_pages_in_range(from, to);
        let mut entries = Vec::new();
        for offset in page_offsets {
            let page = self.reader.read_page(offset)?;
            for (key, value) in page.entries {
                if &key >= from && &key <= to {
                    entries.push((key, value));
                }
            }
        }
        Ok(entries)
    }

    /// fsync the run's files and their directory, so the run is durable
    /// before a manifest that names it is saved.
    pub fn sync_files(dir: &Path, id: u64) -> Result<()> {
        point(Step::RunSync)?;
        for path in run_file_paths(dir, id) {
            sync_file(&fs::File::open(&path)?)?;
        }
        Ok(sync_dir(dir)?)
    }

    /// The run in `dir`, where its files are the same files: it goes on reading
    /// the one it has open.
    pub fn moved_to(mut self, dir: &Path) -> Self {
        self.reader.set_path(run_data_path(dir, self.id));
        self
    }

    /// Delete the run files from disk. All of them are tried, and the first
    /// error is returned; a file that is not there is none. A file that stays
    /// is one no manifest names, and the next open removes it.
    pub fn delete_files(dir: &Path, id: u64) -> Result<()> {
        let mut result = Ok(());
        for path in run_file_paths(dir, id) {
            match fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    result = result.and(Err(e.into()));
                }
                _ => {}
            }
        }
        result
    }
}

#[cfg(test)]
thread_local! {
    /// How many runs this thread opened. Opening one reads all of it.
    pub(crate) static OPENED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The id of a run file name (`run-<id>.data|bloom|index|checksums`), or `None` for any
/// other file.
pub(crate) fn run_file_id(name: &str) -> Option<u64> {
    let rest = name.strip_prefix("run-")?;
    let (id, ext) = rest.split_once('.')?;
    if !matches!(ext, "data" | "bloom" | "index" | "checksums") {
        return None;
    }
    id.parse().ok()
}

/// Generate the data file path for a run.
pub fn run_data_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("run-{id:06}.data"))
}

/// Generate the bloom filter file path for a run.
pub fn run_bloom_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("run-{id:06}.bloom"))
}

/// Generate the fence index file path for a run.
pub fn run_index_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("run-{id:06}.index"))
}

/// Generate the checksums file path for a run.
pub fn run_checksums_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("run-{id:06}.checksums"))
}

/// The files of run `id` in `dir`, all of them.
pub(crate) fn run_file_paths(dir: &Path, id: u64) -> [PathBuf; 4] {
    [
        run_data_path(dir, id),
        run_bloom_path(dir, id),
        run_index_path(dir, id),
        run_checksums_path(dir, id),
    ]
}

/// Write the checksums of run `id` again, of its files as they are now: for a
/// test of a check behind the one of the checksums.
#[cfg(test)]
pub(crate) fn rewrite_checksums(dir: &Path, id: u64) {
    let [data, bloom, index, sums] = run_file_paths(dir, id);
    let crc = |path: &Path| crc32fast::hash(&fs::read(path).unwrap());
    let text = RunChecksums {
        data: crc(&data),
        bloom: crc(&bloom),
        index: crc(&index),
    }
    .to_text();
    fs::write(sums, text).unwrap();
}

/// Writes a new sorted run from entries that are produced while they are written,
/// `at_most` a given number of them, and stops between two of them for as long as
/// the caller likes. The files are those that [`Run::write_from`] writes for the
/// same entries, and an error leaves the same behind.
pub struct RunWriter {
    dir: PathBuf,
    id: u64,
    page_size: usize,
    data: StreamingWriter,
}

impl RunWriter {
    pub fn create(
        dir: &Path,
        id: u64,
        at_most: usize,
        page_size: usize,
        bloom_bits_per_key: usize,
    ) -> Result<Self> {
        point(Step::RunData)?;
        let path = run_data_path(dir, id);
        Ok(RunWriter {
            dir: dir.to_path_buf(),
            id,
            page_size,
            data: StreamingWriter::create(&path, at_most, page_size, bloom_bits_per_key)?,
        })
    }

    /// Add the next entry, whose key is above that of the one before.
    pub fn push(&mut self, (key, value): Entry) -> Result<()> {
        self.data.push(key, value)
    }

    /// See [`StreamingWriter::unsynced`].
    pub fn unsynced(&self) -> usize {
        self.data.unsynced()
    }

    /// See [`StreamingWriter::sync_written`].
    pub fn sync_written(&mut self) -> Result<()> {
        point(Step::MergeSync)?;
        self.data.sync_written()
    }

    /// See [`StreamingWriter::fill_bloom`].
    pub fn fill_bloom(&mut self, keys: usize) -> usize {
        self.data.fill_bloom(keys)
    }

    /// Write the last page and the other files. The run is not synced.
    pub fn finish(self) -> Result<Run> {
        let result = self.data.finish()?;
        Run::write_others(&self.dir, self.id, self.page_size, result)
    }
}

/// See [`Run::stream`].
pub struct RunStream {
    run: Arc<Run>,
    pages: PagePosition,
    /// What is left of the page read last.
    page: std::vec::IntoIter<Entry>,
    /// The entries handed out so far.
    taken: usize,
    done: bool,
}

impl RunStream {
    fn read_next(&mut self) -> Result<Option<Entry>> {
        loop {
            if let Some(entry) = self.page.next() {
                self.taken += 1;
                return Ok(Some(entry));
            }
            // Not twice the page: the old one goes before the new one is read.
            self.page = Vec::new().into_iter();
            point(Step::CompactionRead)?;
            let Some(page) = self.pages.read_next(&self.run.reader)? else {
                break;
            };
            self.page = page.entries.into_iter();
        }
        if self.taken != self.run.entry_count {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "{}: the file holds {} entries, it held {} when it was written or opened",
                    self.run.reader.path().display(),
                    self.taken,
                    self.run.entry_count
                ),
            )));
        }
        Ok(None)
    }
}

impl Iterator for RunStream {
    type Item = Result<Entry>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let next = self.read_next().transpose();
        self.done = !matches!(next, Some(Ok(_)));
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_run_write_and_read() {
        let dir = tempfile::tempdir().unwrap();
        let active_dir = dir.path().join("active");
        fs::create_dir_all(&active_dir).unwrap();

        let entries: Vec<(Key, Option<Value>)> = vec![
            (Key::from([1, 0]), Some(Value::from(vec![10u8; 50]))),
            (Key::from([2, 0]), Some(Value::from(vec![20u8; 50]))),
            (Key::from([3, 0]), None), // tombstone
            (Key::from([4, 0]), Some(Value::from(vec![40u8; 50]))),
        ];

        let run = Run::write(&active_dir, 1, &entries, 4096, 10).unwrap();
        assert_eq!(run.entry_count, 4);
        assert_eq!(run.id, 1);

        // Point lookups
        let mut cache = BlockCache::new(100);
        let result = run
            .get_with_cache_insert(&Key::from([1, 0]), &mut cache)
            .unwrap();
        assert!(result.unwrap().is_some()); // live value

        let result = run
            .get_with_cache_insert(&Key::from([3, 0]), &mut cache)
            .unwrap();
        assert!(result.unwrap().is_none()); // tombstone

        let result = run
            .get_with_cache_insert(&Key::from([5, 0]), &mut cache)
            .unwrap();
        assert!(result.is_none()); // not found
    }

    #[test]
    fn test_run_scan_all() {
        let dir = tempfile::tempdir().unwrap();
        let active_dir = dir.path().join("active");
        fs::create_dir_all(&active_dir).unwrap();

        let entries: Vec<(Key, Option<Value>)> = vec![
            (Key::from([1]), Some(Value::from([10]))),
            (Key::from([2]), Some(Value::from([20]))),
            (Key::from([3]), Some(Value::from([30]))),
        ];

        let run = Run::write(&active_dir, 1, &entries, 4096, 10).unwrap();
        let scanned = run.scan_all().unwrap();
        assert_eq!(scanned.len(), 3);
    }

    #[test]
    fn test_run_open_existing() {
        let dir = tempfile::tempdir().unwrap();
        let active_dir = dir.path().join("active");
        fs::create_dir_all(&active_dir).unwrap();

        let entries: Vec<(Key, Option<Value>)> = vec![
            (Key::from([1]), Some(Value::from([10]))),
            (Key::from([2]), Some(Value::from([20]))),
        ];

        Run::write(&active_dir, 42, &entries, 4096, 10).unwrap();

        // Reopen
        let run = Run::open(&active_dir, 42, 4096).unwrap();
        assert_eq!(run.id, 42);
        assert_eq!(run.entry_count, 2);
    }

    #[test]
    fn test_run_scan_range() {
        let dir = tempfile::tempdir().unwrap();
        let active_dir = dir.path().join("active");
        fs::create_dir_all(&active_dir).unwrap();

        let entries: Vec<(Key, Option<Value>)> = (1u8..=10)
            .map(|i| (Key::from([i]), Some(Value::from([i * 10]))))
            .collect();

        let run = Run::write(&active_dir, 1, &entries, 4096, 10).unwrap();
        let range = run.scan_range(&Key::from([3]), &Key::from([7])).unwrap();
        assert_eq!(range.len(), 5); // 3, 4, 5, 6, 7
    }
}
