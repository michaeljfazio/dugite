//! SSTable reader: reads and decodes pages from SSTable data files.
//!
//! Supports both normal-size pages and oversized "jumbo" pages. The page
//! header's `data_end` field (u32) tells the reader how much data is in
//! each page. For normal pages, `data_end <= page_size`. For jumbo pages,
//! `data_end > page_size` and the reader reads the additional bytes.

use std::fs::File;
use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::sstable::page::{Page, PAGE_HEADER_SIZE};

/// Reader for an SSTable data file.
///
/// Holds the file open and reads at explicit offsets, so it can be shared
/// between threads, and keeps reading the same run after the file is deleted
/// or its path is replaced.
pub struct SsTableReader {
    path: PathBuf,
    file: File,
    page_size: usize,
}

#[allow(dead_code)]
impl SsTableReader {
    /// Open an SSTable data file for reading.
    pub fn open(path: &Path, page_size: usize) -> Result<Self> {
        Ok(SsTableReader {
            path: path.to_path_buf(),
            file: File::open(path)?,
            page_size,
        })
    }

    /// Read and decode a single page at the given byte offset.
    ///
    /// First reads the header to determine actual page size, then reads
    /// the full page (which may be larger than `page_size` for jumbo pages).
    pub fn read_page(&self, offset: u64) -> Result<Page> {
        // Read at least one page_size worth of data
        let mut buf = vec![0u8; self.page_size];
        read_exact_at(&self.file, &mut buf, offset)?;

        // Peek at the data_end field (u32 LE at offset 2) to check for jumbo pages
        if buf.len() >= PAGE_HEADER_SIZE {
            let data_end = u32::from_le_bytes([buf[2], buf[3], buf[4], buf[5]]) as usize;

            // If data extends beyond initial read, read the rest
            if data_end > buf.len() {
                let additional = data_end - buf.len();
                let mut extra = vec![0u8; additional];
                read_exact_at(&self.file, &mut extra, offset + buf.len() as u64)?;
                buf.extend_from_slice(&extra);
            }
        }

        Page::decode(&buf)
    }

    /// Read and decode a page by page index.
    ///
    /// NOTE: This only works correctly for SSTables where all pages are
    /// the same size (no jumbo pages). Use `read_page` with explicit
    /// offsets from the fence index for mixed-size pages.
    pub fn read_page_by_index(&self, page_index: u32) -> Result<Page> {
        let offset = page_index as u64 * self.page_size as u64;
        self.read_page(offset)
    }

    /// Read all pages from the SSTable file sequentially.
    ///
    /// This holds the whole file in memory: see [`SsTableReader::pages`].
    #[cfg(test)]
    pub fn read_all_pages(&self) -> Result<Vec<Page>> {
        self.pages()?.collect()
    }

    /// The pages of the SSTable file, in order, each read when it is asked for.
    ///
    /// Handles variable-size pages by reading headers to determine each
    /// page's actual size.
    pub fn pages(&self) -> Result<Pages<'_>> {
        Ok(Pages {
            reader: self,
            at: self.start()?,
        })
    }

    /// Before the first page of the file: for a reader of the pages that cannot
    /// borrow this.
    pub fn start(&self) -> Result<PagePosition> {
        Ok(PagePosition {
            file_len: self.file.metadata()?.len(),
            offset: 0,
            crc: None,
        })
    }

    /// As [`SsTableReader::pages`], with the CRC32 of the whole file, padding
    /// included, once the last page is read ([`Pages::file_crc`]).
    pub fn pages_with_crc(&self) -> Result<Pages<'_>> {
        let mut pages = self.pages()?;
        pages.at.crc = Some(crc32fast::Hasher::new());
        Ok(pages)
    }

    /// Record another path of the file this reader has open.
    pub fn set_path(&mut self, path: PathBuf) {
        self.path = path;
    }

    /// Get the path to the data file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// See [`SsTableReader::pages`].
pub struct Pages<'a> {
    reader: &'a SsTableReader,
    at: PagePosition,
}

impl Pages<'_> {
    /// The CRC32 of the file. Only right after the last page.
    pub fn file_crc(self) -> u32 {
        self.at.crc.map_or(0, crc32fast::Hasher::finalize)
    }
}

/// How far the pages of a file have been read.
pub struct PagePosition {
    file_len: u64,
    /// Where the next page starts.
    offset: u64,
    /// Of every byte before `offset`, where it is asked for.
    crc: Option<crc32fast::Hasher>,
}

impl PagePosition {
    /// Add the bytes from `from` to `to`, which hold no entries, to the CRC.
    fn add_padding(&mut self, reader: &SsTableReader, mut from: u64, to: u64) -> Result<()> {
        let Some(crc) = self.crc.as_mut() else {
            return Ok(());
        };
        let mut buf = vec![0u8; reader.page_size];
        while from < to {
            let n = (to - from).min(buf.len() as u64) as usize;
            read_exact_at(&reader.file, &mut buf[..n], from)?;
            crc.update(&buf[..n]);
            from += n as u64;
        }
        Ok(())
    }

    /// Read the next page of `reader`, which is the one this is a position of.
    pub fn read_next(&mut self, reader: &SsTableReader) -> Result<Option<Page>> {
        let SsTableReader {
            file, page_size, ..
        } = reader;
        if self.offset >= self.file_len {
            return Ok(None);
        }
        // Read minimum page_size
        let remaining = (self.file_len - self.offset) as usize;
        let mut buf = vec![0u8; remaining.min(*page_size)];
        read_exact_at(file, &mut buf, self.offset)?;

        if buf.len() < PAGE_HEADER_SIZE {
            if let Some(crc) = self.crc.as_mut() {
                crc.update(&buf);
            }
            return Ok(None); // Not enough data for a page header
        }

        // Check data_end for jumbo page detection
        let data_end = u32::from_le_bytes([buf[2], buf[3], buf[4], buf[5]]) as usize;

        if data_end > buf.len() {
            // Jumbo page — read additional data
            let mut extra = vec![0u8; data_end - buf.len()];
            read_exact_at(file, &mut extra, self.offset + buf.len() as u64)?;
            buf.extend_from_slice(&extra);
        }

        let page = Page::decode(&buf)?;
        crate::timing::moved(buf.len());

        // Advance to next page boundary (rounded up to page_size alignment)
        let actual_size = buf.len().max(*page_size);
        let read_to = self.offset + buf.len() as u64;
        self.offset += (actual_size.div_ceil(*page_size) * page_size) as u64;
        if let Some(crc) = self.crc.as_mut() {
            crc.update(&buf);
            self.add_padding(reader, read_to, self.offset.min(self.file_len))?;
        }
        Ok(Some(page))
    }
}

impl Iterator for Pages<'_> {
    type Item = Result<Page>;

    fn next(&mut self) -> Option<Self::Item> {
        self.at.read_next(self.reader).transpose()
    }
}

/// Fill `buf` from `file` at `offset`, without using the file's own position.
#[cfg(unix)]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

/// See the unix version.
#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        let n = std::os::windows::fs::FileExt::seek_read(file, buf, offset)?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::Key;
    use crate::sstable::writer::write_sstable;
    use crate::value::Value;

    #[test]
    fn test_read_page() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.data");

        let entries: Vec<(Key, Option<Value>)> = vec![
            (Key::from([1, 2, 3]), Some(Value::from([10, 20]))),
            (Key::from([4, 5, 6]), Some(Value::from([30, 40]))),
        ];

        let result = write_sstable(&path, entries.iter().map(|(k, v)| (k, v)), 4096, 10).unwrap();
        assert_eq!(result.page_count, 1);

        let reader = SsTableReader::open(&path, 4096).unwrap();
        let page = reader.read_page(0).unwrap();
        assert_eq!(page.entries.len(), 2);
        assert_eq!(page.entries[0].0.as_ref(), &[1, 2, 3]);
    }

    #[test]
    fn test_read_all_pages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.data");

        // Create enough entries to span multiple pages
        let mut entries = Vec::new();
        for i in 0u16..500 {
            let key = Key::from(i.to_be_bytes());
            let value = Value::from(vec![i as u8; 200]);
            entries.push((key, Some(value)));
        }

        let result = write_sstable(&path, entries.iter().map(|(k, v)| (k, v)), 4096, 10).unwrap();
        assert!(result.page_count > 1);

        let reader = SsTableReader::open(&path, 4096).unwrap();
        let pages = reader.read_all_pages().unwrap();
        assert_eq!(pages.len(), result.page_count);

        // Verify total entries across all pages
        let total: usize = pages.iter().map(|p| p.entries.len()).sum();
        assert_eq!(total, 500);
    }

    #[test]
    fn test_read_oversized_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.data");

        // Write an SSTable with a mix of normal and oversized entries
        let entries: Vec<(Key, Option<Value>)> = vec![
            (Key::from([1]), Some(Value::from(vec![10u8; 100]))),
            (Key::from([2]), Some(Value::from(vec![20u8; 10_000]))), // 10KB jumbo
            (Key::from([3]), Some(Value::from(vec![30u8; 100]))),
        ];

        write_sstable(&path, entries.iter().map(|(k, v)| (k, v)), 4096, 10).unwrap();

        let reader = SsTableReader::open(&path, 4096).unwrap();
        let pages = reader.read_all_pages().unwrap();

        // Verify all entries are recoverable
        let total: usize = pages.iter().map(|p| p.entries.len()).sum();
        assert_eq!(total, 3);

        // Find the page with the large entry
        let large_entry = pages
            .iter()
            .flat_map(|p| p.entries.iter())
            .find(|(k, _)| k.as_ref() == [2])
            .unwrap();
        assert_eq!(large_entry.1.as_ref().unwrap().len(), 10_000);
    }
}
