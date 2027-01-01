//! SSTable writer: flushes sorted entries to page-aligned files.
//!
//! Takes a sorted iterator of `(Key, Option<Value>)` entries and writes them
//! into pages. Normal entries share pages (default 65536 bytes), but oversized
//! entries (e.g., Cardano UTxOs with large inline datums) get their own
//! jumbo pages that are rounded up to the page_size alignment.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use crate::bloom::BloomFilter;
use crate::error::Result;
use crate::fence::FenceIndex;
use crate::fsync::Way;
use crate::key::Key;
use crate::sstable::page::{Page, PAGE_HEADER_SIZE};
use crate::value::Value;

/// Result of writing an SSTable: the fence index, bloom filter, and entry count.
pub struct WriteResult {
    pub fence: FenceIndex,
    pub bloom: BloomFilter,
    pub entry_count: usize,
    pub page_count: usize,
    /// The CRC32 of the whole data file.
    pub data_crc: u32,
}

/// Write a sorted run of entries to an SSTable data file.
///
/// The entries MUST be sorted by key. Duplicate keys should have been resolved
/// before calling this function (newest value wins).
///
/// Returns the fence index and bloom filter for the written data.
///
/// The entries are taken by reference, so a memtable is written without being
/// emptied or copied first.
pub fn write_sstable<'a>(
    path: &Path,
    entries: impl ExactSizeIterator<Item = (&'a Key, &'a Option<Value>)>,
    page_size: usize,
    bloom_bits_per_key: usize,
) -> Result<WriteResult> {
    let mut bloom = BloomFilter::new(entries.len(), bloom_bits_per_key);
    let mut pages = PageWriter::create(path, page_size)?;
    for (key, value) in entries {
        // Add ALL keys to bloom filter (including tombstones) so that
        // lookups for deleted keys correctly find the tombstone entry.
        bloom.insert(key);
        pages.push(key.clone(), value.clone())?;
    }
    pages.finish(bloom)
}

/// As [`write_sstable`], for entries that are produced while they are written
/// and whose number, `at_most` a given one, is known only at the end. The files
/// are the same as `write_sstable`'s for the same entries. The writing stops
/// after each entry for as long as the caller likes.
///
/// An entry is held until its page is full. What is held for each entry until
/// the end is the 16-byte hash of its key: the size of the bloom filter follows
/// from the number of keys, and the bits of a key from that size.
pub struct StreamingWriter {
    pages: PageWriter,
    hashes: Vec<(u64, u64)>,
    bloom_bits_per_key: usize,
    /// Once the last entry is written, and how many hashes are in it.
    bloom: Option<(BloomFilter, usize)>,
}

impl StreamingWriter {
    pub fn create(
        path: &Path,
        at_most: usize,
        page_size: usize,
        bloom_bits_per_key: usize,
    ) -> Result<Self> {
        Ok(StreamingWriter {
            hashes: Vec::with_capacity(at_most),
            pages: PageWriter::create(path, page_size)?,
            bloom_bits_per_key,
            bloom: None,
        })
    }

    pub fn push(&mut self, key: Key, value: Option<Value>) -> Result<()> {
        self.hashes.push(BloomFilter::hash(&key));
        self.pages.push(key, value)
    }

    /// The bytes of the data file that no sync has covered.
    pub fn unsynced(&self) -> usize {
        self.pages.unsynced
    }

    /// Hand what is written to the drive, so that the sync at the end has little
    /// left to do. That one is still needed.
    pub fn sync_written(&mut self) -> Result<()> {
        self.pages.file.flush()?;
        Way::Plain.sync(self.pages.file.get_ref())?;
        self.pages.unsynced = 0;
        Ok(())
    }

    /// After the last entry: put at most `keys` more keys into the bloom filter.
    /// Returns how many there were, 0 when all are in it.
    pub fn fill_bloom(&mut self, keys: usize) -> usize {
        let (bloom, filled) = self.bloom.get_or_insert_with(|| {
            let bloom = BloomFilter::new(self.hashes.len(), self.bloom_bits_per_key);
            (bloom, 0)
        });
        let some = &self.hashes[*filled..];
        let some = &some[..some.len().min(keys)];
        for &hash in some {
            bloom.insert_hash(hash);
        }
        *filled += some.len();
        some.len()
    }

    /// Write the last page.
    pub fn finish(mut self) -> Result<WriteResult> {
        self.fill_bloom(usize::MAX);
        let (bloom, _) = self.bloom.expect("made by fill_bloom");
        self.pages.finish(bloom)
    }
}

/// Fills pages with entries and writes each one when it is full.
struct PageWriter {
    file: BufWriter<File>,
    page_size: usize,
    fence: FenceIndex,
    /// The page that is being filled, and the size of its entries.
    page_entries: Vec<(Key, Option<Value>)>,
    page_data_size: usize,
    page_offset: u64,
    entry_count: usize,
    /// The bytes written since the last sync.
    unsynced: usize,
    /// Of every byte written so far.
    crc: crc32fast::Hasher,
}

impl PageWriter {
    fn create(path: &Path, page_size: usize) -> Result<Self> {
        Ok(PageWriter {
            file: BufWriter::new(File::create(path)?),
            page_size,
            fence: FenceIndex::new(),
            page_entries: Vec::new(),
            page_data_size: 0,
            page_offset: 0,
            entry_count: 0,
            unsynced: 0,
            crc: crc32fast::Hasher::new(),
        })
    }

    fn push(&mut self, key: Key, value: Option<Value>) -> Result<()> {
        let entry_size = Page::entry_size(&key, &value);
        let data_capacity = self.page_size - PAGE_HEADER_SIZE;
        // If adding this entry would exceed the current page, flush first
        if self.page_data_size + entry_size > data_capacity {
            self.flush_page()?;
        }
        self.page_entries.push((key, value));
        self.page_data_size += entry_size;
        self.entry_count += 1;
        Ok(())
    }

    fn flush_page(&mut self) -> Result<()> {
        if self.page_entries.is_empty() {
            return Ok(());
        }
        let page = Page {
            entries: std::mem::take(&mut self.page_entries),
        };
        self.page_data_size = 0;
        self.fence.add(page.entries[0].0.clone(), self.page_offset);
        // Page::encode handles oversized entries by producing a larger page
        let encoded = page.encode(self.page_size)?;
        self.file.write_all(&encoded)?;
        self.crc.update(&encoded);
        crate::timing::moved(encoded.len());
        self.unsynced += encoded.len();
        self.page_offset += encoded.len() as u64;
        Ok(())
    }

    fn finish(mut self, bloom: BloomFilter) -> Result<WriteResult> {
        self.flush_page()?;
        self.file.flush()?;
        Ok(WriteResult {
            // Every page has one entry in the index.
            page_count: self.fence.len(),
            fence: self.fence,
            bloom,
            entry_count: self.entry_count,
            data_crc: self.crc.finalize(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_write_sstable_basic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.data");

        let entries: Vec<(Key, Option<Value>)> = vec![
            (Key::from([1]), Some(Value::from([10]))),
            (Key::from([2]), Some(Value::from([20]))),
            (Key::from([3]), Some(Value::from([30]))),
        ];

        let result = write_sstable(&path, entries.iter().map(|(k, v)| (k, v)), 4096, 10).unwrap();
        assert_eq!(result.entry_count, 3);
        assert_eq!(result.page_count, 1); // Small entries fit in one page
        assert_eq!(result.fence.len(), 1);

        // Verify bloom filter
        assert!(result.bloom.may_contain(&Key::from([1])));
        assert!(result.bloom.may_contain(&Key::from([2])));
        assert!(result.bloom.may_contain(&Key::from([3])));
    }

    #[test]
    fn test_write_sstable_multiple_pages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.data");

        // Create entries large enough to span multiple pages
        let mut entries = Vec::new();
        for i in 0u16..500 {
            let key = Key::from(i.to_be_bytes());
            let value = Value::from(vec![i as u8; 200]);
            entries.push((key, Some(value)));
        }

        let result = write_sstable(&path, entries.iter().map(|(k, v)| (k, v)), 4096, 10).unwrap();
        assert_eq!(result.entry_count, 500);
        assert!(result.page_count > 1);
        assert_eq!(result.fence.len(), result.page_count);
    }

    #[test]
    fn test_write_sstable_with_tombstones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.data");

        let entries: Vec<(Key, Option<Value>)> = vec![
            (Key::from([1]), Some(Value::from([10]))),
            (Key::from([2]), None), // tombstone
            (Key::from([3]), Some(Value::from([30]))),
        ];

        let result = write_sstable(&path, entries.iter().map(|(k, v)| (k, v)), 4096, 10).unwrap();
        assert_eq!(result.entry_count, 3);
        // Tombstones ARE in the bloom filter (needed for correct lookup)
        assert!(result.bloom.may_contain(&Key::from([2])));
    }

    #[test]
    fn test_write_sstable_oversized_entry() {
        // Simulate a Cardano UTxO with a large inline datum (~13KB)
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.data");

        let entries: Vec<(Key, Option<Value>)> = vec![
            (Key::from([1]), Some(Value::from(vec![10u8; 100]))),
            (Key::from([2]), Some(Value::from(vec![20u8; 13_300]))), // 13.3KB
            (Key::from([3]), Some(Value::from(vec![30u8; 100]))),
        ];

        // Even with 4096-byte pages, oversized entries should succeed
        let result = write_sstable(&path, entries.iter().map(|(k, v)| (k, v)), 4096, 10).unwrap();
        assert_eq!(result.entry_count, 3);
        assert!(result.bloom.may_contain(&Key::from([2])));
    }

    /// The writer as one loop over entries that are all in memory: what stores
    /// were written with before [`PageWriter`], kept as it was to compare with.
    fn one_loop<'a>(
        path: &Path,
        entries: impl ExactSizeIterator<Item = (&'a Key, &'a Option<Value>)>,
        page_size: usize,
        bloom_bits_per_key: usize,
    ) -> Result<WriteResult> {
        let entry_count = entries.len();
        let mut file = BufWriter::new(File::create(path)?);
        let mut fence = FenceIndex::new();
        let mut bloom = BloomFilter::new(entry_count, bloom_bits_per_key);
        let data_capacity = page_size - PAGE_HEADER_SIZE;

        let mut page_entries: Vec<(Key, Option<Value>)> = Vec::new();
        let mut page_data_size: usize = 0;
        let mut page_offset: u64 = 0;
        let mut page_count: usize = 0;

        for (key, value) in entries {
            let entry_size = Page::entry_size(key, value);

            // If adding this entry would exceed the current page, flush first
            if page_data_size + entry_size > data_capacity && !page_entries.is_empty() {
                // Flush current page (normal size)
                let page = Page {
                    entries: std::mem::take(&mut page_entries),
                };
                fence.add(page.entries[0].0.clone(), page_offset);
                let encoded = page.encode(page_size)?;
                let written_size = encoded.len();
                file.write_all(&encoded)?;
                crate::timing::moved(written_size);
                page_offset += written_size as u64;
                page_count += 1;
                page_data_size = 0;
            }

            // Add ALL keys to bloom filter (including tombstones) so that
            // lookups for deleted keys correctly find the tombstone entry.
            bloom.insert(key);

            page_entries.push((key.clone(), value.clone()));
            page_data_size += entry_size;
        }

        // Flush final page
        if !page_entries.is_empty() {
            let page = Page {
                entries: std::mem::take(&mut page_entries),
            };
            fence.add(page.entries[0].0.clone(), page_offset);
            // Page::encode handles oversized entries by producing a larger page
            let encoded = page.encode(page_size)?;
            file.write_all(&encoded)?;
            crate::timing::moved(encoded.len());
            page_count += 1;
        }

        file.flush()?;

        Ok(WriteResult {
            fence,
            bloom,
            entry_count,
            page_count,
            data_crc: crc32fast::hash(&std::fs::read(path)?),
        })
    }

    proptest::proptest! {
        /// Both writers write the bytes that the one loop wrote.
        #[test]
        fn the_files_are_those_of_the_one_loop(
            entries in proptest::collection::btree_map(
                proptest::collection::vec(proptest::num::u8::ANY, 0..20),
                proptest::option::of(proptest::collection::vec(proptest::num::u8::ANY, 0..700)),
                0..80,
            ),
            spare in 0..10usize,
        ) {
            let dir = tempfile::tempdir().unwrap();
            let entries: Vec<(Key, Option<Value>)> = entries
                .into_iter()
                .map(|(k, v)| (Key::new(k), v.map(Value::new)))
                .collect();
            let all = |name: &str, result: WriteResult| {
                (
                    std::fs::read(dir.path().join(name)).unwrap(),
                    result.bloom.to_bytes(),
                    result.fence.to_bytes().unwrap(),
                    (result.entry_count, result.page_count, result.data_crc),
                )
            };
            let refs = || entries.iter().map(|(k, v)| (k, v));
            let old = one_loop(&dir.path().join("old"), refs(), 256, 10).unwrap();
            let new = write_sstable(&dir.path().join("new"), refs(), 256, 10).unwrap();
            let path = dir.path().join("streamed");
            let mut streamed =
                StreamingWriter::create(&path, entries.len() + spare, 256, 10).unwrap();
            for (i, (key, value)) in entries.iter().cloned().enumerate() {
                streamed.push(key, value).unwrap();
                if i % 7 == spare {
                    streamed.sync_written().unwrap();
                    proptest::prop_assert_eq!(streamed.unsynced(), 0);
                }
            }
            while streamed.fill_bloom(spare + 1) > 0 {}
            let streamed = streamed.finish().unwrap();
            let old = all("old", old);
            proptest::prop_assert_eq!(&all("new", new), &old);
            proptest::prop_assert_eq!(&all("streamed", streamed), &old);
        }
    }
}
