//! The checksums file of a run: a CRC32 over each of its other files, whole.
//!
//! The CRC of a page covers its entries only. Without this file a damaged bloom
//! filter or index, or a damaged page header, answers "not found" for a key that
//! is there. As in Haskell's lsm-tree 1.1.1.0 (`Run.hs` `openFromDisk`) it is
//! compared at every open, and a run without it does not open.

use std::path::Path;

use crate::error::{Error, Result};

/// The CRC32 of the data, bloom filter and index file of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunChecksums {
    pub data: u32,
    pub bloom: u32,
    pub index: u32,
}

impl RunChecksums {
    /// One line for each file, in a fixed order.
    pub fn to_text(self) -> String {
        format!(
            "CRC32 (data) = {:08x}\nCRC32 (bloom) = {:08x}\nCRC32 (index) = {:08x}\n",
            self.data, self.bloom, self.index
        )
    }

    /// Only exactly what [`Self::to_text`] writes is read.
    pub fn from_text(bytes: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(bytes).ok()?;
        let mut lines = text.lines();
        let mut next = |name: &str| {
            let hex = lines.next()?.strip_prefix(&format!("CRC32 ({name}) = "))?;
            u32::from_str_radix(hex, 16).ok()
        };
        let read = RunChecksums {
            data: next("data")?,
            bloom: next("bloom")?,
            index: next("index")?,
        };
        (read.to_text().as_bytes() == bytes).then_some(read)
    }

    /// Read the file at `path`. One that is missing or not well formed is damage;
    /// any other failed read is not known to be.
    pub fn read(path: &Path) -> Result<Self> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(damaged(path, "the checksums file is missing"));
            }
            Err(e) => return Err(e.into()),
        };
        Self::from_text(&bytes).ok_or_else(|| damaged(path, "not a checksums file"))
    }
}

/// [`Error::FileDamaged`] unless `found` is `expected`.
pub fn check(path: &Path, expected: u32, found: u32) -> Result<()> {
    if expected == found {
        return Ok(());
    }
    Err(damaged(
        path,
        &format!("checksum mismatch: expected {expected:#010x}, found {found:#010x}"),
    ))
}

pub fn damaged(path: &Path, what: &str) -> Error {
    Error::FileDamaged {
        path: path.to_path_buf(),
        what: what.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No change of one bit, no cut and no addition reads as the same checksums.
    #[test]
    fn a_changed_checksums_file_is_never_read_as_the_same() {
        let sums = RunChecksums {
            data: 0x0000_00ab,
            bloom: 0xdead_beef,
            index: 0,
        };
        let text = sums.to_text().into_bytes();
        assert_eq!(RunChecksums::from_text(&text), Some(sums));
        for at in 0..text.len() {
            for bit in 0..8 {
                let mut bad = text.clone();
                bad[at] ^= 1 << bit;
                assert_ne!(RunChecksums::from_text(&bad), Some(sums), "{at}/{bit}");
            }
            assert_eq!(RunChecksums::from_text(&text[..at]), None, "cut at {at}");
        }
        let longer = [&text[..], b"\n"].concat();
        assert_eq!(RunChecksums::from_text(&longer), None);
    }
}
