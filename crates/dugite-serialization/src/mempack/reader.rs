//! The entries of a tables file, read piece by piece.
//!
//! The file of mainnet is about 2 GB. It is read in pieces rather than mapped: a mapped file
//! that is cut short while it is read ends the process with SIGBUS, a read is an error.

use super::{
    tvar_body_offset, txout, EntryDecoder, MemPackTxIn, SerializationError, TxIxEndianness,
};
use crate::haskell_snapshot::cbor_utils::byte_string_len;
use std::io::{Error, ErrorKind, Read};

/// How much is read at once.
pub const READ_SIZE: usize = 1024 * 1024;
/// The longest header of a CBOR item.
const MAX_HEADER: usize = 9;

#[derive(Debug, thiserror::Error)]
pub enum TvarReadError {
    /// The file could not be read, or has become shorter than it was.
    #[error("reading the tables file: {0}")]
    Read(#[source] Error),
    #[error(transparent)]
    Entry(#[from] SerializationError),
}

/// The same entries and decoding errors as [`super::TvarIterator`] gives for the whole file,
/// with no more of it in memory than [`READ_SIZE`] and one entry.
pub struct TvarReader<R> {
    input: R,
    /// The bytes of the file that are not in `buffer` yet.
    unread: u64,
    buffer: Vec<u8>,
    /// Where in `buffer` the next entry starts.
    at: usize,
    entries: EntryDecoder,
    /// [`READ_SIZE`], except in tests.
    read_size: usize,
}

impl<R: Read> TvarReader<R> {
    /// For a file of `len` bytes. An `input` that ends before that is an error of reading.
    pub fn new(input: R, len: u64, endianness: TxIxEndianness) -> Result<Self, TvarReadError> {
        Self::with_read_size(input, len, endianness, READ_SIZE)
    }

    /// Read the values with this layout of the native assets.
    pub fn with_layout(mut self, layout: super::compact::MultiAssetLayout) -> Self {
        self.entries.layout = layout;
        self
    }

    fn with_read_size(
        mut input: R,
        len: u64,
        endianness: TxIxEndianness,
        read_size: usize,
    ) -> Result<Self, TvarReadError> {
        let mut unread = len;
        let mut buffer = Vec::new();
        // The headers of the array and the map.
        let want = 2 * MAX_HEADER;
        fill(&mut input, &mut unread, &mut buffer, want, read_size)?;
        let body = tvar_body_offset(&buffer)?;
        Ok(TvarReader {
            input,
            unread,
            at: body.offset,
            entries: EntryDecoder::new(&body, endianness),
            buffer,
            read_size,
        })
    }

    /// Have `want` bytes from the next entry on in the buffer, or all that are left.
    fn need(&mut self, want: usize) -> Result<(), TvarReadError> {
        if self.buffer.len() - self.at < want && self.unread > 0 {
            self.buffer.drain(..self.at);
            self.at = 0;
            fill(
                &mut self.input,
                &mut self.unread,
                &mut self.buffer,
                want,
                self.read_size,
            )?;
        }
        Ok(())
    }

    /// Have the next entry in the buffer: two byte strings, the key and the value. Where there
    /// is something else, the decoder says what is wrong with it.
    fn need_entry(&mut self) -> Result<(), TvarReadError> {
        let mut end = 0usize;
        for _ in 0..2 {
            self.need(end.saturating_add(MAX_HEADER))?;
            let rest = self.buffer[self.at..].get(end..).unwrap_or_default();
            let Some(len) = byte_string_len(rest) else {
                return Ok(());
            };
            end = end.saturating_add(len);
        }
        self.need(end)
    }
}

/// Read on, at least `read_size` bytes, until `buffer` has `want` bytes, or the `unread` ones
/// are all in it.
fn fill(
    input: &mut impl Read,
    unread: &mut u64,
    buffer: &mut Vec<u8>,
    want: usize,
    read_size: usize,
) -> Result<(), TvarReadError> {
    let start = buffer.len();
    let more = want.saturating_sub(start).max(read_size) as u64;
    let more = more.min(*unread);
    buffer.resize(start + more as usize, 0);
    input.read_exact(&mut buffer[start..]).map_err(|e| {
        TvarReadError::Read(if e.kind() == ErrorKind::UnexpectedEof {
            Error::new(e.kind(), "it has become shorter while it was read")
        } else {
            e
        })
    })?;
    *unread -= more;
    Ok(())
}

impl<R: Read> Iterator for TvarReader<R> {
    type Item = Result<(MemPackTxIn, txout::MemPackTxOut), TvarReadError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.entries.finished {
            return None;
        }
        if let Err(e) = self.need_entry() {
            self.entries.finished = true;
            return Some(Err(e));
        }
        let entry = self.entries.next(&self.buffer[self.at..])?;
        Some(match entry {
            Ok((txin, txout, consumed)) => {
                self.at += consumed;
                Ok((txin, txout))
            }
            Err(e) => Err(e.into()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::TvarIterator;
    use super::*;

    const HEAD: &[u8] = include_bytes!("../../test_fixtures/preview_tvar_head_64k.bin");

    /// What each reads: the entries, and the text of the error that ends them.
    fn whole(data: &[u8]) -> Vec<String> {
        match TvarIterator::new_with_endianness(data, TxIxEndianness::Little) {
            Ok(entries) => entries.map(|e| said(e.map_err(Into::into))).collect(),
            Err(e) => vec![e.to_string()],
        }
    }
    fn in_pieces(data: &[u8]) -> Vec<String> {
        in_pieces_of(READ_SIZE, data)
    }
    fn in_pieces_of(size: usize, data: &[u8]) -> Vec<String> {
        let endianness = TxIxEndianness::Little;
        match TvarReader::with_read_size(data, data.len() as u64, endianness, size) {
            Ok(entries) => entries.map(said).collect(),
            Err(e) => vec![e.to_string()],
        }
    }
    fn said(entry: Result<(MemPackTxIn, txout::MemPackTxOut), TvarReadError>) -> String {
        match entry {
            Ok(entry) => format!("{entry:?}"),
            Err(e) => e.to_string(),
        }
    }

    /// The file's head as often as it takes to be longer than a few reads, with an end.
    fn long() -> Vec<u8> {
        let mut entries = TvarIterator::new_with_endianness(HEAD, TxIxEndianness::Little).unwrap();
        let start = entries.offset();
        let count = entries.by_ref().take_while(|e| e.is_ok()).count();
        assert!(count > 100, "{count}");
        // The recording stops inside an entry.
        let body = &HEAD[start..entries.offset()];
        let mut data = HEAD[..start].to_vec();
        while data.len() < 3 * READ_SIZE + READ_SIZE / 2 {
            data.extend_from_slice(body);
        }
        data.push(0xff);
        data
    }

    /// The few ends of the real pieces are all inside a key. Those of the short ones are inside
    /// values too.
    #[test]
    fn a_file_read_in_pieces_has_the_entries_of_the_whole() {
        let data = long();
        let entries = whole(&data);
        assert!(entries.len() > 10_000, "{}", entries.len());
        for size in [1, 7, 64, READ_SIZE] {
            assert!(entries == in_pieces_of(size, &data), "pieces of {size}");
        }
    }

    /// Cut at any byte, or with any byte of an entry changed, a file gives the same entries
    /// and the same error either way, wherever the pieces end.
    #[test]
    fn a_damaged_file_gives_the_same_error_either_way() {
        const PIECES: [usize; 5] = [1, 7, 16, 64, READ_SIZE];
        let data = &HEAD[..1200];
        let same = |data: &[u8], what: &dyn Fn() -> String| {
            let whole = whole(data);
            for size in PIECES {
                assert_eq!(in_pieces_of(size, data), whole, "{size}: {}", what());
            }
        };
        for cut in 0..data.len() {
            same(&data[..cut], &|| format!("cut at {cut}"));
        }
        for at in 0..data.len() {
            for byte in [0x00, 0x5b, 0x5f, 0xff, data[at] ^ 1] {
                let mut data = data.to_vec();
                data[at] = byte;
                same(&data, &|| format!("{byte:#x} at {at}"));
            }
        }
    }

    /// The same with the damage where the first real piece ends, with entries before it.
    #[test]
    fn a_file_damaged_at_the_end_of_a_piece_gives_the_same_error() {
        let data = &long()[..READ_SIZE + 1200];
        for at in (READ_SIZE - 40..READ_SIZE + 40)
            .step_by(8)
            .chain([READ_SIZE - 1])
        {
            let cut = &data[..at];
            let entries = whole(cut);
            assert!(entries.len() > 1000, "control: {}", entries.len());
            assert!(in_pieces(cut) == entries, "cut at {at}");
            let mut changed = data.to_vec();
            changed[at..at + 40].fill(0xff);
            assert!(in_pieces(&changed) == whole(&changed), "changed at {at}");
        }
    }

    /// No more than a read and an entry is held, though entries lie across the reads.
    #[test]
    fn the_buffer_does_not_grow_with_the_file() {
        let data = long();
        let mut reader = TvarReader::new(&data[..], data.len() as u64, TxIxEndianness::Little)
            .expect("the headers");
        let mut most = 0;
        while let Some(entry) = reader.next() {
            entry.expect("an entry");
            most = most.max(reader.buffer.len());
        }
        assert_eq!(reader.unread, 0);
        assert!(
            (READ_SIZE..READ_SIZE + 64 * 1024).contains(&most),
            "{most} bytes of {}",
            data.len()
        );
    }

    /// The file is cut short after its length was taken.
    #[test]
    fn a_file_that_becomes_shorter_is_an_error_of_reading() {
        let data = long();
        let cut = 2 * READ_SIZE + 5;
        let entries: Vec<_> =
            TvarReader::new(&data[..cut], data.len() as u64, TxIxEndianness::Little)
                .unwrap()
                .collect();
        let (last, before) = entries.split_last().unwrap();
        assert!(before.len() > 1000 && before.iter().all(|e| e.is_ok()));
        assert!(
            matches!(last, Err(TvarReadError::Read(e)) if e.kind() == ErrorKind::UnexpectedEof),
            "{last:?}"
        );
    }
}
