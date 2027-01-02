//! Validation of every ImmutableDB chunk at startup.
//!
//! After a stop without the clean marker (a crash, a power cut, a storage
//! failure) the next start checks every stored block and cuts the chain at the
//! first damaged one; the node then fetches the rest from its peers again.
//! cardano-node does the same: `Node.hs` L516-522 picks `ensureValidateAll`
//! without the marker, and `validateAllChunks` (`ImmutableDB/Impl/Validation.hs`,
//! ouroboros-consensus 5.5.0.0) truncates "all blocks after a gap in blocks (due
//! to a missing blocks or invalid block(s))".
//!
//! # Damage and errors are different things
//!
//! A cut deletes stored chain, so only what was READ can cause one. Haskell
//! keeps the two apart by type: the parser returns `ChunkFileError` as a value
//! and the caller truncates, while every `FsError` of the file system is an
//! exception that ends the start (`wrapFsError` around `validateAndReopen`).
//! Here, [`validate`] writes nothing and returns `Err` for every I/O error, and
//! only a complete [`Validation`] can be [applied](Validation::apply). So a
//! missing file descriptor, a permission or a bad sector leaves every file as it
//! was.
//!
//! # What proves a block
//!
//! - The CRC32 of the secondary index matches: the bytes are the ones written.
//! - Without a match, the index may be what is damaged. Haskell then runs
//!   `checkIntegrity` on the block (KES signature and body hash). dugite asks for
//!   the body check and, in place of the KES signature, that the header hash is
//!   the one the index or the next block names. A block that neither names is
//!   cut, although Haskell may keep it: the last one of the chain, or the last one
//!   before a gap, if its index entry is lost.
//! - Each block's `prev_hash` is the hash of the block before it, across chunks.
//!
//! # What is refused, not cut
//!
//! If nothing could be kept although blocks are there, a wrong directory or a wrong
//! configuration is likelier than damage. So a missing or emptied first chunk, and
//! a first block that does not follow this network's genesis, end the start and
//! change nothing. So do linked blocks whose slots do not increase, as in Haskell
//! (`reconstructPrimaryIndex`, "blocks have non-increasing slot numbers"): no
//! damage makes these.
//!
//! An intact block of an era that this program does not support
//! ([`dugite_serialization::supported`]) ends the start too. Such a block is told by its CRC32
//! and its first fields, since its header can neither be decoded nor hashed. What comes first
//! in the chain decides. Damage before that block, a missing block included, is cut as always:
//! no version of the program could use what is behind it. Damage after it is left to a version
//! that supports the era.
//!
//! The chunk files are the source of truth: a damaged or missing index is
//! written again from them, as in `validateChunk`. That includes the primary index,
//! which only cardano-node reads.

use crate::immutable_db::{
    extract_header_bounds, remove_clean_marker, ImmutableDB, ImmutableDBError, SecondaryEntry,
    SECONDARY_ENTRY_SIZE,
};
use dugite_primitives::block::Block;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash32};
use dugite_primitives::leios::LeiosPoint;
use dugite_serialization::haskell_snapshot::cbor_utils::skip_cbor_value;

use crate::leios_db::{EbStoreError, InHeader};
use dugite_serialization::supported::{block_after_era, newest_era_tag, UnsupportedBlock};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

/// Whether a block's body is the one its header commits to. Haskell's
/// `checkIntegrity`, which the ChainDB is given too.
pub type BodyCheck = fn(&Block, &[u8]) -> bool;

/// `blockMatchesHeader` for a Shelley-based block. A Byron body needs the ledger's
/// proof check, which the node passes in; without it such a body is not proven.
pub fn shelley_body_check(block: &Block, cbor: &[u8]) -> bool {
    block.era.is_shelley_based() && dugite_consensus::block_matches_header(block, cbor).is_ok()
}

/// How often the progress is logged.
const PROGRESS_EVERY: Duration = Duration::from_secs(10);

/// No block of any era is larger: Byron's limit was 2,000,000 bytes, and no later
/// one came near it.
const MAX_BLOCK_SIZE: usize = 2 << 20;

/// Chunks read at the same time. Each is held in memory (up to about 100 MB on
/// mainnet).
const MAX_READERS: usize = 4;

#[cfg(test)]
thread_local! {
    /// Test hook: reading this file fails with this error number.
    pub(crate) static FAIL_READ: std::cell::RefCell<Option<(PathBuf, i32)>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// Test hook: after this many changes to the files, the next one fails with
    /// this error number, as on a full disk, and as if the process were killed there.
    pub(crate) static FAIL_CHANGE: std::cell::RefCell<Option<(usize, i32)>> =
        const { std::cell::RefCell::new(None) };
}

/// Called before each change to the files.
pub(crate) fn change() -> io::Result<()> {
    #[cfg(test)]
    return FAIL_CHANGE.with(|f| match &mut *f.borrow_mut() {
        Some((0, code)) => Err(io::Error::from_raw_os_error(*code)),
        Some((left, _)) => {
            *left -= 1;
            Ok(())
        }
        None => Ok(()),
    });
    #[cfg(not(test))]
    Ok(())
}

/// A file's bytes; `None`: there is no such file. Every other error is one.
pub(crate) fn read_file(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn chunk_file(dir: &Path, chunk: u64, extension: &str) -> PathBuf {
    dir.join(format!("{chunk:05}.{extension}"))
}

/// The numbers of the chunk files in `dir`, in order.
pub(crate) fn chunk_numbers(dir: &Path) -> io::Result<Vec<u64>> {
    let mut numbers = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name();
        if let Some(number) = name
            .to_string_lossy()
            .strip_suffix(".chunk")
            .and_then(|n| n.parse::<u64>().ok())
        {
            numbers.push(number);
        }
    }
    numbers.sort_unstable();
    Ok(numbers)
}

/// What a block's header says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HeaderFacts {
    hash: Hash32,
    /// `None`: the block follows genesis.
    prev: Option<Hash32>,
    slot: u64,
    is_ebb: bool,
    leios: InHeader,
}

impl HeaderFacts {
    /// An EBB has the slot of the block after it.
    fn is_after(&self, before: &Self) -> bool {
        self.slot > before.slot || (self.slot == before.slot && before.is_ebb && !self.is_ebb)
    }
}

/// Read [`HeaderFacts`] without decoding the block. `None`: this is not a block
/// in the usual encoding.
fn read_header(cbor: &[u8], byron_epoch_length: u64) -> Option<HeaderFacts> {
    let mut d = minicbor::Decoder::new(cbor);
    if d.array().ok()? != Some(2) {
        return None;
    }
    let era = d.u64().ok()?;
    let (start, end) = dugite_serialization::block_header_span(cbor)?;
    let header = cbor.get(start..end)?;
    let mut d = minicbor::Decoder::new(header);
    if era <= 1 {
        // The hash of a Byron header is over `[tag, header]`.
        let mut tagged = Vec::with_capacity(header.len() + 2);
        tagged.extend_from_slice(&[0x82, era as u8]);
        tagged.extend_from_slice(header);
        if d.array().ok()? != Some(5) {
            return None;
        }
        d.u32().ok()?;
        let prev = Hash32::from_bytes(d.bytes().ok()?.try_into().ok()?);
        d.skip().ok()?;
        d.array().ok()?;
        let slot = if era == 0 {
            d.u64().ok()?.checked_mul(byron_epoch_length)?
        } else {
            d.array().ok()?;
            let epoch = d.u64().ok()?;
            let slot = d.u64().ok()?;
            epoch.checked_mul(byron_epoch_length)?.checked_add(slot)?
        };
        return Some(HeaderFacts {
            hash: blake2b_256(&tagged),
            prev: Some(prev),
            slot,
            is_ebb: era == 0,
            leios: InHeader::default(),
        });
    }
    d.array().ok()?;
    d.array().ok()?;
    d.u64().ok()?;
    let slot = d.u64().ok()?;
    let prev = if d.datatype().ok()? == minicbor::data::Type::Null {
        None
    } else {
        Some(Hash32::from_bytes(d.bytes().ok()?.try_into().ok()?))
    };
    Some(HeaderFacts {
        hash: match era {
            // Not the hash of the header's CBOR.
            8 => dugite_serialization::header_hash(Era::Dijkstra, header)?,
            _ => blake2b_256(header),
        },
        prev,
        slot,
        is_ebb: false,
        leios: InHeader::of(cbor).unwrap_or_default(),
    })
}

/// The first thing wrong in a chunk.
#[derive(Debug, Clone)]
struct Damage {
    chunk: u64,
    /// The slot of the block, if it could still be told.
    slot: Option<u64>,
    reason: String,
    /// See [`Cut::without_endorser_block`].
    without_endorser_block: bool,
}

/// An intact block that this program does not support.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("chunk {chunk:05} of the ImmutableDB holds, at slot {slot}, {block}")]
pub struct Unsupported {
    pub chunk: u64,
    pub slot: u64,
    pub block: UnsupportedBlock,
}

/// One chunk, read on its own: how it follows the chunk before is checked after.
struct ReadChunk {
    chunk: u64,
    /// The blocks that are proven, from the start of the chunk.
    entries: Vec<SecondaryEntry>,
    /// Where the last of them ends.
    data_end: u64,
    /// What the headers of the first and the last of them say, if they could be
    /// decoded.
    first: Option<HeaderFacts>,
    last: Option<HeaderFacts>,
    /// The chunk's data goes on after `data_end`, and what is there is damaged.
    damage: Option<Damage>,
    /// The block at `data_end` is intact and not supported. Nothing after it was read.
    unsupported: Option<Unsupported>,
    /// The damage is what one append leaves that did not finish: at most one block,
    /// which the index does not have.
    unfinished_write: bool,
    /// The index on disk is not the index of `entries`.
    index_differs: bool,
    /// Blocks in the index on disk.
    indexed: u64,
    /// Blocks whose bytes are intact but that could not be decoded.
    undecoded: u64,
    bytes: u64,
}

/// Whether an endorser block is among the final ones.
pub type IsFinal<'a> = &'a (dyn Fn(LeiosPoint) -> Result<bool, EbStoreError> + Sync);

struct Reader<'a> {
    dir: &'a Path,
    numbers: &'a [u64],
    chunk_size: u64,
    body_check: BodyCheck,
    /// Taken before the reading threads start.
    newest_era_tag: u64,
    /// `None`: the endorser blocks that the blocks certify are not looked for.
    is_final: Option<IsFinal<'a>>,
    #[cfg(test)]
    fail_read: Option<(PathBuf, i32)>,
}

impl Reader<'_> {
    /// Whether the endorser block that `block` certifies, if any, is there: the one that `parent`
    /// announces (`certifiesPromotedEb`, ouroboros-consensus 12.0.1 `ChainDB/Impl/Leios.hs`).
    fn has_what_it_certifies(
        &self,
        parent: Option<&HeaderFacts>,
        block: &HeaderFacts,
    ) -> Result<bool, ImmutableDBError> {
        let Some(is_final) = self.is_final.filter(|_| block.leios.certifies) else {
            return Ok(true);
        };
        match parent.and_then(|parent| parent.leios.announces) {
            Some(point) => {
                is_final(point).map_err(|e| ImmutableDBError::Io(io::Error::other(e.to_string())))
            }
            None => Ok(false),
        }
    }

    fn read(&self, path: &Path, chunk: u64) -> Result<Option<Vec<u8>>, ImmutableDBError> {
        #[cfg(test)]
        let found = match &self.fail_read {
            Some((failing, code)) if failing == path => Err(io::Error::from_raw_os_error(*code)),
            _ => read_file(path),
        };
        #[cfg(not(test))]
        let found = read_file(path);
        found.map_err(|source| ImmutableDBError::CannotCheck {
            chunk,
            file: path.display().to_string(),
            source,
        })
    }

    /// The data of a chunk that is in the directory: its absence is no damage but
    /// somebody else changing the database.
    fn chunk_data(&self, chunk: u64) -> Result<Vec<u8>, ImmutableDBError> {
        let path = chunk_file(self.dir, chunk, "chunk");
        self.read(&path, chunk)?
            .ok_or_else(|| ImmutableDBError::CannotCheck {
                chunk,
                file: path.display().to_string(),
                source: io::Error::new(io::ErrorKind::NotFound, "the file disappeared"),
            })
    }

    /// `prev_hash` of the first block after chunk `chunk`.
    fn first_prev_after(&self, chunk: u64) -> Result<Option<Hash32>, ImmutableDBError> {
        for &next in self.numbers.iter().filter(|&&n| n > chunk) {
            let data = self.chunk_data(next)?;
            if !data.is_empty() {
                return Ok(self.prev_hash_at(&data, 0));
            }
        }
        Ok(None)
    }

    fn prev_hash_at(&self, data: &[u8], at: usize) -> Option<Hash32> {
        let rest = data.get(at..)?;
        let len = skip_cbor_value(rest).ok()?;
        read_header(rest.get(..len)?, self.chunk_size)?.prev
    }

    /// Haskell's `validateChunk`, up to what depends on the chunk before.
    fn read_chunk(&self, chunk: u64) -> Result<ReadChunk, ImmutableDBError> {
        let data = self.chunk_data(chunk)?;
        let index = self.read(&chunk_file(self.dir, chunk, "secondary"), chunk)?;
        let has_index = index.is_some();
        let index = index.unwrap_or_default();
        let raw: Vec<&[u8]> = index.chunks_exact(SECONDARY_ENTRY_SIZE).collect();
        let offset_of = |i: usize| {
            raw.get(i)
                .map(|e| u64::from_be_bytes(e[..8].try_into().expect("8 bytes")))
        };
        // Used only once the index and the data have gone apart.
        let mut by_offset: Option<HashMap<u64, usize>> = None;

        let mut out = ReadChunk {
            chunk,
            entries: Vec::with_capacity(raw.len()),
            data_end: 0,
            first: None,
            last: None,
            damage: None,
            unsupported: None,
            unfinished_write: false,
            index_differs: index.len() % SECONDARY_ENTRY_SIZE != 0,
            indexed: raw.len() as u64,
            undecoded: 0,
            bytes: data.len() as u64,
        };
        let mut prev_hash: Option<Hash32> = None;
        let mut pos = 0usize;
        while pos < data.len() {
            let i = if offset_of(out.entries.len()) == Some(pos as u64) {
                Some(out.entries.len())
            } else {
                by_offset
                    .get_or_insert_with(|| {
                        (0..raw.len())
                            .filter_map(|i| Some((offset_of(i)?, i)))
                            .collect()
                    })
                    .get(&(pos as u64))
                    .copied()
            };
            let entry = i.map(|i| raw[i]);
            let crc = entry.map(|e| u32::from_be_bytes(e[12..16].try_into().expect("4 bytes")));
            let intact = |end: usize| {
                data.get(pos..end)
                    .is_some_and(|b| !b.is_empty() && crc == Some(crc32fast::hash(b)))
            };

            // Where the block ends: at the next entry's offset, or where its CBOR does.
            let indexed_end = i.map(|i| {
                offset_of(i + 1)
                    .and_then(|o| usize::try_from(o).ok())
                    .unwrap_or(data.len())
            });
            let by_index = indexed_end.filter(|&end| end > pos && intact(end));
            let end = by_index.or_else(|| {
                skip_cbor_value(&data[pos..])
                    .ok()
                    .filter(|&len| len > 0)
                    .map(|len| pos + len)
            });
            let slot_in_index =
                entry.map(|e| u64::from_be_bytes(e[48..56].try_into().expect("8 bytes")));
            let damaged = |slot: Option<u64>, reason: String| {
                Some(Damage {
                    chunk,
                    slot: slot.or(slot_in_index),
                    reason: format!("the block at byte {pos} {reason}"),
                    without_endorser_block: false,
                })
            };
            let Some(end) = end.filter(|&end| end <= data.len()) else {
                out.damage = damaged(None, "is cut off or is not CBOR".into());
                break;
            };
            let cbor = &data[pos..end];
            let proven_by_crc = by_index.is_some() || intact(end);
            let facts = read_header(cbor, self.chunk_size)
                .or_else(|| self.decoded_header(cbor).map(|(facts, _)| facts));

            if !proven_by_crc {
                // Also with an entry that has no CRC32 (zero), written before there was
                // one: what cannot be read then is damage, as in Haskell
                // (`ChunkErrRead`).
                if let Err(reason) = self.prove(chunk, cbor, facts, entry, &data, end)? {
                    out.damage = damaged(facts.map(|f| f.slot), reason);
                    break;
                }
            }

            // Intact by now, and one that is not supported by its CRC32. The start of an unknown header is no reason to see a gap.
            let unsupported = block_after_era(cbor, self.newest_era_tag);
            let facts = facts.filter(|_| unsupported.is_none_or(|b| b.header.is_some()));

            if let Some(facts) = facts {
                if out.entries.is_empty() {
                    // Its parent is in another chunk, so `check` compares the two.
                    out.first = Some(facts);
                } else if prev_hash.is_some() && facts.prev != prev_hash {
                    out.damage = damaged(
                        Some(facts.slot),
                        "does not follow the block before it: there is a gap".into(),
                    );
                    break;
                }
                if let Some(before) = out.last.filter(|before| !facts.is_after(before)) {
                    return Err(slots_do_not_increase(chunk, facts.slot, before.slot));
                }
                if !out.entries.is_empty()
                    && !self.has_what_it_certifies(out.last.as_ref(), &facts)?
                {
                    out.damage = Some(Damage {
                        chunk,
                        slot: Some(facts.slot),
                        reason: NO_ENDORSER_BLOCK.into(),
                        without_endorser_block: true,
                    });
                    break;
                }
            } else if unsupported.is_none() {
                out.undecoded += 1;
            }
            if let Some(block) = unsupported {
                let slot = block.header.map(|h| h.slot).or(slot_in_index);
                out.unsupported = Some(Unsupported {
                    chunk,
                    slot: slot.unwrap_or(chunk * self.chunk_size),
                    block,
                });
                break;
            }
            out.last = facts;

            let rebuilt = self.entry(chunk, pos as u64, cbor, facts, entry);
            let Some(rebuilt) = rebuilt else {
                // Intact by an index entry that is there; `entry` covers it.
                out.damage = damaged(None, "is not a block".into());
                break;
            };
            if entry != Some(&rebuilt.encode(chunk)[..]) || i != Some(out.entries.len()) {
                out.index_differs = true;
            }
            prev_hash = Some(Hash32::from_bytes(rebuilt.header_hash));
            out.entries.push(rebuilt);
            pos = end;
            out.data_end = end as u64;
        }
        if out.entries.len() != raw.len() {
            out.index_differs = true;
        }
        if out.damage.is_some() {
            let rest = &data[pos..];
            out.unfinished_write = !out
                .damage
                .as_ref()
                .is_some_and(|d| d.without_endorser_block)
                && has_index
                && raw.len() == out.entries.len()
                && rest.len() <= MAX_BLOCK_SIZE
                && skip_cbor_value(rest).map_or(true, |len| len == rest.len());
        }
        crate::progress::mark();
        Ok(out)
    }

    /// The first intact block of `chunk` that is not supported, and whether there is a
    /// supported one. An index without a CRC32 (zero) is older than every unsupported era.
    fn first_unsupported(
        &self,
        chunk: u64,
    ) -> Result<(Option<Unsupported>, bool), ImmutableDBError> {
        let data = self.chunk_data(chunk)?;
        let index = self.read(&chunk_file(self.dir, chunk, "secondary"), chunk)?;
        let index = index.unwrap_or_default();
        let word =
            |e: &[u8], at: usize| u64::from_be_bytes(e[at..at + 8].try_into().expect("8 bytes"));
        let entries: Vec<&[u8]> = index.chunks_exact(SECONDARY_ENTRY_SIZE).collect();
        let mut holds_supported = false;
        for (i, entry) in entries.iter().enumerate() {
            let crc = u32::from_be_bytes(entry[12..16].try_into().expect("4 bytes"));
            let end = entries.get(i + 1).map_or(data.len() as u64, |e| word(e, 0));
            let block = usize::try_from(word(entry, 0))
                .ok()
                .zip(usize::try_from(end).ok())
                .and_then(|(from, to)| data.get(from..to))
                .filter(|b| crc != 0 && !b.is_empty() && crc32fast::hash(b) == crc);
            match block.map(|b| block_after_era(b, self.newest_era_tag)) {
                Some(Some(block)) => {
                    let slot = block.header.map_or(word(entry, 48), |h| h.slot);
                    let found = Unsupported { chunk, slot, block };
                    return Ok((Some(found), holds_supported));
                }
                Some(None) => holds_supported = true,
                None => holds_supported |= crc == 0,
            }
        }
        Ok((None, holds_supported))
    }

    /// Whether the primary index of a chunk whose other files are as they should be is
    /// missing or another one than its blocks give. dugite does not read that file, but
    /// cardano-node cannot find the blocks without it, and compares it too
    /// (`validateChunk`, "if it is missing, parsing fails, or it does not match the
    /// reconstructed primary index, overwrite it").
    fn primary_differs(&self, found: &ReadChunk) -> Result<bool, ImmutableDBError> {
        // Chunks that are not numbered by slot (dugite v2.7.1 and older) have no primary
        // index that says where a block is, whatever is written.
        let by_slot = |e: &SecondaryEntry| e.slot / self.chunk_size == found.chunk;
        if found.damage.is_some() || found.index_differs || !found.entries.iter().all(by_slot) {
            return Ok(false);
        }
        let on_disk = self.read(&chunk_file(self.dir, found.chunk, "primary"), found.chunk)?;
        let expected = ImmutableDB::primary_index(found.chunk, self.chunk_size, &found.entries);
        Ok(on_disk != Some(expected))
    }

    /// The index entry of the block `cbor`. What its header does not say in a way
    /// that fits this chunk is taken from the entry on disk.
    fn entry(
        &self,
        chunk: u64,
        block_offset: u64,
        cbor: &[u8],
        facts: Option<HeaderFacts>,
        on_disk: Option<&[u8]>,
    ) -> Option<SecondaryEntry> {
        // A database older than the slot-derived chunk numbers keeps its own.
        let fits = |f: &HeaderFacts| f.slot / self.chunk_size == chunk || on_disk.is_none();
        if let Some(facts) = facts.filter(fits) {
            let (header_offset, header_size) = extract_header_bounds(cbor);
            return Some(SecondaryEntry {
                block_offset,
                header_hash: *facts.hash.as_bytes(),
                slot: facts.slot,
                checksum: crc32fast::hash(cbor),
                header_offset,
                header_size,
                is_ebb: facts.is_ebb,
            });
        }
        let e = on_disk?;
        let word = |at: usize| u64::from_be_bytes(e[at..at + 8].try_into().expect("8 bytes"));
        let half = |at: usize| u16::from_be_bytes(e[at..at + 2].try_into().expect("2 bytes"));
        Some(SecondaryEntry {
            block_offset,
            // The hash does not depend on the chunk's number, nor does the slot from
            // Shelley on; a Byron header has it relative to its epoch.
            header_hash: match facts {
                Some(f) => *f.hash.as_bytes(),
                None => e[16..48].try_into().expect("32 bytes"),
            },
            slot: match facts {
                Some(f) if cbor.get(1).is_some_and(|&era| era > 1) => f.slot,
                _ => word(48),
            },
            checksum: u32::from_be_bytes(e[12..16].try_into().expect("4 bytes")),
            header_offset: half(8),
            header_size: half(10),
            is_ebb: false,
        })
    }

    fn decoded_header(&self, cbor: &[u8]) -> Option<(HeaderFacts, Block)> {
        let block = dugite_serialization::decode::decode_block_minimal_with_byron_epoch_length(
            cbor,
            self.chunk_size,
        )
        .ok()?;
        let prev = *block.prev_hash();
        let facts = HeaderFacts {
            hash: *block.hash(),
            prev: (prev != Hash32::ZERO).then_some(prev),
            slot: block.slot().0,
            is_ebb: crate::chain_db::is_byron_ebb_envelope(cbor),
            leios: InHeader::of(cbor).unwrap_or_default(),
        };
        Some((facts, block))
    }

    /// Whether a block is intact although the index does not say so. The inner
    /// `Err` says why it is not.
    fn prove(
        &self,
        chunk: u64,
        cbor: &[u8],
        facts: Option<HeaderFacts>,
        entry: Option<&[u8]>,
        data: &[u8],
        end: usize,
    ) -> Result<Result<(), String>, ImmutableDBError> {
        let why = match entry {
            Some(e) if e[12..16] == [0; 4] => "has no CRC32",
            Some(_) => "fails its CRC32",
            None => "is not in the index",
        };
        // The header's hash does not cover the era tag. So nothing but the CRC32 tells a block
        // of a later era from one whose tag is damaged, although some of these decode.
        let decoded = self
            .decoded_header(cbor)
            .filter(|_| block_after_era(cbor, self.newest_era_tag).is_none());
        let (Some(facts), Some((_, block))) = (facts, decoded) else {
            return Ok(Err(format!("{why} and cannot be decoded")));
        };
        // Haskell accepts an EBB without a body check.
        if !facts.is_ebb && !(self.body_check)(&block, cbor) {
            return Ok(Err(format!(
                "{why} and its body is not the one its header names"
            )));
        }
        let named_by_index = entry.is_some_and(|e| e[16..48] == facts.hash.as_bytes()[..]);
        let named = named_by_index
            || if end < data.len() {
                self.prev_hash_at(data, end) == Some(facts.hash)
            } else {
                self.first_prev_after(chunk)? == Some(facts.hash)
            };
        if !named {
            return Ok(Err(format!(
                "{why}, and neither the index nor the block after it names its header"
            )));
        }
        Ok(Ok(()))
    }
}

const NO_ENDORSER_BLOCK: &str = "the endorser block that the block certifies is not there";

fn slots_do_not_increase(chunk: u64, slot: u64, before: u64) -> ImmutableDBError {
    ImmutableDBError::NotThisChain {
        chunk,
        reason: format!(
            "the block at slot {slot} names the one at slot {before} as its parent, but slots \
             must increase along a chain. No damage does this, so nothing was changed, and \
             every start will end here: import the chain into a new directory, and report this \
             with the files of the chunk"
        ),
    }
}

/// Rewrite one chunk's index, and drop the data after its last proven block.
struct Repair {
    chunk: u64,
    entries: Vec<SecondaryEntry>,
    data_end: u64,
    truncate: bool,
}

/// An epoch of the later eras in chunks: a chunk is 10 k slots, an epoch 10 k / f,
/// and f is 1/20 on the public networks.
const EPOCH_IN_CHUNKS: u64 = 20;

/// What is cut from the chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cut {
    /// The chunk with the damage.
    pub chunk: u64,
    /// The first slot that is cut, if it could be told.
    pub from_slot: Option<u64>,
    /// The last slot that is cut, by the indexes on disk.
    pub to_slot: Option<u64>,
    /// Blocks removed, by the indexes on disk. Without an index they cannot be
    /// counted, so there can be more.
    pub blocks: u64,
    /// Bytes of blocks removed.
    pub bytes: u64,
    /// Nothing that was stored is lost: this is what one append leaves that did not
    /// finish, at the end of the chain.
    pub unfinished_write: bool,
    /// The blocks are not damaged. The first one certifies an endorser block that this node does
    /// not have.
    pub without_endorser_block: bool,
    pub reason: String,
}

/// The result of reading the whole database. Nothing has been changed yet.
pub struct Validation {
    dir: PathBuf,
    chunk_size: u64,
    body_check: BodyCheck,
    repairs: Vec<Repair>,
    /// Chunks of which only the primary index is missing or not the right one. The last
    /// chunk with blocks is not among them: it is still written to, and gets its index
    /// when it is finished or at an orderly stop.
    primaries: Vec<u64>,
    /// Chunks to delete, in order.
    remove: Vec<u64>,
    pub cut: Option<Cut>,
    /// Blocks that stay.
    pub blocks: u64,
    pub bytes: u64,
    pub undecoded: u64,
    pub elapsed: Duration,
}

/// Read and check every chunk in `dir`. Writes nothing.
///
/// `genesis_parents`: the hashes besides the null hash of the later eras that mean
/// "follows genesis" (the Byron genesis hash). Empty: not known, and what the first
/// block follows is not checked.
pub fn validate(
    dir: &Path,
    chunk_size: u64,
    genesis_parents: &[Hash32],
    body_check: BodyCheck,
) -> Result<Validation, ImmutableDBError> {
    let genesis = GenesisStart::from_parents(genesis_parents);
    validate_from(dir, chunk_size, &genesis, body_check, None)
}

/// [`validate`] for a chain that starts as `genesis` says. With `is_final`, the chain is cut
/// before the first block that certifies an endorser block which is not there.
pub fn validate_from(
    dir: &Path,
    chunk_size: u64,
    genesis: &GenesisStart,
    body_check: BodyCheck,
    is_final: Option<IsFinal>,
) -> Result<Validation, ImmutableDBError> {
    let numbers = chunk_numbers(dir)?;
    check(
        dir, numbers, chunk_size, genesis, body_check, false, is_final,
    )
}

/// Cut the last chunk that holds data before the first block that certifies an endorser block
/// which is not there. Returns whether there was one.
///
/// After a clean stop cardano-node looks at that chunk only (`validateMostRecentChunk`,
/// ouroboros-consensus 12.0.1 `ImmutableDB/Impl/Validation.hs`), and not at the first block in it,
/// because the block before is in another chunk.
pub(crate) fn cut_last_chunk_without_endorser_block(
    dir: &Path,
    chunk_size: u64,
    body_check: BodyCheck,
    is_final: IsFinal,
) -> Result<bool, ImmutableDBError> {
    for chunk in chunk_numbers(dir)?.into_iter().rev() {
        if chunk_size_on_disk(dir, chunk)? == 0 {
            continue;
        }
        let genesis = GenesisStart::default();
        let found = check(
            dir,
            vec![chunk],
            chunk_size,
            &genesis,
            body_check,
            true,
            Some(is_final),
        )?;
        let cut = found.cut.as_ref();
        let cuts = cut.is_some_and(|cut| cut.without_endorser_block);
        if cuts {
            found.apply()?;
        }
        return Ok(cuts);
    }
    Ok(false)
}

/// Whether the index of the last chunk that holds data is the one its blocks give, and
/// these follow each other. Writes nothing.
///
/// cardano-node validates that chunk at every start, after a clean stop too
/// (`validateMostRecentChunk`): the index entries are built again from the blocks and
/// compared as a whole. A CRC32 that matches says nothing about the hash and the slot
/// beside it, and a block is looked up by these.
pub(crate) fn last_chunk_is_intact(
    dir: &Path,
    chunk_size: u64,
    body_check: BodyCheck,
) -> Result<bool, ImmutableDBError> {
    last_of_is_intact(dir, &chunk_numbers(dir)?, chunk_size, body_check)
}

/// [`last_chunk_is_intact`] for a chain that has only these chunks, ascending.
pub(crate) fn last_of_is_intact(
    dir: &Path,
    numbers: &[u64],
    chunk_size: u64,
    body_check: BodyCheck,
) -> Result<bool, ImmutableDBError> {
    let reader = Reader {
        dir,
        numbers,
        chunk_size,
        body_check,
        newest_era_tag: newest_era_tag(),
        is_final: None,
        #[cfg(test)]
        fail_read: FAIL_READ.with(|f| f.borrow().clone()),
    };
    for &chunk in numbers.iter().rev() {
        let found = reader.read_chunk(chunk)?;
        if found.bytes > 0 {
            return Ok(found.damage.is_none() && !found.index_differs);
        }
    }
    Ok(true)
}

/// The first of the unsupported blocks at the end of the chain, if it ends in such blocks.
/// Writes nothing, and reads only the chunks at the end.
///
/// The eras of a chain only go up, so its last intact block tells.
pub fn unsupported_end(dir: &Path) -> Result<Option<Unsupported>, ImmutableDBError> {
    let numbers = chunk_numbers(dir)?;
    let reader = Reader {
        dir,
        numbers: &numbers,
        // Not used: the blocks are found by the index.
        chunk_size: 1,
        body_check: shelley_body_check,
        newest_era_tag: newest_era_tag(),
        is_final: None,
        #[cfg(test)]
        fail_read: FAIL_READ.with(|f| f.borrow().clone()),
    };
    let mut first = None;
    for &chunk in numbers.iter().rev() {
        let (found, holds_supported) = reader.first_unsupported(chunk)?;
        first = found.or(first);
        if holds_supported {
            break;
        }
    }
    Ok(first)
}

/// How the chain of the configured network starts.
#[derive(Debug, Clone, Default)]
pub struct GenesisStart {
    /// The hashes besides the null hash of the later eras that mean "follows genesis"
    /// (the Byron genesis hash). Empty: not known, and what the first block follows is
    /// not checked.
    pub parents: Vec<Hash32>,
    /// The first slot of the Shelley era; 0 for a chain that does not start in Byron. A
    /// block from before it follows a hash, never the null hash.
    pub byron_slots: u64,
}

/// Whose chain a first block starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StartOf {
    ThisNetwork,
    /// Another one; the text says what the block follows and what it should.
    Another(String),
    /// The null hash is the same for every genesis, or no genesis hash is known.
    Unknown,
}

impl GenesisStart {
    /// A chain that starts from one of `parents`, or in a later era.
    fn from_parents(parents: &[Hash32]) -> Self {
        Self {
            parents: parents.to_vec(),
            byron_slots: 0,
        }
    }

    pub(crate) fn judge(&self, prev: Option<Hash32>, slot: u64) -> StartOf {
        let follows = match prev {
            _ if self.parents.is_empty() => return StartOf::Unknown,
            Some(prev) if self.parents.contains(&prev) => return StartOf::ThisNetwork,
            Some(prev) => prev.to_string(),
            None if slot < self.byron_slots => {
                "no block, as in a chain that does not start in Byron,".into()
            }
            None => return StartOf::Unknown,
        };
        let genesis: Vec<_> = self.parents.iter().map(Hash32::to_string).collect();
        StartOf::Another(format!(
            "follows {follows} and not the genesis of the configured network, {}",
            genesis.join(" or ")
        ))
    }
}

/// The first block of an ImmutableDB directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstBlock {
    /// No block is stored.
    NoBlock,
    Block {
        /// The era, see [`era_tag`].
        tag: u64,
        /// `None` is the null hash of a chain that starts in Shelley or later.
        prev: Option<Hash32>,
        slot: u64,
        /// The network magic, which only a Byron header holds.
        byron_magic: Option<u32>,
    },
    /// The first block is missing or damaged.
    Unreadable,
}

/// Read the first block in `dir`. Writes nothing. `chunk_size` gives a Byron block its
/// slot.
pub fn first_block(dir: &Path, chunk_size: u64) -> Result<FirstBlock, ImmutableDBError> {
    if !dir.exists() {
        return Ok(FirstBlock::NoBlock);
    }
    let numbers = chunk_numbers(dir)?;
    if numbers.first().is_some_and(|&n| n > 0) {
        return Ok(FirstBlock::Unreadable);
    }
    let cannot_check = |chunk, path: PathBuf, source| ImmutableDBError::CannotCheck {
        chunk,
        file: path.display().to_string(),
        source,
    };
    for &chunk in &numbers {
        let path = chunk_file(dir, chunk, "chunk");
        let data = std::fs::read(&path).map_err(|e| cannot_check(chunk, path, e))?;
        if data.is_empty() {
            let index = chunk_file(dir, chunk, "secondary");
            let index_data = read_file(&index).map_err(|e| cannot_check(chunk, index, e))?;
            if index_data.is_some_and(|i| !i.is_empty()) {
                return Ok(FirstBlock::Unreadable);
            }
            continue;
        }
        let read = || {
            let block = data.get(..skip_cbor_value(&data).ok()?)?;
            let header = read_header(block, chunk_size)?;
            Some(FirstBlock::Block {
                tag: era_tag(block)?,
                prev: header.prev,
                slot: header.slot,
                byron_magic: byron_magic(block),
            })
        };
        return Ok(read().unwrap_or(FirstBlock::Unreadable));
    }
    Ok(FirstBlock::NoBlock)
}

/// The era tag of a stored block, `[tag, block]`: 0 and 1 are Byron, 2 is Shelley, and so on.
pub fn era_tag(block: &[u8]) -> Option<u64> {
    let mut d = minicbor::Decoder::new(block);
    d.array().ok()?;
    d.u64().ok()
}

fn byron_magic(block: &[u8]) -> Option<u32> {
    if era_tag(block)? > 1 {
        return None;
    }
    let (start, end) = dugite_serialization::block_header_span(block)?;
    let mut d = minicbor::Decoder::new(block.get(start..end)?);
    d.array().ok()?;
    d.u32().ok()
}

/// What [`validate_excerpt`] found.
#[derive(Debug)]
pub struct Report {
    pub blocks: u64,
    pub bytes: u64,
    /// Blocks with a correct CRC32 that could not be decoded.
    pub undecoded: u64,
    /// Chunks whose index is not the one dugite would write.
    pub indexes_that_differ: usize,
    pub cut: Option<Cut>,
    pub elapsed: Duration,
}

/// [`validate`] for chunks from the middle of a chain. Only a report: a database
/// without its first chunk must not be repaired.
pub fn validate_excerpt(
    dir: &Path,
    chunk_size: u64,
    body_check: BodyCheck,
) -> Result<Report, ImmutableDBError> {
    let numbers = chunk_numbers(dir)?;
    let genesis = GenesisStart::default();
    let found = check(dir, numbers, chunk_size, &genesis, body_check, true, None)?;
    Ok(Report {
        blocks: found.blocks,
        bytes: found.bytes,
        undecoded: found.undecoded,
        indexes_that_differ: found.repairs.len(),
        cut: found.cut,
        elapsed: found.elapsed,
    })
}

/// The chunks `numbers`, ascending. `is_excerpt`: the blocks before them are not looked at.
fn check(
    dir: &Path,
    numbers: Vec<u64>,
    chunk_size: u64,
    genesis: &GenesisStart,
    body_check: BodyCheck,
    is_excerpt: bool,
    is_final: Option<IsFinal>,
) -> Result<Validation, ImmutableDBError> {
    let started = Instant::now();
    let mut out = Validation {
        dir: dir.to_path_buf(),
        chunk_size,
        body_check,
        repairs: Vec::new(),
        primaries: Vec::new(),
        remove: Vec::new(),
        cut: None,
        blocks: 0,
        bytes: 0,
        undecoded: 0,
        elapsed: Duration::ZERO,
    };
    let Some(&last) = numbers.last() else {
        return Ok(out);
    };
    if numbers[0] > 0 && !is_excerpt {
        // Nothing could be kept. Files left out of a copy or a wrong mount are
        // likelier than damage, so this is for the operator (cardano-node would
        // delete the rest).
        return Err(ImmutableDBError::InconsistentChunk {
            chunk: 0,
            reason: format!(
                "the first chunk file, 00000.chunk, is missing, but {last:05}.chunk is there"
            ),
        });
    }
    let reader = Reader {
        dir,
        numbers: &numbers,
        chunk_size,
        body_check,
        newest_era_tag: newest_era_tag(),
        is_final,
        #[cfg(test)]
        fail_read: FAIL_READ.with(|f| f.borrow().clone()),
    };
    // The chunks of a chain differ in size by orders of magnitude, so the time
    // that is left is told from the bytes.
    let mut total_bytes = 0u64;
    for &n in &numbers {
        let path = chunk_file(dir, n, "chunk");
        total_bytes += std::fs::metadata(&path)
            .map_err(|source| ImmutableDBError::CannotCheck {
                chunk: n,
                file: path.display().to_string(),
                source,
            })?
            .len();
    }
    info!(
        chunks = numbers.len(),
        gib = gib(total_bytes),
        "ImmutableDB: checking every stored block before the node starts. Nothing is changed \
         meanwhile, and the node can be stopped"
    );

    let readers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(MAX_READERS);
    let mut logged = Instant::now();
    // The hash of the last proven block, and the chunk that holds it.
    let mut tip: Option<(Hash32, u64)> = None;
    let mut tip_facts: Option<HeaderFacts> = None;
    // Damage that stands unless the next block follows the tip all the same.
    let mut damage: Option<Damage> = None;
    let mut unfinished_write = false;
    let mut kept_of_damaged = 0;
    let mut data_end_of_damaged = 0;
    // The first chunk whose index names blocks while its data is gone.
    let mut emptied: Option<u64> = None;
    'chunks: for group in numbers.chunks(readers) {
        let read: Vec<Result<(ReadChunk, bool), ImmutableDBError>> = std::thread::scope(|s| {
            let reader = &reader;
            let read = move |n: u64| -> Result<(ReadChunk, bool), ImmutableDBError> {
                let found = reader.read_chunk(n)?;
                let primary_differs = reader.primary_differs(&found)?;
                Ok((found, primary_differs))
            };
            let running: Vec<_> = group.iter().map(|&n| s.spawn(move || read(n))).collect();
            running
                .into_iter()
                .map(|t| t.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
                .collect()
        });
        for found in read {
            let (found, primary_differs) = found?;
            if primary_differs {
                out.primaries.push(found.chunk);
            }
            out.bytes += found.bytes;
            let holds_data =
                !found.entries.is_empty() || found.damage.is_some() || found.unsupported.is_some();
            if found.bytes == 0 && found.indexed > 0 {
                emptied.get_or_insert(found.chunk);
            }
            if holds_data {
                if let (None, None, Some(chunk)) = (&tip, &damage, emptied) {
                    // As for a missing first chunk file: nothing could be kept.
                    return Err(ImmutableDBError::InconsistentChunk {
                        chunk,
                        reason: "the first blocks of the chain are missing: the chunk file is \
                                 empty, but its index names blocks"
                            .into(),
                    });
                }
                let follows = match (&tip, found.first) {
                    (Some((hash, _)), Some(first)) => first.prev == Some(*hash),
                    // Not known: only damage before it makes that a gap. The
                    // chunk's own damage is reported as such.
                    (_, _) => damage.is_none(),
                };
                let complete = match (found.first.filter(|_| follows), &tip) {
                    (Some(first), Some(_)) => {
                        reader.has_what_it_certifies(tip_facts.as_ref(), &first)?
                    }
                    _ => true,
                };
                if !complete {
                    damage = Some(Damage {
                        chunk: found.chunk,
                        slot: found.first.map(|first| first.slot),
                        reason: NO_ENDORSER_BLOCK.into(),
                        without_endorser_block: true,
                    });
                }
                if !follows || !complete {
                    damage.get_or_insert_with(|| Damage {
                        chunk: found.chunk,
                        slot: found.entries.first().map(|e| e.slot),
                        reason: match tip {
                            Some((_, before)) => format!(
                                "its first block does not follow the last block of chunk \
                                 {before:05}: there is a gap"
                            ),
                            None => "it does not follow the blocks before it".into(),
                        },
                        without_endorser_block: false,
                    });
                    out.remove = numbers
                        .iter()
                        .copied()
                        .filter(|&n| tip.is_none_or(|(_, kept)| n > kept))
                        .collect();
                    break 'chunks;
                }
                // The next block follows: what was damaged was no block.
                damage = None;
                unfinished_write = false;
                if let Some(first) = found.first {
                    match (tip, tip_facts, first.prev) {
                        (Some(_), Some(before), _) if !first.is_after(&before) => {
                            return Err(slots_do_not_increase(
                                found.chunk,
                                first.slot,
                                before.slot,
                            ));
                        }
                        (None, _, prev) => {
                            if let StartOf::Another(why) = genesis.judge(prev, first.slot) {
                                return Err(ImmutableDBError::NotThisChain {
                                    chunk: found.chunk,
                                    reason: format!(
                                        "the first stored block, at slot {}, {why}. The likely \
                                         cause is the genesis configuration or the database path \
                                         of another network; nothing was changed",
                                        first.slot
                                    ),
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            if let Some(unsupported) = found.unsupported {
                return Err(ImmutableDBError::Unsupported(unsupported));
            }
            out.blocks += found.entries.len() as u64;
            out.undecoded += found.undecoded;
            if let Some(last) = found.entries.last() {
                tip = Some((Hash32::from_bytes(last.header_hash), found.chunk));
                tip_facts = found.last;
            }
            let truncate = found.damage.is_some();
            if truncate {
                kept_of_damaged = found.entries.len() as u64;
                damage = found.damage;
                unfinished_write = found.unfinished_write;
                data_end_of_damaged = found.data_end;
            }
            if truncate || (found.index_differs && found.bytes > 0) {
                out.repairs.push(Repair {
                    chunk: found.chunk,
                    entries: found.entries,
                    data_end: found.data_end,
                    truncate,
                });
            }
            if logged.elapsed() >= PROGRESS_EVERY {
                logged = Instant::now();
                let elapsed = started.elapsed().as_secs();
                let left = total_bytes.saturating_sub(out.bytes);
                info!(
                    blocks = out.blocks,
                    percent = out.bytes * 100 / total_bytes.max(1),
                    gib = gib(out.bytes),
                    chunk = found.chunk,
                    last_chunk = last,
                    elapsed_secs = elapsed,
                    remaining_secs = (u128::from(elapsed) * u128::from(left)
                        / u128::from(out.bytes.max(1))) as u64,
                    "ImmutableDB: checking stored blocks"
                );
            }
        }
    }

    if let Some(damage) = damage {
        // The damaged chunk goes as well if none of its blocks is proven.
        if out.remove.is_empty() {
            out.remove = numbers
                .iter()
                .copied()
                .filter(|&n| tip.is_none_or(|(_, kept)| n > kept))
                .collect();
        }
        out.repairs.retain(|r| !out.remove.contains(&r.chunk));
        let (mut blocks, mut bytes) = (0, 0);
        let mut to_slot = None;
        for &n in &out.remove {
            let size = chunk_size_on_disk(dir, n)?;
            to_slot = last_indexed_slot(&reader, n)?.or(to_slot);
            // Blocks after the damaged place were stored.
            unfinished_write &= n == damage.chunk || size == 0;
            blocks += indexed_blocks(dir, n)?;
            bytes += size;
        }
        // Damage first told by a gap is in the chunk after the kept ones, which is
        // removed as a whole.
        if !out.remove.contains(&damage.chunk) {
            to_slot = to_slot.or(last_indexed_slot(&reader, damage.chunk)?);
            blocks += indexed_blocks(dir, damage.chunk)?.saturating_sub(kept_of_damaged);
            bytes += chunk_size_on_disk(dir, damage.chunk)?.saturating_sub(data_end_of_damaged);
        }
        out.cut = Some(Cut {
            chunk: damage.chunk,
            from_slot: damage.slot,
            to_slot: to_slot.filter(|_| blocks > 0),
            blocks,
            bytes,
            unfinished_write: unfinished_write && blocks == 0,
            without_endorser_block: damage.without_endorser_block,
            reason: damage.reason,
        });
    }
    out.primaries
        .retain(|&n| tip.is_some_and(|(_, last)| n < last));
    out.elapsed = started.elapsed();
    Ok(out)
}

fn gib(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / (1u64 << 30) as f64)
}

fn indexed_blocks(dir: &Path, chunk: u64) -> io::Result<u64> {
    match std::fs::metadata(chunk_file(dir, chunk, "secondary")) {
        Ok(m) => Ok(m.len() / SECONDARY_ENTRY_SIZE as u64),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e),
    }
}

/// The slot of the last block in the index of chunk `chunk`.
fn last_indexed_slot(reader: &Reader, chunk: u64) -> Result<Option<u64>, ImmutableDBError> {
    let index = reader.read(&chunk_file(reader.dir, chunk, "secondary"), chunk)?;
    let index = index.unwrap_or_default();
    let mut entries = index.chunks_exact(SECONDARY_ENTRY_SIZE);
    let is_only_entry = entries.len() == 1;
    Ok(entries.next_back().map(|e| {
        let slot = u64::from_be_bytes(e[48..56].try_into().expect("8 bytes"));
        ImmutableDB::entry_slot(Some(reader.chunk_size), chunk, slot, is_only_entry)
    }))
}

fn chunk_size_on_disk(dir: &Path, chunk: u64) -> io::Result<u64> {
    Ok(std::fs::metadata(chunk_file(dir, chunk, "chunk"))?.len())
}

pub(crate) fn remove_if_there(path: &Path) -> io::Result<()> {
    change()?;
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

impl Validation {
    /// Whether the files are as they should be.
    pub fn is_intact(&self) -> bool {
        self.cut.is_none() && self.repairs.is_empty() && self.primaries.is_empty()
    }

    /// Write the repairs and the cut to disk.
    ///
    /// An error or a crash part-way leaves a database that the next start checks
    /// again to the same end: there is no clean marker, the chunks go from the last
    /// one down, and what proves the damage, the damaged bytes, goes last.
    pub fn apply(&self) -> Result<(), ImmutableDBError> {
        let gib = gib(self.bytes);
        let secs = self.elapsed.as_secs();
        if self.undecoded > 0 {
            warn!(
                blocks = self.undecoded,
                "ImmutableDB: blocks with a correct CRC32 could not be decoded, so whether \
                 they follow each other was not checked"
            );
        }
        if self.is_intact() {
            info!(
                blocks = self.blocks,
                gib, secs, "ImmutableDB: every stored block is intact"
            );
            return Ok(());
        }
        change()?;
        remove_clean_marker(&self.dir)?;
        if let Some(cut) = self.cut.as_ref().filter(|c| c.unfinished_write) {
            warn!(
                chunk = cut.chunk,
                bytes = cut.bytes,
                reason = %cut.reason,
                "ImmutableDB: removing an unfinished write at the end of the chain"
            );
        } else if let Some(cut) = self.cut.as_ref().filter(|c| c.without_endorser_block) {
            warn!(
                chunk = cut.chunk,
                from_slot = cut.from_slot,
                to_slot = cut.to_slot,
                blocks_removed = cut.blocks,
                bytes_removed = cut.bytes,
                chunks_removed = self.remove.len(),
                "ImmutableDB: the node does not have the endorser block that a stored block \
                 certifies. The stored chain is cut before that block, and the node fetches the \
                 removed blocks from its peers again. After a Mithril import this is expected: a \
                 snapshot does not contain endorser blocks"
            );
        } else if let Some(cut) = &self.cut {
            let from = cut.from_slot.unwrap_or(cut.chunk * self.chunk_size);
            let slots = cut.to_slot.map_or(0, |to| to.saturating_sub(from));
            let advice = if slots > EPOCH_IN_CHUNKS * self.chunk_size {
                " These are the blocks of more than an epoch: a new `dugite-node \
                 mithril-import` is faster than fetching them"
            } else {
                ""
            };
            error!(
                chunk = cut.chunk,
                from_slot = cut.from_slot,
                to_slot = cut.to_slot,
                blocks_removed = cut.blocks,
                bytes_removed = cut.bytes,
                chunks_removed = self.remove.len(),
                blocks_kept = self.blocks,
                reason = %cut.reason,
                "ImmutableDB: STORED CHAIN DAMAGED. It is cut before the first damaged block, \
                 and the node fetches the removed blocks from its peers again. If there was no \
                 upgrade from v2.8.0 or older, check the disk.{advice}"
            );
        }
        for &chunk in self.remove.iter().rev() {
            crate::progress::mark();
            for extension in ["primary", "secondary", "chunk"] {
                remove_if_there(&chunk_file(&self.dir, chunk, extension))?;
            }
        }
        for repair in &self.repairs {
            self.repair(repair)?;
        }
        self.write_primaries()?;
        crate::immutable_db::sync_dir(&self.dir)?;
        info!(
            blocks = self.blocks,
            gib, secs, "ImmutableDB: every remaining block is intact"
        );
        Ok(())
    }

    /// The blocks are read again instead of kept since the check: there can be many.
    fn write_primaries(&self) -> Result<(), ImmutableDBError> {
        let (Some(first), Some(last)) = (self.primaries.first(), self.primaries.last()) else {
            return Ok(());
        };
        warn!(
            chunks = self.primaries.len(),
            first,
            last,
            "ImmutableDB: writing the primary index of these chunks again. It was missing or \
             out of date, which only cardano-node notices. No block is affected"
        );
        let reader = Reader {
            dir: &self.dir,
            numbers: &[],
            chunk_size: self.chunk_size,
            body_check: self.body_check,
            newest_era_tag: newest_era_tag(),
            is_final: None,
            #[cfg(test)]
            fail_read: None,
        };
        for &chunk in &self.primaries {
            let found = reader.read_chunk(chunk)?;
            if found.damage.is_some() || found.index_differs {
                return Err(ImmutableDBError::CannotCheck {
                    chunk,
                    file: format!("{chunk:05}.chunk"),
                    source: io::Error::other("its files are not as they were when checked"),
                });
            }
            change()?;
            ImmutableDB::write_primary_index(&self.dir, chunk, self.chunk_size, &found.entries)?;
        }
        Ok(())
    }

    fn repair(&self, repair: &Repair) -> Result<(), ImmutableDBError> {
        crate::progress::mark();
        let chunk = repair.chunk;
        warn!(
            chunk,
            blocks = repair.entries.len(),
            truncated = repair.truncate,
            "ImmutableDB: writing the index of this chunk again from its blocks"
        );
        // The primary index first: nothing at the next start would notice an old
        // one beside a new secondary index.
        change()?;
        ImmutableDB::write_primary_index(&self.dir, chunk, self.chunk_size, &repair.entries)?;
        let index: Vec<u8> = repair
            .entries
            .iter()
            .flat_map(|e| e.encode(chunk))
            .collect();
        let new = chunk_file(&self.dir, chunk, "secondary.new");
        change()?;
        std::fs::write(&new, index)?;
        std::fs::File::open(&new)?.sync_all()?;
        change()?;
        std::fs::rename(&new, chunk_file(&self.dir, chunk, "secondary"))?;
        if repair.truncate {
            change()?;
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(chunk_file(&self.dir, chunk, "chunk"))?;
            file.set_len(repair.data_end)?;
            file.sync_all()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ImmutableConfig;
    use crate::immutable_db::CLEAN_MARKER;
    use crate::praos_fixtures;
    use dugite_serialization::supported::for_tests::support_up_to_conway;
    use std::collections::{BTreeMap, BTreeSet};

    const CHUNK: u64 = 100;
    /// Blocks on the test chain: three in each of the chunks 0 to 4.
    const LEN: usize = 15;
    /// The parent of the first of them.
    fn genesis() -> Hash32 {
        Hash32::from_bytes([7; 32])
    }

    struct Stored {
        slot: u64,
        hash: Hash32,
        cbor: Vec<u8>,
    }

    /// A chain of real Conway blocks (header and body belong together), with the
    /// slots and parents of this chain.
    fn chain() -> Vec<Stored> {
        chain_at(|n| n / 3 * CHUNK + 10 * (n % 3 + 1))
    }

    fn chain_at(slot_of: impl Fn(u64) -> u64) -> Vec<Stored> {
        chain_from(Some(genesis()), slot_of)
    }

    /// `first`: what the first block follows, `None` for the null hash.
    fn chain_from(first: Option<Hash32>, slot_of: impl Fn(u64) -> u64) -> Vec<Stored> {
        let base = praos_fixtures::base_cbor();
        let base_slot = dugite_serialization::decode_block_minimal(&base)
            .unwrap()
            .slot()
            .0;
        let head = |slot: u64| {
            let mut b = vec![0x1a];
            b.extend_from_slice(&u32::try_from(slot).unwrap().to_be_bytes());
            b
        };
        let from = head(base_slot);
        let mut parent = first.unwrap_or_else(genesis);
        (0..LEN as u64)
            .map(|n| {
                let slot = slot_of(n);
                let mut cbor = praos_fixtures::variant(parent, 0, n as u8, 0).cbor;
                if n == 0 && first.is_none() {
                    let hash = [&[0x58, 0x20][..], parent.as_bytes()].concat();
                    let at = cbor.windows(34).position(|w| w == hash).expect("parent");
                    cbor.splice(at..at + 34, [0xf6]);
                }
                let at = cbor.windows(5).position(|w| w == from).expect("the slot");
                cbor[at..at + 5].copy_from_slice(&head(slot));
                let block = dugite_serialization::decode_block_minimal(&cbor).unwrap();
                assert_eq!(block.slot().0, slot, "control");
                assert!(shelley_body_check(&block, &cbor), "control: a whole block");
                parent = *block.hash();
                Stored {
                    slot,
                    hash: parent,
                    cbor,
                }
            })
            .collect()
    }

    fn open(dir: &Path) -> Result<ImmutableDB, ImmutableDBError> {
        ImmutableDB::open_for_writing_with_config(dir, &ImmutableConfig::default(), CHUNK)
    }

    fn append(db: &mut ImmutableDB, blocks: &[Stored]) {
        for b in blocks {
            db.append_block(b.slot, number_of(&b.cbor), &b.hash, &b.cbor, false)
                .unwrap();
        }
    }

    /// The first `len` blocks of the chain on disk, after a clean stop.
    fn stored_until(len: usize) -> (tempfile::TempDir, Vec<Stored>) {
        let dir = tempfile::tempdir().unwrap();
        let chain = chain();
        let mut db = open(dir.path()).unwrap();
        append(&mut db, &chain[..len]);
        db.flush().unwrap();
        (dir, chain)
    }

    /// The whole chain on disk, after a clean stop or an unclean one. It is written once, and
    /// each call gives a copy: a test asks up to 60 times, and writing it takes some disk syncs.
    fn stored(clean: bool) -> (tempfile::TempDir, Vec<Stored>) {
        static WRITTEN: std::sync::OnceLock<BTreeMap<String, Vec<u8>>> = std::sync::OnceLock::new();
        let chain = chain();
        let written = WRITTEN.get_or_init(|| {
            let dir = tempfile::tempdir().unwrap();
            let mut db = open(dir.path()).unwrap();
            append(&mut db, &chain);
            db.flush().unwrap();
            drop(db);
            files(dir.path())
        });
        let dir = dir_with(written);
        if !clean {
            std::fs::remove_file(dir.path().join(CLEAN_MARKER)).unwrap();
        }
        (dir, chain)
    }

    /// A directory with these files, see [`files`].
    fn dir_with(files: &BTreeMap<String, Vec<u8>>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, data) in files {
            std::fs::write(dir.path().join(name), data).unwrap();
        }
        dir
    }

    fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.path().is_file())
            .map(|e| {
                (
                    e.file_name().to_string_lossy().into_owned(),
                    std::fs::read(e.path()).unwrap(),
                )
            })
            .collect()
    }

    /// The files cardano-node knows: data and indexes of the chunks.
    fn chunk_files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        let mut files = files(dir);
        files.retain(|name, _| {
            [".chunk", ".secondary", ".primary"]
                .iter()
                .any(|extension| name.ends_with(extension))
        });
        files
    }

    /// Change a byte in the body of block `n`.
    fn damage(dir: &Path, chain: &[Stored], n: usize) {
        let path = chunk_file(dir, chain[n].slot / CHUNK, "chunk");
        let mut data = std::fs::read(&path).unwrap();
        let at: usize = chain[n - n % 3..n].iter().map(|b| b.cbor.len()).sum();
        let last = at + chain[n].cbor.len() - 1;
        data[last - 20] ^= 1;
        std::fs::write(&path, data).unwrap();
    }

    /// Exactly `chain[..kept]` is stored and readable.
    fn assert_holds(db: &ImmutableDB, chain: &[Stored], kept: usize) {
        assert_eq!(db.total_blocks(), kept as u64);
        if kept > 0 {
            assert_eq!(db.tip_hash(), chain[kept - 1].hash);
        }
        for (n, b) in chain.iter().enumerate() {
            let expected = (n < kept).then(|| b.cbor.clone());
            assert_eq!(db.get_block(&b.hash), expected, "block {n}");
        }
        assert!(db.storage_failure().borrow().is_none());
    }

    /// Damage in the first, a middle and the last chunk, at each place in a chunk:
    /// the start keeps the blocks before it and no other, the rest can be appended
    /// again, and the next two starts change nothing.
    #[test]
    fn the_chain_is_cut_at_the_first_damaged_block_of_any_chunk() {
        for n in 0..LEN {
            let (dir, chain) = stored(false);
            damage(dir.path(), &chain, n);
            // Also the first block: damaged, it is not one of another network.
            let found = validate(dir.path(), CHUNK, &[genesis()], shelley_body_check).unwrap();
            let cut = found.cut.as_ref().expect("a cut");
            assert_eq!(cut.chunk, chain[n].slot / CHUNK, "block {n}");
            assert_eq!(cut.from_slot, Some(chain[n].slot), "block {n}");
            assert_eq!(cut.blocks, (LEN - n) as u64, "block {n}");
            assert!(cut.reason.contains("CRC32"), "{}", cut.reason);

            let mut db = open(dir.path()).unwrap();
            assert_holds(&db, &chain, n);
            append(&mut db, &chain[n..]);
            assert_holds(&db, &chain, LEN);
            db.flush().unwrap();
            drop(db);
            let whole = files(dir.path());
            for clean in [true, false] {
                if !clean {
                    std::fs::remove_file(dir.path().join(CLEAN_MARKER)).unwrap();
                }
                assert_holds(&open(dir.path()).unwrap(), &chain, LEN);
                for (name, data) in files(dir.path()) {
                    if name.contains(".chunk") || name.contains(".secondary") {
                        assert_eq!(Some(&data), whole.get(&name), "{name}");
                    }
                }
            }
        }
    }

    /// The full check writes the primary index of an older chunk again if it is missing,
    /// cut short or from an earlier stop, also in a chunk without blocks. The files are
    /// then those of a database that was never interrupted, and no block is cut. A failure
    /// on the way leaves the rest to the next start.
    #[test]
    fn a_wrong_primary_index_of_an_older_chunk_is_written_again() {
        // Chunk 2 has no blocks.
        let chain = chain_at(|n| (n / 3 + u64::from(n >= 6)) * CHUNK + 10 * (n % 3 + 1));
        let store = |len: usize| {
            let dir = tempfile::tempdir().unwrap();
            let mut db = open(dir.path()).unwrap();
            append(&mut db, &chain[..len]);
            db.flush().unwrap();
            dir
        };
        let whole = chunk_files(store(LEN).path());
        let earlier = chunk_files(store(4).path());
        for interrupted in [false, true] {
            let dir = store(LEN);
            let at = |chunk| chunk_file(dir.path(), chunk, "primary");
            std::fs::remove_file(at(0)).unwrap();
            std::fs::write(at(1), &earlier["00001.primary"]).unwrap();
            std::fs::remove_file(at(2)).unwrap();
            std::fs::write(at(3), &whole["00003.primary"][..20]).unwrap();
            let harmed = chunk_files(dir.path());

            // After a clean stop the older chunks are not read, as in cardano-node.
            assert_holds(&open(dir.path()).unwrap(), &chain, LEN);
            assert!(chunk_files(dir.path()) == harmed, "after a clean stop");

            std::fs::remove_file(dir.path().join(CLEAN_MARKER)).unwrap();
            let found = validate(dir.path(), CHUNK, &[genesis()], shelley_body_check).unwrap();
            assert!(found.cut.is_none() && found.repairs.is_empty());
            assert_eq!(found.primaries, [0, 1, 2, 3]);
            if interrupted {
                FAIL_CHANGE.with(|f| *f.borrow_mut() = Some((3, libc::ENOSPC)));
                let opened = open(dir.path());
                FAIL_CHANGE.with(|f| *f.borrow_mut() = None);
                assert!(opened.is_err(), "control");
                let now = chunk_files(dir.path());
                assert_eq!(now["00001.primary"], whole["00001.primary"], "control");
                assert!(now != whole, "control: not all of them");
            }
            assert_holds(&open(dir.path()).unwrap(), &chain, LEN);
            assert!(
                chunk_files(dir.path()) == whole,
                "interrupted: {interrupted}"
            );
        }
    }

    /// A chunk that is damaged after its check gets no primary index of what is left.
    #[test]
    fn no_primary_index_is_written_for_a_chunk_damaged_since_the_check() {
        for extension in ["chunk", "secondary"] {
            let (dir, _) = stored(false);
            let primary = chunk_file(dir.path(), 1, "primary");
            std::fs::remove_file(&primary).unwrap();
            let found = validate(dir.path(), CHUNK, &[genesis()], shelley_body_check).unwrap();
            assert_eq!(found.primaries, [1], "control");

            let file = chunk_file(dir.path(), 1, extension);
            let bytes = std::fs::read(&file).unwrap();
            std::fs::write(&file, &bytes[..bytes.len() - 1]).unwrap();
            let refused = found.write_primaries().unwrap_err();
            assert!(
                matches!(refused, ImmutableDBError::CannotCheck { chunk: 1, .. }),
                "{extension}: {refused}"
            );
            assert!(!primary.exists(), "{extension}");

            std::fs::write(&file, &bytes).unwrap();
            found.write_primaries().unwrap();
            assert!(primary.exists(), "control");
        }
    }

    /// The last chunk is still written to, and has no primary index after a kill. Chunks
    /// that are not numbered by slot cannot have a right one.
    #[test]
    fn no_primary_index_is_written_for_the_last_chunk_or_with_old_chunk_numbers() {
        let (dir, _) = stored(false);
        let last = chunk_file(dir.path(), 4, "primary");
        std::fs::remove_file(&last).unwrap();
        let check = |size| validate(dir.path(), size, &[genesis()], shelley_body_check).unwrap();
        assert!(check(CHUNK).is_intact());
        std::fs::remove_file(chunk_file(dir.path(), 1, "primary")).unwrap();
        assert_eq!(check(CHUNK).primaries, [1], "control");
        // With twice the slots per chunk, only chunk 0 has the number of its slots.
        assert_eq!(check(2 * CHUNK).primaries, [0]);
        assert!(!last.exists());
    }

    /// With the clean marker the blocks of older chunks are not read, as in
    /// cardano-node: the damage is found by the read that meets it.
    #[test]
    fn a_clean_stop_does_not_check_older_chunks() {
        let (dir, chain) = stored(true);
        damage(dir.path(), &chain, 4);
        let db = open(dir.path()).unwrap();
        assert_eq!(db.total_blocks(), LEN as u64);
        assert_eq!(db.get_block(&chain[4].hash), None);
        assert!(db.storage_failure().borrow().is_some());
    }

    /// After a storage failure nothing is appended, no marker is written, and the
    /// next start repairs the chain.
    #[test]
    fn the_first_failure_closes_the_database_for_writing() {
        let (dir, chain) = stored(true);
        // The last block is the one that must not be appended.
        let mut db = open(dir.path()).unwrap();
        damage(dir.path(), &chain, 4);
        assert!(dir.path().join(CLEAN_MARKER).exists(), "control");
        assert_eq!(db.get_block(&chain[4].hash), None);
        let before = files(dir.path());
        let next = LEN as u64 / 3 * CHUNK;
        assert!(
            !dir.path().join(CLEAN_MARKER).exists(),
            "also with no write"
        );
        let refused = db.append_block(next, 99, &Hash32::from_bytes([9; 32]), b"new", false);
        assert!(matches!(refused, Err(ImmutableDBError::UnreadableChunk(_))));
        db.flush().unwrap();
        drop(db);
        assert_eq!(files(dir.path()), before);
        assert!(!dir.path().join(CLEAN_MARKER).exists());
        assert_holds(&open(dir.path()).unwrap(), &chain, 4);
    }

    /// What `run` logs on this thread.
    fn logged(run: impl FnOnce()) -> String {
        #[derive(Clone, Default)]
        struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        crate::test_log::keep_callsites_live();
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, run);
        let bytes = log.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    /// Stored blocks that are gone with the data of the last chunk are named as a loss.
    #[test]
    fn blocks_lost_with_an_empty_last_chunk_are_an_error_in_the_log() {
        let (dir, chain) = stored(true);
        std::fs::write(chunk_file(dir.path(), 4, "chunk"), b"").unwrap();
        let log = logged(|| drop(open(dir.path()).unwrap()));
        let line = log
            .lines()
            .find(|l| l.contains("STORED BLOCKS LOST"))
            .unwrap_or_else(|| panic!("{log}"));
        for part in ["ERROR", "blocks_lost=3", &chain[LEN - 3].hash.to_hex()] {
            assert!(line.contains(part), "{part}: {line}");
        }
    }

    /// If the marker cannot be removed after a failure, the operator is told to do it:
    /// with it, the next start would not look for the damage.
    #[test]
    fn a_marker_that_cannot_be_removed_is_an_error_in_the_log() {
        let (dir, chain) = stored(true);
        let marker = dir.path().join(CLEAN_MARKER);
        let mut db = open(dir.path()).unwrap();
        // A directory is not removed as a file is.
        std::fs::remove_file(&marker).unwrap();
        std::fs::create_dir(&marker).unwrap();
        damage(dir.path(), &chain, 4);
        let log = logged(|| {
            assert_eq!(db.get_block(&chain[4].hash), None);
            // The stop tries again.
            db.flush().unwrap();
        });
        let lines: Vec<&str> = log
            .lines()
            .filter(|l| l.contains("clean marker cannot be removed"))
            .collect();
        assert_eq!(lines.len(), 2, "{log}");
        for line in lines {
            assert!(line.contains("ERROR") && line.contains("Delete"), "{line}");
            assert!(line.contains(&marker.display().to_string()), "{line}");
        }
        // It can be removed now, and the stop does.
        std::fs::remove_dir(&marker).unwrap();
        std::fs::write(&marker, b"").unwrap();
        db.flush().unwrap();
        assert!(!marker.exists());
    }

    /// The same when blocks were appended before the failure: the stop writes nothing,
    /// neither the indexes nor the end of a torn write.
    #[test]
    fn a_stop_after_a_failure_leaves_the_open_chunk_alone() {
        let (dir, chain) = stored(true);
        let config = ImmutableConfig {
            index_type: crate::config::BlockIndexType::Mmap,
            ..ImmutableConfig::default()
        };
        let mut db = ImmutableDB::open_for_writing_with_config(dir.path(), &config, CHUNK).unwrap();
        let next = LEN as u64 / 3 * CHUNK;
        db.append_block(next, 99, &Hash32::from_bytes([9; 32]), b"new", false)
            .unwrap();
        db.tear_open_chunk_for_test(b"torn");
        damage(dir.path(), &chain, 4);
        assert_eq!(db.get_block(&chain[4].hash), None);
        let before = files(dir.path());
        assert!(before["00005.chunk"].ends_with(b"torn"), "control");
        assert!(!before.contains_key("00005.primary"), "control");
        db.flush().unwrap();
        assert_eq!(files(dir.path()), before);
        drop(db);
        assert!(!dir.path().join(CLEAN_MARKER).exists());
        assert_holds(&open(dir.path()).unwrap(), &chain, 4);
    }

    /// A cut far below the blocks in the VolatileDB leaves these without a parent. They
    /// stay stored and are not selected. Once the removed blocks are back, the chain goes
    /// on through them.
    #[test]
    fn a_deep_cut_keeps_the_blocks_above_and_does_not_select_them() {
        use crate::chain_db::ChainDB;
        use dugite_primitives::time::{BlockNo, SlotNo};
        let dir = tempfile::tempdir().unwrap();
        let immutable = dir.path().join("immutable");
        let chain = chain();
        let open_chain = || {
            let config = ImmutableConfig::default();
            let parents = [genesis()];
            ChainDB::open_with_genesis_parents(
                dir.path(),
                &config,
                10,
                CHUNK,
                &parents,
                shelley_body_check,
            )
            .unwrap()
        };
        std::fs::create_dir(&immutable).unwrap();
        let mut db = open(&immutable).unwrap();
        append(&mut db, &chain);
        drop(db);
        let above: Vec<Hash32> = (1..=2)
            .map(|n| Hash32::from_bytes([0xa0 + n; 32]))
            .collect();
        let add_above = |db: &mut ChainDB, no: u64| {
            let mut parent = chain[LEN - 1].hash;
            for (n, hash) in above.iter().enumerate() {
                let n = n as u64 + 1;
                let (slot, no) = (SlotNo(chain[LEN - 1].slot + n), BlockNo(no + n));
                db.add_block(*hash, slot, no, parent, b"above".to_vec())
                    .unwrap();
                parent = *hash;
            }
            assert_eq!(db.get_tip_info().unwrap().1, above[1]);
        };
        let mut db = open_chain();
        let no = db.get_tip_info().unwrap().2 .0;
        add_above(&mut db, no);
        db.persist().unwrap();
        drop(db);

        std::fs::remove_file(immutable.join(CLEAN_MARKER)).unwrap();
        damage(&immutable, &chain, 4);
        for start in 1..=2 {
            let db = open_chain();
            assert_eq!(db.get_tip_info().unwrap().1, chain[3].hash, "start {start}");
            for lost in &chain[4..] {
                assert!(!db.has_block(&lost.hash), "start {start}: fetched again");
            }
            assert!(above.iter().all(|h| db.has_block(h)), "start {start}");
        }
        let mut db = open_chain();
        let mut no = db.get_tip_info().unwrap().2 .0;
        for n in 4..LEN {
            no += 1;
            let (slot, parent) = (SlotNo(chain[n].slot), chain[n - 1].hash);
            db.add_block(
                chain[n].hash,
                slot,
                BlockNo(no),
                parent,
                chain[n].cbor.clone(),
            )
            .unwrap();
        }
        assert_eq!(db.get_tip_info().unwrap().1, chain[LEN - 1].hash);
        let plan = db.switch_to_fork(&above[1], true).expect("it connects");
        assert_eq!((plan.rollback, plan.apply), (vec![], above.clone()));
        assert_eq!(db.get_tip_info().unwrap().1, above[1]);
    }

    /// A read that fails is no proof of damage: the start fails and every file is
    /// as it was, whichever file it is and although another chunk IS damaged.
    #[test]
    fn a_failed_read_changes_no_file() {
        let (dir, chain) = stored(false);
        damage(dir.path(), &chain, 13);
        let before = files(dir.path());
        for code in [libc::EMFILE, libc::ENFILE, libc::EACCES, libc::EIO] {
            for chunk in 0..5 {
                for extension in ["chunk", "secondary"] {
                    let path = chunk_file(dir.path(), chunk, extension);
                    FAIL_READ.with(|f| *f.borrow_mut() = Some((path.clone(), code)));
                    let error = open(dir.path()).err();
                    FAIL_READ.with(|f| *f.borrow_mut() = None);
                    assert!(
                        matches!(error, Some(ImmutableDBError::CannotCheck { chunk: c, .. }) if c == chunk),
                        "{path:?} {code}: {error:?}"
                    );
                    assert_eq!(files(dir.path()), before, "{path:?} {code}");
                }
            }
        }
        // The marker of an older version stays as it is too, so the next start begins the
        // check again.
        let marker = dir.path().join(CLEAN_MARKER);
        std::fs::write(&marker, b"").unwrap();
        FAIL_READ.with(|f| *f.borrow_mut() = Some((chunk_file(dir.path(), 4, "chunk"), libc::EIO)));
        let error = open(dir.path()).err();
        FAIL_READ.with(|f| *f.borrow_mut() = None);
        assert!(matches!(
            error,
            Some(ImmutableDBError::CannotCheck { chunk: 4, .. })
        ));
        assert_eq!(std::fs::read(&marker).unwrap(), b"");
        std::fs::remove_file(&marker).unwrap();
        assert_eq!(files(dir.path()), before);
        // The same with the file system's own error.
        let path = chunk_file(dir.path(), 2, "secondary");
        let index = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(open(dir.path()).is_err());
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, index).unwrap();
        assert_eq!(files(dir.path()), before);
        assert_holds(&open(dir.path()).unwrap(), &chain, 13);
    }

    /// The same for the last chunk after a clean stop: its index was once taken for
    /// missing when it could not be looked up, and the chunk set aside for it.
    #[test]
    fn an_unreadable_index_of_the_last_chunk_is_not_a_missing_one() {
        let (dir, _) = stored(true);
        let path = chunk_file(dir.path(), 4, "secondary");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let before = files(dir.path());
        assert!(open(dir.path()).is_err());
        assert_eq!(files(dir.path()), before);
    }

    /// The chunk files are the source of truth: a missing, torn or changed index is
    /// written again and no block is lost, with the marker or without it.
    #[test]
    fn a_damaged_index_is_rebuilt_from_the_blocks() {
        type Edit = fn(&mut Vec<u8>);
        let edits: [(&str, Edit); 6] = [
            ("torn", |i| i.truncate(SECONDARY_ENTRY_SIZE + 9)),
            ("empty", |i| i.clear()),
            ("offset", |i| i[SECONDARY_ENTRY_SIZE + 7] ^= 1),
            ("crc", |i| i[SECONDARY_ENTRY_SIZE + 13] ^= 1),
            ("hash", |i| i[SECONDARY_ENTRY_SIZE + 20] ^= 1),
            ("slot", |i| i[SECONDARY_ENTRY_SIZE + 55] ^= 1),
        ];
        for chunk in [0, 2] {
            let (dir, chain) = stored(false);
            let whole = files(dir.path());
            let path = chunk_file(dir.path(), chunk, "secondary");
            std::fs::remove_file(&path).unwrap();
            assert_holds(&open(dir.path()).unwrap(), &chain, LEN);
            for (what, edit) in &edits {
                let mut index = whole[&format!("{chunk:05}.secondary")].clone();
                edit(&mut index);
                std::fs::write(&path, index).unwrap();
                assert_holds(&open(dir.path()).unwrap(), &chain, LEN);
                for (name, data) in &whole {
                    if !name.ends_with(".meta") && name.starts_with('0') {
                        assert_eq!(files(dir.path()).get(name), Some(data), "{what}: {name}");
                    }
                }
            }
        }
        // With the marker, what the look over the indexes finds is settled the same way.
        let (dir, chain) = stored(true);
        std::fs::remove_file(chunk_file(dir.path(), 2, "secondary")).unwrap();
        assert_holds(&open(dir.path()).unwrap(), &chain, LEN);
    }

    /// A block whose index entry is lost must be proven: a changed body is damage
    /// also when no CRC32 says so.
    #[test]
    fn a_damaged_block_without_an_index_is_found() {
        for n in 0..LEN {
            let (dir, chain) = stored(false);
            damage(dir.path(), &chain, n);
            std::fs::remove_file(chunk_file(dir.path(), chain[n].slot / CHUNK, "secondary"))
                .unwrap();
            assert_holds(&open(dir.path()).unwrap(), &chain, n);
        }
    }

    /// A chunk that is missing, or that does not follow the one before it, ends the
    /// chain there, with the marker or without it.
    #[test]
    fn the_chain_is_cut_at_a_gap() {
        for clean in [false, true] {
            for extensions in [&["chunk", "secondary", "primary"][..], &["chunk"][..]] {
                let (dir, chain) = stored(clean);
                for extension in extensions {
                    std::fs::remove_file(chunk_file(dir.path(), 2, extension)).unwrap();
                }
                let mut db = open(dir.path()).unwrap();
                assert_holds(&db, &chain, 6);
                append(&mut db, &chain[6..]);
                assert_holds(&db, &chain, LEN);
            }
        }
    }

    /// Versions up to v2.8.0 could leave blocks out of the chain they stored, after a
    /// Mithril import for example. Files, indexes, checksums and `tip.meta` are all in
    /// order, and a clean stop left an empty marker. The first start finds the gap all
    /// the same and ends at the block before it, with that block's number; the rest can
    /// be stored again. So does a start without a marker, and with this version's marker
    /// one that finds the gap between two chunks. No start is refused.
    #[test]
    fn a_gap_left_by_an_older_version_is_cut_at_the_first_start() {
        // Three blocks to a chunk; the last chunk holds 12 to 14.
        let gaps = [
            ("inside a chunk", 4..5, false),
            ("the end of a chunk", 4..6, true),
            ("the last block of a chunk", 5..6, true),
            ("the first block of a chunk", 6..7, true),
            ("both sides of a border", 5..7, true),
            ("a whole chunk", 3..6, true),
            ("two whole chunks", 3..9, true),
            ("over two chunks", 5..10, true),
            ("inside the last chunk", 13..14, false),
            ("the last block before the last chunk", 11..12, true),
            ("the first block of the last chunk", 12..13, true),
            ("both sides of the last border", 11..13, true),
            ("the whole chunk before the last", 9..12, true),
            ("over two chunks into the last", 8..13, true),
        ];
        let chain = chain();
        let number = |b: &Stored| {
            let (_, number, _) = dugite_serialization::extract_block_identity(&b.cbor).unwrap();
            number.0
        };
        let of_the_whole_chain = chunk_files(stored(true).0.path());
        let store = |db: &mut ImmutableDB, blocks: &[Stored]| {
            for b in blocks {
                db.append_block(b.slot, number(b), &b.hash, &b.cbor, false)
                    .unwrap();
            }
        };
        for (what, gone, between_chunks) in gaps {
            let dir = tempfile::tempdir().unwrap();
            let mut db = open(dir.path()).unwrap();
            store(&mut db, &chain[..gone.start]);
            store(&mut db, &chain[gone.end..]);
            db.flush().unwrap();
            drop(db);
            let with_the_gap = files(dir.path());
            for vouched_for_by in ["an older version", "nobody", "this version"] {
                let in_the_last = gone.end > 12;
                if vouched_for_by == "this version" && !between_chunks && !in_the_last {
                    // Its marker says that the blocks were checked. The last chunk is
                    // checked at every start.
                    continue;
                }
                let what = format!("{what} is gone, vouched for by {vouched_for_by}");
                let dir = dir_with(&with_the_gap);
                assert!(dir.path().join("tip.meta").exists(), "control");
                let marker = dir.path().join(CLEAN_MARKER);
                let of_this_version = std::fs::read(&marker).unwrap();
                assert!(!of_this_version.is_empty(), "control");
                match vouched_for_by {
                    "an older version" => std::fs::write(&marker, b"").unwrap(),
                    "nobody" => std::fs::remove_file(&marker).unwrap(),
                    _ => {}
                }

                let mut opened = None;
                let log = logged(|| opened = Some(open(dir.path())));
                let mut db = opened.unwrap().unwrap_or_else(|e| panic!("{what}: {e}"));
                let at_the_last = gone.end > 11 && between_chunks;
                let reason = if at_the_last && vouched_for_by == "this version" {
                    "does not chain onto the previous chunk"
                } else {
                    "there is a gap"
                };
                assert!(log.contains(reason), "{what}: {log}");
                assert_holds(&db, &chain, gone.start);
                assert_eq!(db.tip_block_no(), number(&chain[gone.start - 1]), "{what}");
                assert!(!marker.exists(), "{what}");

                store(&mut db, &chain[gone.start..]);
                assert_holds(&db, &chain, LEN);
                db.flush().unwrap();
                drop(db);
                assert_eq!(std::fs::read(&marker).unwrap(), of_this_version, "{what}");
                assert_eq!(chunk_files(dir.path()), of_the_whole_chain, "{what}");
                let mut opened = None;
                let log = logged(|| opened = Some(open(dir.path()).unwrap()));
                assert_holds(&opened.unwrap(), &chain, LEN);
                assert!(
                    !log.contains("checking every stored block"),
                    "{what}: {log}"
                );
            }
        }
    }

    /// Byron blocks in three epochs of [`CHUNK`] slots, two of which begin with a
    /// boundary block (EBB): it has the slot of the block after it and the number of
    /// the block before it. Made of real blocks, with this chain's parents, slots and
    /// numbers.
    fn chain_with_ebbs() -> Vec<Stored> {
        let fixture = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/preprod_chunk0/blocks.txt"
        );
        let real: Vec<Vec<u8>> = std::fs::read_to_string(fixture)
            .unwrap()
            .lines()
            .take(2)
            .map(|line| {
                let hex = line.split_once(' ').unwrap().1;
                (0..hex.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                    .collect()
            })
            .collect();
        let find = |cbor: &[u8], what: &[u8]| {
            let mut at = cbor.windows(what.len()).enumerate();
            at.find(|(_, w)| *w == what).expect("the field").0
        };
        let mut parent = genesis();
        // Epoch, slot in it (`None`: the EBB), block number.
        [
            (0, Some(1), 1),
            (0, Some(2), 2),
            (1, None, 2),
            (1, Some(0), 3),
            (1, Some(1), 4),
            (2, None, 4),
            (2, Some(5), 5),
        ]
        .into_iter()
        .map(|(epoch, slot, number): (u8, Option<u8>, u8)| {
            let is_ebb = slot.is_none();
            let mut cbor = real[usize::from(!is_ebb)].clone();
            // `[era, [[magic, parent, ..`
            let at = find(&cbor, &[0x01, 0x58, 0x20]) + 3;
            cbor[at..at + 32].copy_from_slice(parent.as_bytes());
            if let Some(slot) = slot {
                // `[[epoch, slot], key of 64 bytes, [number], ..`
                let at = find(&cbor, &[0x84, 0x82, 0x00, 0x02, 0x58, 0x40]) + 2;
                (cbor[at], cbor[at + 1]) = (epoch, slot);
                assert_eq!(cbor[at + 68..at + 70], [0x81, 0x01], "control");
                cbor[at + 69] = number;
            } else {
                // `[epoch, [number]]`
                let at = find(&cbor, &[0x82, 0x00, 0x81, 0x00]) + 1;
                (cbor[at], cbor[at + 2]) = (epoch, number);
            }
            let facts = read_header(&cbor, CHUNK).expect("a header");
            let at = u64::from(epoch) * CHUNK + u64::from(slot.unwrap_or(0));
            assert_eq!(
                (facts.slot, facts.is_ebb, facts.prev),
                (at, is_ebb, Some(parent)),
                "control"
            );
            assert_eq!(number_of(&cbor), u64::from(number), "control");
            parent = facts.hash;
            Stored {
                slot: at,
                hash: parent,
                cbor,
            }
        })
        .collect()
    }

    fn number_of(cbor: &[u8]) -> u64 {
        dugite_serialization::extract_block_identity(cbor)
            .unwrap()
            .1
             .0
    }

    /// A gap next to a boundary block, or the boundary block itself gone: the start
    /// keeps the blocks before it, with the number of the last one, which is not how
    /// many there are. A database without a `tip.meta`, as cardano-node and Mithril
    /// write it, gets the same number. The rest can be stored again.
    #[test]
    fn a_gap_next_to_a_boundary_block_is_cut_with_the_right_tip_number() {
        let store = |db: &mut ImmutableDB, blocks: &[Stored]| {
            for b in blocks {
                let ebb = crate::chain_db::is_byron_ebb_envelope(&b.cbor);
                db.append_block(b.slot, number_of(&b.cbor), &b.hash, &b.cbor, ebb)
                    .unwrap();
            }
        };
        let chain = chain_with_ebbs();
        let whole = tempfile::tempdir().unwrap();
        let mut db = open(whole.path()).unwrap();
        store(&mut db, &chain);
        db.flush().unwrap();
        drop(db);
        let whole = chunk_files(whole.path());

        for (what, gone) in [
            ("the block before an EBB", 1..2),
            ("an EBB", 2..3),
            ("the block after an EBB", 3..4),
            ("both blocks around an EBB, and it", 1..4),
            ("the block before the last EBB", 4..5),
            ("the last EBB", 5..6),
        ] {
            for tip_meta in [true, false] {
                let what = format!("{what} is gone, tip.meta: {tip_meta}");
                let dir = tempfile::tempdir().unwrap();
                let mut db = open(dir.path()).unwrap();
                store(&mut db, &chain[..gone.start]);
                store(&mut db, &chain[gone.end..]);
                db.flush().unwrap();
                drop(db);
                std::fs::remove_file(dir.path().join(CLEAN_MARKER)).unwrap();
                if !tip_meta {
                    std::fs::remove_file(dir.path().join("tip.meta")).unwrap();
                }

                let mut db = open(dir.path()).unwrap_or_else(|e| panic!("{what}: {e}"));
                assert_holds(&db, &chain, gone.start);
                let tip = &chain[gone.start - 1];
                assert_eq!(db.tip_slot(), tip.slot, "{what}");
                assert_eq!(db.tip_block_no(), number_of(&tip.cbor), "{what}");
                store(&mut db, &chain[gone.start..]);
                assert_holds(&db, &chain, chain.len());
                db.flush().unwrap();
                drop(db);
                assert_eq!(chunk_files(dir.path()), whole, "{what}");
                let db = open(dir.path()).unwrap();
                assert_holds(&db, &chain, chain.len());
                assert_eq!(db.tip_block_no(), 5, "{what}");
            }
        }
    }

    /// A session is killed in a chunk that begins with a boundary block, and the next
    /// one begins with the chunk after it: that chunk gets the primary index it has when
    /// one session writes all, with the boundary block in the slot before the first.
    #[test]
    fn a_killed_session_leaves_the_right_primary_index_of_a_chunk_with_an_ebb() {
        let store = |db: &mut ImmutableDB, blocks: &[Stored]| {
            for b in blocks {
                let ebb = crate::chain_db::is_byron_ebb_envelope(&b.cbor);
                db.append_block(b.slot, number_of(&b.cbor), &b.hash, &b.cbor, ebb)
                    .unwrap();
            }
        };
        let chain = chain_with_ebbs();
        let whole = tempfile::tempdir().unwrap();
        let mut db = open(whole.path()).unwrap();
        store(&mut db, &chain);
        db.flush().unwrap();
        drop(db);

        // Chunk 1 is blocks 2 to 4. The stop before the kill: none, or after its EBB.
        for stopped_after in [None, Some(3)] {
            let dir = tempfile::tempdir().unwrap();
            let mut db = open(dir.path()).unwrap();
            store(&mut db, &chain[..stopped_after.unwrap_or(0)]);
            if stopped_after.is_some() {
                db.flush().unwrap();
            }
            store(&mut db, &chain[stopped_after.unwrap_or(0)..5]);
            drop(db);
            let index = |dir: &Path| std::fs::read(chunk_file(dir, 1, "primary")).ok();
            assert_eq!(index(dir.path()).is_some(), stopped_after.is_some());
            assert_ne!(index(dir.path()), index(whole.path()), "control");

            let mut db = open(dir.path()).unwrap();
            store(&mut db, &chain[5..]);
            db.flush().unwrap();
            drop(db);
            let (files, whole) = (chunk_files(dir.path()), chunk_files(whole.path()));
            assert!(files == whole, "stopped after {stopped_after:?}");
        }
    }

    /// Every start removes the empty chunks after the last block, or the next block, which
    /// belongs below them, could not be stored. A chunk that cannot be read is not empty.
    #[test]
    fn empty_chunks_after_the_last_block_are_removed() {
        // The last block is in chunk 2, and so is the next one.
        for (kept, empty) in [(0, 0..=4), (8, 3..=4)] {
            let (dir, chain) = stored_until(kept);
            for chunk in empty {
                for extension in ["primary", "secondary", "chunk"] {
                    std::fs::write(chunk_file(dir.path(), chunk, extension), b"").unwrap();
                }
            }
            let _ = std::fs::remove_file(dir.path().join(CLEAN_MARKER));
            let before = files(dir.path());
            for extension in ["chunk", "secondary"] {
                let path = chunk_file(dir.path(), 3, extension);
                FAIL_READ.with(|f| *f.borrow_mut() = Some((path, libc::EIO)));
                let error = open(dir.path()).err();
                FAIL_READ.with(|f| *f.borrow_mut() = None);
                assert!(
                    matches!(error, Some(ImmutableDBError::CannotCheck { chunk: 3, .. })),
                    "{extension}: {error:?}"
                );
                assert_eq!(files(dir.path()), before, "{extension}");
            }

            let mut db = open(dir.path()).unwrap();
            assert_holds(&db, &chain, kept);
            assert!(!chunk_file(dir.path(), 3, "chunk").exists(), "{kept}");
            append(&mut db, &chain[kept..]);
            assert_holds(&db, &chain, LEN);
        }
    }

    /// The start that sets the last chunk aside and removes the empty ones before it,
    /// interrupted at each change to the files: the next start keeps the blocks before
    /// the gap, and with the missing blocks stored again the files are those of a
    /// database that never had one.
    #[test]
    fn an_interrupted_set_aside_is_finished_by_the_next_start() {
        let (whole, chain) = stored(true);
        let dir = tempfile::tempdir().unwrap();
        let mut db = open(dir.path()).unwrap();
        append(&mut db, &chain[..8]);
        // Block 8 is in chunk 2; chunk 3 is empty; 13 and 14 are in chunk 4.
        append(&mut db, &chain[13..]);
        db.flush().unwrap();
        drop(db);
        let with_the_gap = files(dir.path());
        for vouched_for in [true, false] {
            let mut step = 0;
            loop {
                let dir = dir_with(&with_the_gap);
                if !vouched_for {
                    std::fs::remove_file(dir.path().join(CLEAN_MARKER)).unwrap();
                }
                FAIL_CHANGE.with(|f| *f.borrow_mut() = Some((step, libc::EIO)));
                let interrupted = open(dir.path()).is_err();
                FAIL_CHANGE.with(|f| *f.borrow_mut() = None);

                let mut db = open(dir.path()).unwrap();
                assert_holds(&db, &chain, 8);
                append(&mut db, &chain[8..]);
                assert_holds(&db, &chain, LEN);
                db.flush().unwrap();
                drop(db);
                assert_eq!(chunk_files(dir.path()), chunk_files(whole.path()), "{step}");
                if !interrupted {
                    break;
                }
                step += 1;
            }
            assert!(step >= 6, "each file is a change: {step}");
        }
    }

    /// Between the last block and the chunk set aside, only empty chunks are removed.
    #[test]
    fn a_chunk_before_the_tail_that_cannot_be_read_stays() {
        let (dir, chain) = stored_until(8);
        let mut db = open(dir.path()).unwrap();
        append(&mut db, &chain[13..]);
        db.flush().unwrap();
        drop(db);
        let path = chunk_file(dir.path(), 3, "chunk");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let before = files(dir.path());
        assert!(open(dir.path()).is_err());
        assert_eq!(files(dir.path()), before);
        assert!(path.is_dir());
    }

    /// A marker that cannot be read is an error, not a missing one, and changes nothing.
    #[test]
    fn a_marker_that_cannot_be_read_refuses_the_start() {
        let (dir, _) = stored(true);
        let marker = dir.path().join(CLEAN_MARKER);
        std::fs::remove_file(&marker).unwrap();
        std::fs::create_dir(&marker).unwrap();
        let before = files(dir.path());
        assert!(open(dir.path()).is_err());
        assert_eq!(files(dir.path()), before);
    }

    /// The marker of another version costs one check, not one at every start, and no
    /// block of a chain without a gap.
    #[test]
    fn the_marker_of_another_version_costs_one_check() {
        let (dir, chain) = stored(true);
        for content in ["", "1", "3"] {
            std::fs::write(dir.path().join(CLEAN_MARKER), content).unwrap();
            for checked in [true, false] {
                let mut opened = None;
                let log = logged(|| opened = Some(open(dir.path()).unwrap()));
                let mut db = opened.unwrap();
                assert_holds(&db, &chain, LEN);
                for message in ["checking every stored block", "by another version"] {
                    assert_eq!(log.contains(message), checked, "{message}: {log}");
                }
                db.flush().unwrap();
            }
        }
    }

    /// The operator is told how much goes, and to import again if that is more than an
    /// epoch, 20 chunks.
    #[test]
    fn a_cut_names_its_slots_and_the_faster_way() {
        for (chunks_apart, damaged, import) in [(1, 3, false), (2, 3, true), (2, 5, false)] {
            let dir = tempfile::tempdir().unwrap();
            let chain = chain_at(|n| n * chunks_apart * CHUNK + 10);
            let mut db = open(dir.path()).unwrap();
            append(&mut db, &chain);
            drop(db);
            let path = chunk_file(dir.path(), chain[damaged].slot / CHUNK, "chunk");
            let mut data = std::fs::read(&path).unwrap();
            let last = data.len() - 1;
            data[last - 20] ^= 1;
            std::fs::write(&path, data).unwrap();
            let log = logged(|| assert_holds(&open(dir.path()).unwrap(), &chain, damaged));
            let line = log.lines().find(|l| l.contains("DAMAGED")).expect(&log);
            for field in [
                format!("from_slot={}", chain[damaged].slot),
                format!("to_slot={}", chain[LEN - 1].slot),
                format!("blocks_removed={}", LEN - damaged),
            ] {
                assert!(line.contains(&field), "{field}: {line}");
            }
            assert_eq!(line.contains("mithril-import"), import, "{line}");
        }
    }

    /// Without the first chunk nothing could be kept: that is left to the operator.
    #[test]
    fn a_missing_first_chunk_changes_no_file() {
        let (dir, _) = stored(false);
        std::fs::remove_file(chunk_file(dir.path(), 0, "chunk")).unwrap();
        let before = files(dir.path());
        assert!(matches!(
            open(dir.path()),
            Err(ImmutableDBError::InconsistentChunk { chunk: 0, .. })
        ));
        assert_eq!(files(dir.path()), before);
    }

    /// What a kill leaves at the end of the last chunk is removed, and no block.
    /// The same bytes at the end of an older chunk are no gap: the next chunk
    /// follows the last block before them.
    #[test]
    fn an_unfinished_write_costs_no_block() {
        for chunk in [1, 4] {
            let (dir, chain) = stored(false);
            let path = chunk_file(dir.path(), chunk, "chunk");
            let mut data = std::fs::read(&path).unwrap();
            data.extend_from_slice(&chain[0].cbor[..500]);
            std::fs::write(&path, data).unwrap();
            let found = validate(dir.path(), CHUNK, &[], shelley_body_check).unwrap();
            assert!(
                found
                    .cut
                    .is_none_or(|c| c.unfinished_write && c.blocks == 0),
                "chunk {chunk}"
            );
            assert_holds(&open(dir.path()).unwrap(), &chain, LEN);
        }
    }

    /// A full disk, a read-only file system or a kill at any point of the cut, and
    /// once more at a point of the next start's: the start after that finishes the
    /// job, and no block before the damage is lost on the way. The second point is
    /// every one if `every_second`, for the harm with the most steps, and else the
    /// same as the first.
    fn an_interrupted_cut_is_finished_by_the_next_start(
        (clean, every_second): (bool, bool),
        kept: usize,
        code: i32,
        harm: fn(&Path, &[Stored]),
    ) {
        let interrupted = |dir: &Path, after: usize| {
            FAIL_CHANGE.with(|f| *f.borrow_mut() = Some((after, code)));
            let opened = open(dir);
            FAIL_CHANGE.with(|f| *f.borrow_mut() = None);
            opened.is_err()
        };
        let (harmed, chain) = stored(clean);
        harm(harmed.path(), &chain);
        let harmed = files(harmed.path());
        // A start depends on the files alone, and most pairs of points leave the same files as
        // another pair. Each start costs a dozen disk syncs, so those are not tried twice.
        let mut finished = BTreeSet::new();
        let mut appended = BTreeSet::new();
        let mut stopped = BTreeSet::new();
        let mut first = 0;
        loop {
            let dir = dir_with(&harmed);
            if !interrupted(dir.path(), first) {
                break;
            }
            // The marker goes with the first change.
            let has_marker = dir.path().join(CLEAN_MARKER).exists();
            assert_eq!(has_marker, clean && first == 0, "{first}");
            let once = files(dir.path());
            first += 1;
            let mut second = if every_second { 0 } else { first - 1 };
            if every_second && !stopped.insert(once.clone()) {
                continue;
            }
            loop {
                let dir = dir_with(&once);
                let again = interrupted(dir.path(), second);
                let left = files(dir.path());
                let and_append = second == first - 1 && appended.insert(left.clone());
                if finished.insert(left) || and_append {
                    let mut db = open(dir.path()).unwrap();
                    assert_holds(&db, &chain, kept);
                    if and_append {
                        append(&mut db, &chain[kept..]);
                        assert_holds(&db, &chain, LEN);
                    }
                }
                if !again || !every_second {
                    break;
                }
                second += 1;
            }
        }
        assert!(first > 3, "control: {first} changes");
    }

    #[test]
    fn an_interrupted_cut_is_finished_by_the_next_start_at_the_first_block_of_the_chain() {
        an_interrupted_cut_is_finished_by_the_next_start(
            (false, false),
            0,
            libc::EIO,
            |dir, chain| damage(dir, chain, 0),
        );
    }

    #[test]
    fn an_interrupted_cut_is_finished_by_the_next_start_at_a_block() {
        an_interrupted_cut_is_finished_by_the_next_start(
            (false, false),
            7,
            libc::ENOSPC,
            |dir, chain| damage(dir, chain, 7),
        );
    }

    #[test]
    fn an_interrupted_cut_is_finished_by_the_next_start_at_the_first_block_of_a_chunk() {
        an_interrupted_cut_is_finished_by_the_next_start(
            (false, false),
            6,
            libc::EROFS,
            |dir, chain| damage(dir, chain, 6),
        );
    }

    #[test]
    fn an_interrupted_cut_is_finished_by_the_next_start_at_a_missing_chunk() {
        an_interrupted_cut_is_finished_by_the_next_start(
            (false, false),
            6,
            libc::ENOSPC,
            |dir, _| std::fs::remove_file(chunk_file(dir, 2, "chunk")).unwrap(),
        );
    }

    #[test]
    fn an_interrupted_cut_is_finished_by_the_next_start_at_a_missing_chunk_after_a_clean_stop() {
        an_interrupted_cut_is_finished_by_the_next_start((true, false), 6, libc::EIO, |dir, _| {
            std::fs::remove_file(chunk_file(dir, 2, "chunk")).unwrap()
        });
    }

    #[test]
    fn an_interrupted_cut_is_finished_by_the_next_start_at_a_block_with_an_older_index() {
        an_interrupted_cut_is_finished_by_the_next_start(
            (false, true),
            7,
            libc::EROFS,
            |dir, chain| {
                damage(dir, chain, 7);
                std::fs::remove_file(chunk_file(dir, 0, "secondary")).unwrap();
            },
        );
    }

    #[test]
    fn an_interrupted_cut_is_finished_by_the_next_start_at_a_gap_left_by_an_older_version() {
        an_interrupted_cut_is_finished_by_the_next_start((true, false), 6, libc::EIO, |dir, _| {
            std::fs::write(chunk_file(dir, 2, "chunk"), b"").unwrap();
            std::fs::write(chunk_file(dir, 2, "secondary"), b"").unwrap();
            std::fs::write(dir.join(CLEAN_MARKER), b"").unwrap();
        });
    }

    /// The last block has no block after it that names it. Without its index entry
    /// too, nothing proves its header, and it is cut; with one of the two, it stays.
    #[test]
    fn the_last_block_needs_its_index_entry() {
        type Edit = fn(&mut Vec<u8>);
        const LAST: usize = 2 * SECONDARY_ENTRY_SIZE;
        let edits: [(&str, usize, Edit); 5] = [
            ("no index", LEN - 1, |i| i.clear()),
            ("no entry", LEN - 1, |i| i.truncate(LAST)),
            ("crc and hash", LEN - 1, |i| {
                i[LAST + 13] ^= 1;
                i[LAST + 20] ^= 1;
            }),
            ("crc", LEN, |i| i[LAST + 13] ^= 1),
            ("hash", LEN, |i| i[LAST + 20] ^= 1),
        ];
        for (what, kept, edit) in edits {
            let (dir, chain) = stored(false);
            let path = chunk_file(dir.path(), 4, "secondary");
            let mut index = std::fs::read(&path).unwrap();
            edit(&mut index);
            std::fs::write(&path, index).unwrap();
            let db = open(dir.path()).unwrap();
            assert_eq!(db.total_blocks(), kept as u64, "{what}");
            assert_holds(&db, &chain, kept);
        }
    }

    /// The last bytes of the last index entry are lost: slot and hash are zeros, while
    /// the CRC32 still fits the block. The entry is built again from the block, after a
    /// clean stop too, and the block is found by its hash. If the CRC32 is lost as well,
    /// nothing proves the last block, and it is cut.
    #[test]
    fn a_lost_end_of_the_last_index_entry_is_built_again() {
        for clean in [true, false] {
            for (lost, kept) in [(1, LEN), (8, LEN), (9, LEN), (40, LEN), (44, LEN - 1)] {
                let what = format!("clean={clean}, {lost} bytes");
                let (dir, chain) = stored(clean);
                let path = chunk_file(dir.path(), 4, "secondary");
                let whole = std::fs::read(&path).unwrap();
                let mut index = whole.clone();
                let from = index.len() - lost;
                index[from..].fill(0);
                assert_ne!(index, whole, "control: {what}");
                std::fs::write(&path, index).unwrap();

                let mut db = open(dir.path()).unwrap();
                assert_holds(&db, &chain, kept);
                assert_eq!(db.tip_slot(), chain[kept - 1].slot, "{what}");
                append(&mut db, &chain[kept..]);
                db.flush().unwrap();
                drop(db);
                assert_eq!(std::fs::read(&path).unwrap(), whole, "{what}");
                assert_holds(&open(dir.path()).unwrap(), &chain, LEN);
            }
        }
    }

    /// Also in a database whose chunk numbers are not those of the slots, as dugite
    /// wrote it once: here chunk 4 has the number 5.
    #[test]
    fn a_lost_end_of_an_index_entry_is_built_again_under_an_old_chunk_number() {
        for clean in [true, false] {
            for lost in [0, 8, 40] {
                let (dir, chain) = stored(clean);
                for extension in ["chunk", "secondary", "primary"] {
                    let from = chunk_file(dir.path(), 4, extension);
                    if from.exists() {
                        std::fs::rename(&from, chunk_file(dir.path(), 5, extension)).unwrap();
                    }
                }
                let path = chunk_file(dir.path(), 5, "secondary");
                let whole = std::fs::read(&path).unwrap();
                let mut index = whole.clone();
                let from = index.len() - lost;
                index[from..].fill(0);
                std::fs::write(&path, index).unwrap();
                let found = validate(dir.path(), CHUNK, &[], shelley_body_check).unwrap();
                assert_eq!(found.is_intact(), lost == 0, "{lost} bytes");
                assert_holds(&open(dir.path()).unwrap(), &chain, LEN);
                assert_eq!(std::fs::read(&path).unwrap(), whole, "{lost} bytes");
            }
        }
    }

    /// A clean start reads the last chunk once and changes no file.
    #[test]
    fn a_clean_start_changes_no_file() {
        let (dir, chain) = stored(true);
        let before = files(dir.path());
        assert_holds(&open(dir.path()).unwrap(), &chain, LEN);
        assert_eq!(files(dir.path()), before);
    }

    /// A block that is gone from the middle of a chunk is found also when the index
    /// is gone, or fits the bytes that are left: each block names the one before.
    /// Without the index, nothing names the block before the gap, and it goes too.
    #[test]
    fn a_missing_block_is_not_hidden_by_the_index() {
        // In the last chunk after a clean stop too.
        for (gone, index_fits, clean) in [
            (7, false, false),
            (7, true, false),
            (4, false, false),
            (13, true, false),
            (13, true, true),
        ] {
            let (dir, chain) = stored(clean);
            let chunk = chain[gone].slot / CHUNK;
            let path = chunk_file(dir.path(), chunk, "chunk");
            let blocks: Vec<&Stored> = chain
                .iter()
                .enumerate()
                .filter(|(n, b)| *n != gone && b.slot / CHUNK == chunk)
                .map(|(_, b)| b)
                .collect();
            let data: Vec<u8> = blocks.iter().flat_map(|b| b.cbor.clone()).collect();
            std::fs::write(&path, data).unwrap();
            let index = path.with_extension("secondary");
            if index_fits {
                let old = std::fs::read(&index).unwrap();
                let at = gone % 3 * SECONDARY_ENTRY_SIZE;
                let mut new = [&old[..at], &old[at + SECONDARY_ENTRY_SIZE..]].concat();
                new[at..at + 8].copy_from_slice(&old[at..at + 8]);
                std::fs::write(&index, new).unwrap();
            } else {
                std::fs::remove_file(&index).unwrap();
            }
            let cut = validate(dir.path(), CHUNK, &[], shelley_body_check)
                .unwrap()
                .cut
                .expect("a cut");
            let (kept, reason) = if index_fits {
                (gone, "gap")
            } else {
                (gone - 1, "names its header")
            };
            assert!(cut.reason.contains(reason), "{}", cut.reason);
            assert_holds(&open(dir.path()).unwrap(), &chain, kept);
        }
    }

    /// An import that proved every file leaves the marker, and the first start does
    /// not check them again; the marker is written last.
    #[test]
    fn an_import_that_verified_everything_is_clean() {
        let (dir, chain) = stored(false);
        crate::immutable_db::mark_verified_import(dir.path()).unwrap();
        damage(dir.path(), &chain, 4);
        assert_eq!(open(dir.path()).unwrap().total_blocks(), LEN as u64);
        assert!(crate::immutable_db::mark_verified_import(&dir.path().join("nowhere")).is_err());
    }

    /// The first blocks of the chain are gone, and only the index says so.
    #[test]
    fn an_emptied_first_chunk_changes_no_file() {
        let (dir, _) = stored(false);
        std::fs::write(chunk_file(dir.path(), 0, "chunk"), b"").unwrap();
        let before = files(dir.path());
        assert!(matches!(
            open(dir.path()),
            Err(ImmutableDBError::InconsistentChunk { chunk: 0, .. })
        ));
        assert_eq!(files(dir.path()), before);
    }

    /// Slots without blocks leave empty chunks, which are no gap in the chain.
    #[test]
    fn an_empty_chunk_is_no_gap() {
        let dir = tempfile::tempdir().unwrap();
        let mut chain = chain();
        // Chunks 0, 1 and then 4: the blocks between are taken out by relinking.
        chain.truncate(6);
        let mut db = open(dir.path()).unwrap();
        append(&mut db, &chain[..3]);
        drop(db);
        let mut db = open(dir.path()).unwrap();
        append(&mut db, &chain[3..]);
        drop(db);
        // Move chunk 1 to chunk 3, with empty chunks 1 and 2 before it.
        for extension in ["chunk", "secondary", "primary"] {
            let from = chunk_file(dir.path(), 1, extension);
            if from.exists() {
                std::fs::rename(&from, chunk_file(dir.path(), 3, extension)).unwrap();
            }
        }
        for chunk in [1, 2] {
            std::fs::write(chunk_file(dir.path(), chunk, "chunk"), b"").unwrap();
            std::fs::write(chunk_file(dir.path(), chunk, "secondary"), b"").unwrap();
        }
        let found = validate(dir.path(), CHUNK, &[], shelley_body_check).unwrap();
        assert_eq!((found.cut, found.blocks), (None, 6));
    }

    /// A wrong chunk size (another network's genesis) is refused before any check.
    #[test]
    fn another_chunk_size_changes_no_file() {
        let (dir, _) = stored(false);
        let before = files(dir.path());
        assert!(ImmutableDB::open_for_writing(dir.path(), CHUNK * 2).is_err());
        assert_eq!(files(dir.path()), before);
    }

    /// The marker stays until the first write, so a start that is stopped or killed
    /// does not make the next one check everything; from that write on, a kill leaves
    /// none. A clean stop writes it, and it goes again with the next write.
    #[test]
    fn the_marker_goes_with_the_first_write() {
        let (dir, chain) = stored(true);
        let marker = dir.path().join(CLEAN_MARKER);
        let next = |n: u64| {
            (
                LEN as u64 / 3 * CHUNK + n,
                Hash32::from_bytes([n as u8; 32]),
            )
        };
        let mut db = open(dir.path()).unwrap();
        assert_holds(&db, &chain, LEN);
        assert!(marker.exists(), "nothing was written");
        // A refused block is not written.
        assert!(db.append_block(1, 1, &next(1).1, b"old", false).is_err());
        assert!(marker.exists());
        for n in [1, 2] {
            let (slot, hash) = next(n);
            db.append_block(slot, 99, &hash, b"new", false).unwrap();
            assert!(!marker.exists(), "append {n}");
            db.flush().unwrap();
            assert!(marker.exists(), "clean stop {n}");
        }
    }

    /// A repair is a write too, also the one of the last chunk that a start with the
    /// marker makes.
    #[test]
    fn the_marker_goes_before_a_repair() {
        let (dir, chain) = stored(true);
        damage(dir.path(), &chain, 14);
        let db = open(dir.path()).unwrap();
        assert_holds(&db, &chain, 14);
        assert!(!dir.path().join(CLEAN_MARKER).exists());
        for harm in ["secondary", "chunk"] {
            let (dir, _) = stored(true);
            std::fs::remove_file(chunk_file(dir.path(), 2, harm)).unwrap();
            open(dir.path()).unwrap();
            assert!(!dir.path().join(CLEAN_MARKER).exists(), "{harm}");
        }
    }

    /// The same for what a start with the marker does to the last chunk alone, also if
    /// it is interrupted: a chunk without its index is set aside, an empty one goes.
    #[test]
    fn the_marker_goes_before_the_last_chunk() {
        type Harm = fn(&Path);
        let harms: [(&str, usize, Harm); 3] = [
            ("no index", LEN - 3, |dir| {
                std::fs::remove_file(chunk_file(dir, 4, "secondary")).unwrap()
            }),
            ("no data", LEN - 3, |dir| {
                std::fs::write(chunk_file(dir, 4, "chunk"), b"").unwrap()
            }),
            ("an empty new chunk", LEN, |dir| {
                std::fs::write(chunk_file(dir, 5, "chunk"), b"").unwrap()
            }),
        ];
        for (what, kept, harm) in harms {
            for interrupted in [false, true] {
                let (dir, chain) = stored(true);
                harm(dir.path());
                let marker = dir.path().join(CLEAN_MARKER);
                let before = files(dir.path());
                assert!(marker.exists(), "control");
                if interrupted {
                    FAIL_CHANGE.with(|f| *f.borrow_mut() = Some((0, libc::EIO)));
                    let opened = open(dir.path());
                    FAIL_CHANGE.with(|f| *f.borrow_mut() = None);
                    assert!(opened.is_err(), "{what}: an error ends the start");
                    assert!(!marker.exists(), "{what}: the marker went first");
                    let mut left = before.clone();
                    left.remove(CLEAN_MARKER);
                    let mut now = files(dir.path());
                    now.retain(|name, _| left.contains_key(name));
                    assert!(now == left, "{what}: nothing else was changed");
                }
                // Without the marker, the full check cuts only what nothing vouches for.
                let set_aside = what == "no index" && !interrupted;
                let kept = if what == "no index" && interrupted {
                    LEN - 1
                } else {
                    kept
                };
                assert_holds(&open(dir.path()).unwrap(), &chain, kept);
                assert!(!marker.exists(), "{what}");
                let orphan = dir.path().join("00004.chunk.orphaned");
                assert_eq!(orphan.exists(), set_aside, "{what}");
            }
        }
    }

    /// The hash index is built while the marker stands, so it gets its name when all of
    /// it is on disk: an interrupted build leaves no `hash_index.dat`, and the next start
    /// builds it.
    #[test]
    fn a_hash_index_has_its_name_only_when_it_is_whole() {
        let (dir, chain) = stored(true);
        let config = ImmutableConfig {
            index_type: crate::config::BlockIndexType::Mmap,
            ..ImmutableConfig::default()
        };
        let open = || ImmutableDB::open_for_writing_with_config(dir.path(), &config, CHUNK);
        let index = dir.path().join("hash_index.dat");
        let marker = dir.path().join(CLEAN_MARKER);
        let _ = std::fs::remove_file(&index);
        let mut steps = 0;
        loop {
            FAIL_CHANGE.with(|f| *f.borrow_mut() = Some((steps, libc::EIO)));
            let opened = open().is_ok();
            FAIL_CHANGE.with(|f| *f.borrow_mut() = None);
            if opened {
                break;
            }
            assert!(marker.exists(), "control: step {steps}");
            assert!(!index.exists(), "step {steps}");
            steps += 1;
        }
        assert!(steps >= 2, "control: before the build and before the name");
        let holds = |what: &str| {
            let db = open().unwrap();
            for block in &chain {
                assert_eq!(
                    db.get_block(&block.hash).as_ref(),
                    Some(&block.cbor),
                    "{what}"
                );
            }
        };
        holds("built");
        // An old index stays until the new one is whole.
        let (shorter, _) = stored_until(3);
        drop(ImmutableDB::open_for_writing_with_config(shorter.path(), &config, CHUNK).unwrap());
        let old = std::fs::read(shorter.path().join("hash_index.dat")).unwrap();
        std::fs::write(&index, &old).unwrap();
        for step in 0..steps {
            FAIL_CHANGE.with(|f| *f.borrow_mut() = Some((step, libc::EIO)));
            assert!(open().is_err());
            FAIL_CHANGE.with(|f| *f.borrow_mut() = None);
            assert_eq!(std::fs::read(&index).unwrap(), old, "step {step}");
        }
        holds("built again");
    }

    /// The last chunk is continued only if its files could be read: with an index taken
    /// as empty, the blocks before the new one would be lost.
    #[test]
    fn a_last_chunk_that_cannot_be_read_is_not_continued() {
        for broken in ["secondary", "chunk"] {
            let (dir, chain) = stored_until(LEN - 1);
            let mut db = open(dir.path()).unwrap();
            let file = chunk_file(dir.path(), 4, broken);
            let aside = dir.path().join("aside");
            std::fs::rename(&file, &aside).unwrap();
            if broken == "secondary" {
                // It is there, and cannot be read as a file.
                std::fs::create_dir(&file).unwrap();
            }
            let before = files(dir.path());
            let next = &chain[LEN - 1];
            let append = |db: &mut ImmutableDB| {
                db.append_block(next.slot, LEN as u64, &next.hash, &next.cbor, false)
            };
            assert!(append(&mut db).is_err(), "{broken}");
            let mut after = files(dir.path());
            // The marker goes before the append is tried.
            after.insert(CLEAN_MARKER.into(), before[CLEAN_MARKER].clone());
            assert!(after == before, "{broken}: a file was changed");
            if broken == "secondary" {
                std::fs::remove_dir(&file).unwrap();
            }
            std::fs::rename(&aside, &file).unwrap();
            append(&mut db).unwrap();
            db.flush().unwrap();
            drop(db);
            assert_holds(&open(dir.path()).unwrap(), &chain, LEN);
        }
    }

    /// The secondary index of the last chunk can be written but not read: an append must
    /// not take it for an empty one and start it over.
    #[cfg(unix)]
    #[test]
    fn a_secondary_index_that_can_only_be_written_is_not_started_over() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, chain) = stored_until(LEN - 1);
        let mut db = open(dir.path()).unwrap();
        let file = chunk_file(dir.path(), 4, "secondary");
        let before = std::fs::read(&file).unwrap();
        let mode = |mode| {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(0o200);
        if std::fs::read(&file).is_ok() {
            assert!(
                std::env::var_os("CI").is_none(),
                "CI must not run this test as root: it would check nothing"
            );
            eprintln!("not tested: this user (root?) reads files without permission");
            return;
        }
        let next = &chain[LEN - 1];
        let refused = db.append_block(next.slot, LEN as u64, &next.hash, &next.cbor, false);
        mode(0o600);
        assert!(refused.is_err());
        assert!(std::fs::read(&file).unwrap() == before, "left alone");
        db.append_block(next.slot, LEN as u64, &next.hash, &next.cbor, false)
            .unwrap();
        db.flush().unwrap();
        drop(db);
        assert_holds(&open(dir.path()).unwrap(), &chain, LEN);
    }

    /// The first block must follow the genesis of the configured network. If not,
    /// this is another network's database: it is refused and left alone.
    #[test]
    fn the_first_block_must_follow_genesis() {
        let (dir, _) = stored(false);
        let before = files(dir.path());
        let check = |parents: &[Hash32]| validate(dir.path(), CHUNK, parents, shelley_body_check);
        assert!(check(&[genesis()]).unwrap().is_intact());
        let refused = check(&[Hash32::from_bytes([8; 32])]).err();
        assert!(
            matches!(&refused, Some(ImmutableDBError::NotThisChain { chunk: 0, reason })
                if reason.contains("genesis")),
            "{refused:?}"
        );
        let opened = ImmutableDB::open_for_writing_checked(
            dir.path(),
            &ImmutableConfig::default(),
            CHUNK,
            &GenesisStart::from_parents(&[Hash32::from_bytes([8; 32])]),
            shelley_body_check,
            None,
        );
        assert!(opened.is_err());
        assert_eq!(files(dir.path()), before);

        // The ChainDB hands its genesis on.
        let db = tempfile::tempdir().unwrap();
        let immutable = db.path().join("immutable");
        std::fs::create_dir(&immutable).unwrap();
        for (name, data) in &before {
            std::fs::write(immutable.join(name), data).unwrap();
        }
        let opened = crate::chain_db::ChainDB::open_with_genesis_parents(
            db.path(),
            &ImmutableConfig::default(),
            10,
            CHUNK,
            &[Hash32::from_bytes([8; 32])],
            shelley_body_check,
        );
        let error = opened.err().expect("refused").to_string();
        assert!(error.contains("genesis configuration"), "{error}");
        assert_eq!(files(&immutable), before);
    }

    /// After a clean stop nothing else compares the first block with genesis. A database
    /// without a network marker is compared before it is opened, and nothing changes.
    #[test]
    fn a_database_without_a_marker_is_compared_with_genesis() {
        use crate::chain_db::{check_network, write_db_marker};
        let ours = GenesisStart::from_parents(&[genesis()]);
        let other = GenesisStart::from_parents(&[Hash32::from_bytes([8; 32])]);
        for clean in [true, false] {
            let (stored, _) = stored(clean);
            let db = tempfile::tempdir().unwrap();
            let immutable = db.path().join("immutable");
            let check = |genesis| check_network(db.path(), 5, genesis, CHUNK);
            assert!(check(&ours).unwrap(), "a new database");
            std::fs::create_dir(&immutable).unwrap();
            assert!(check(&ours).unwrap(), "a new database");
            for (name, data) in files(stored.path()) {
                std::fs::write(immutable.join(name), data).unwrap();
            }
            let before = files(&immutable);

            assert!(check(&ours).unwrap());
            let no_genesis = GenesisStart::default();
            assert!(!check(&no_genesis).unwrap(), "no genesis hash");
            let error = check(&other).unwrap_err().to_string();
            for named in [genesis(), other.parents[0]] {
                assert!(error.contains(&named.to_string()), "{error}");
            }
            assert!(!db.path().join("protocolMagicId").exists());
            assert_eq!(files(&immutable), before);

            // A first block that cannot be read proves neither.
            let first = chunk_file(&immutable, 0, "chunk");
            let whole = std::fs::read(&first).unwrap();
            for harmed in [&whole[..500], &b""[..]] {
                std::fs::write(&first, harmed).unwrap();
                assert!(!check(&other).unwrap());
            }
            std::fs::remove_file(&first).unwrap();
            assert!(!check(&other).unwrap());
            std::fs::write(&first, whole).unwrap();

            // With the marker the first block is not looked at, as in cardano-node.
            write_db_marker(db.path(), 5).unwrap();
            assert!(check(&other).unwrap());
            check_network(db.path(), 6, &ours, CHUNK).unwrap_err();
        }
    }

    /// The null hash is the parent of the first block of every chain that starts in Shelley
    /// or later. A chain that starts in Byron has none before its Shelley era: the check of
    /// every block and the one without a marker both refuse it there.
    #[test]
    fn a_first_block_without_a_parent_is_not_a_byron_start() {
        let dir = tempfile::tempdir().unwrap();
        let immutable = dir.path().join("immutable");
        std::fs::create_dir(&immutable).unwrap();
        let chain = chain_from(None, |n| n / 3 * CHUNK + 10 * (n % 3 + 1));
        let mut db = open(&immutable).unwrap();
        append(&mut db, &chain);
        db.flush().unwrap();
        drop(db);
        std::fs::remove_file(immutable.join(CLEAN_MARKER)).unwrap();
        let before = chunk_files(&immutable);
        let first_slot = chain[0].slot;
        for (byron_slots, refused) in [
            (0, false),
            // No block was made in the Byron era.
            (first_slot, false),
            (first_slot + 1, true),
            (4_492_800, true),
        ] {
            let start = GenesisStart {
                parents: vec![genesis()],
                byron_slots,
            };
            let every = validate_from(&immutable, CHUNK, &start, shelley_body_check, None);
            match every {
                Err(ImmutableDBError::NotThisChain { chunk: 0, .. }) if refused => {}
                Ok(found) if !refused => assert!(found.is_intact()),
                other => panic!("{byron_slots}: {:?}", other.map(|v| v.cut)),
            }
            let unmarked = crate::chain_db::check_network(dir.path(), 5, &start, CHUNK);
            match unmarked {
                Err(e) => assert!(refused && e.to_string().contains("no block"), "{e}"),
                Ok(known) => assert!(!refused && !known, "{byron_slots}: it cannot be told"),
            }
            // The ChainDB hands both on.
            let opened = crate::chain_db::ChainDB::open_with_genesis(
                dir.path(),
                &ImmutableConfig::default(),
                10,
                CHUNK,
                &start,
                shelley_body_check,
            );
            assert_eq!(opened.is_err(), refused, "{byron_slots}");
            drop(opened);
            let _ = std::fs::remove_file(immutable.join(CLEAN_MARKER));
        }
        assert_eq!(chunk_files(&immutable), before);
    }

    /// Blocks that name each other but whose slots do not increase, inside a chunk
    /// and from one to the next: refused, and nothing is changed.
    #[test]
    fn slots_that_do_not_increase_are_refused() {
        type Slots = fn(u64) -> u64;
        let cases: [(&str, u64, Slots); 3] = [
            ("inside", 1, |n| {
                [10, 20, 30, 110, 130, 120, 210][n.min(6) as usize]
            }),
            ("twice", 1, |n| {
                [10, 20, 30, 110, 120, 120, 210][n.min(6) as usize]
            }),
            ("next chunk", 1, |n| {
                [10, 20, 130, 110, 120, 140, 210][n.min(6) as usize]
            }),
        ];
        for (what, at, slots) in cases {
            let dir = tempfile::tempdir().unwrap();
            let chain = chain_at(slots);
            for (chunk, blocks) in chain[..7].chunks(3).enumerate() {
                let data: Vec<u8> = blocks.iter().flat_map(|b| b.cbor.clone()).collect();
                std::fs::write(chunk_file(dir.path(), chunk as u64, "chunk"), data).unwrap();
            }
            let before = files(dir.path());
            let refused = validate(dir.path(), CHUNK, &[], shelley_body_check).err();
            assert!(
                matches!(&refused, Some(ImmutableDBError::NotThisChain { chunk, reason })
                    if *chunk == at && reason.contains("increase") && reason.contains("import")),
                "{what}: {refused:?}"
            );
            assert_eq!(files(dir.path()), before, "{what}");
        }
    }

    /// Only what one append leaves that did not finish is logged as harmless. A
    /// stored block that is lost is a loss, also if no index is left to count it.
    #[test]
    fn a_lost_block_is_not_an_unfinished_write() {
        let last = chunk_file(Path::new(""), 4, "chunk");
        let index = last.with_extension("secondary");
        type Harm = fn(&mut Vec<u8>, &mut Option<Vec<u8>>, &[Stored]);
        const TWO: usize = 2 * SECONDARY_ENTRY_SIZE;
        let harms: [(&str, bool, Harm); 8] = [
            ("half a block", true, |d, _, c| {
                d.extend_from_slice(&c[0].cbor[..500])
            }),
            ("a block without its entry", true, |_, i, _| {
                i.as_mut().unwrap().truncate(TWO)
            }),
            ("a block with half its entry", true, |_, i, _| {
                i.as_mut().unwrap().truncate(TWO + 9)
            }),
            ("two blocks more", false, |d, i, c| {
                d.truncate(d.len() - c[14].cbor.len());
                i.as_mut().unwrap().truncate(TWO);
                for n in [0, 1] {
                    d.extend_from_slice(&c[n].cbor);
                }
            }),
            ("a damaged block", false, |d, _, _| {
                let at = d.len() - 21;
                d[at] ^= 1;
            }),
            ("and no index", false, |d, i, _| {
                let at = d.len() - 21;
                d[at] ^= 1;
                *i = None;
            }),
            ("no index", false, |_, i, _| *i = None),
            ("the only block, and no index", false, |d, i, c| {
                d.truncate(c[12].cbor.len());
                let at = d.len() - 21;
                d[at] ^= 1;
                *i = None;
            }),
        ];
        for (what, unfinished, harm) in harms {
            let (dir, chain) = stored(false);
            let path = dir.path().join(&last);
            let mut data = std::fs::read(&path).unwrap();
            let mut entries = Some(std::fs::read(dir.path().join(&index)).unwrap());
            harm(&mut data, &mut entries, &chain);
            std::fs::write(&path, data).unwrap();
            match entries {
                Some(entries) => std::fs::write(dir.path().join(&index), entries).unwrap(),
                None => std::fs::remove_file(dir.path().join(&index)).unwrap(),
            }
            let cut = validate(dir.path(), CHUNK, &[], shelley_body_check)
                .unwrap()
                .cut
                .unwrap_or_else(|| panic!("{what}: a cut"));
            assert_eq!(cut.unfinished_write, unfinished, "{what}: {cut:?}");
            assert!(cut.bytes > 0, "{what}");
        }
        // A gap after an unfinished write in an older chunk loses the chunks after it.
        let (dir, chain) = stored(false);
        let path = chunk_file(dir.path(), 1, "chunk");
        let mut data = std::fs::read(&path).unwrap();
        data.extend_from_slice(&chain[0].cbor[..500]);
        std::fs::write(&path, data).unwrap();
        std::fs::remove_file(chunk_file(dir.path(), 2, "chunk")).unwrap();
        for chunk in [3, 4] {
            std::fs::remove_file(chunk_file(dir.path(), chunk, "secondary")).unwrap();
        }
        let found = validate(dir.path(), CHUNK, &[], shelley_body_check).unwrap();
        assert!(!found.cut.expect("a cut").unfinished_write);
    }

    /// Put bytes that are no block in the place of block `n`. The index keeps its entry,
    /// with the CRC32 of these bytes or with none (zero).
    fn make_unreadable(dir: &Path, chain: &[Stored], n: usize, has_crc: bool) {
        let path = chunk_file(dir, chain[n].slot / CHUNK, "chunk");
        let index = path.with_extension("secondary");
        let at: usize = chain[n - n % 3..n].iter().map(|b| b.cbor.len()).sum();
        let len = chain[n].cbor.len();
        let mut data = std::fs::read(&path).unwrap();
        // One CBOR byte string: the data can be walked.
        let content = u16::try_from(len - 3).unwrap().to_be_bytes();
        data[at..at + 3].copy_from_slice(&[0x59, content[0], content[1]]);
        let block = &data[at..at + len];
        assert_eq!(skip_cbor_value(block).unwrap(), len, "control");
        assert!(read_header(block, CHUNK).is_none(), "control");
        let crc = if has_crc { crc32fast::hash(block) } else { 0 };
        std::fs::write(&path, &data).unwrap();
        let mut entries = std::fs::read(&index).unwrap();
        let entry = n % 3 * SECONDARY_ENTRY_SIZE;
        entries[entry + 12..entry + 16].copy_from_slice(&crc.to_be_bytes());
        std::fs::write(&index, entries).unwrap();
    }

    /// An EBB and the block after it can have the same slot. No other two can.
    #[test]
    fn only_an_ebb_shares_its_slot() {
        let facts = |slot, is_ebb| HeaderFacts {
            hash: genesis(),
            prev: None,
            slot,
            is_ebb,
            leios: InHeader::default(),
        };
        for (before, after, follows) in [
            ((5, false), (6, false), true),
            ((5, true), (5, false), true),
            ((5, false), (5, false), false),
            ((5, false), (5, true), false),
            ((5, true), (5, true), false),
            ((6, true), (5, false), false),
        ] {
            let (b, a) = (facts(before.0, before.1), facts(after.0, after.1));
            assert_eq!(a.is_after(&b), follows, "{before:?} {after:?}");
        }
    }

    /// A block whose header cannot be read is kept only if a CRC32 vouches for its
    /// bytes. Then it is this decoder that is wrong, and no file is changed. Without a
    /// CRC32 in the index (zero) it is damage, wherever it is in its chunk.
    #[test]
    fn an_unreadable_block_needs_a_crc() {
        for n in [0, 3, 4, 5, LEN - 1] {
            for has_crc in [true, false] {
                let (dir, chain) = stored(false);
                make_unreadable(dir.path(), &chain, n, has_crc);
                let before = files(dir.path());
                let found = validate(dir.path(), CHUNK, &[genesis()], shelley_body_check).unwrap();
                if has_crc {
                    assert!(found.is_intact(), "block {n}: {:?}", found.cut);
                    assert_eq!(found.undecoded, 1, "block {n}");
                    found.apply().unwrap();
                    assert_eq!(files(dir.path()), before, "block {n}");
                } else {
                    let cut = found.cut.as_ref().expect("a cut");
                    assert_eq!(cut.from_slot, Some(chain[n].slot), "block {n}");
                    assert!(!cut.unfinished_write, "block {n}");
                    assert_holds(&open(dir.path()).unwrap(), &chain, n);
                }
            }
        }
    }

    /// After damage, a chunk whose first block cannot be decoded does not prove that
    /// the chain goes on: it is cut at the damage.
    #[test]
    fn an_undecodable_block_does_not_hide_a_gap() {
        let (dir, chain) = stored(false);
        make_unreadable(dir.path(), &chain, 6, true);
        let found = validate(dir.path(), CHUNK, &[], shelley_body_check).unwrap();
        assert_eq!(
            (found.cut, found.undecoded),
            (None, 1),
            "control: it is kept"
        );

        damage(dir.path(), &chain, 4);
        let cut = validate(dir.path(), CHUNK, &[], shelley_body_check)
            .unwrap()
            .cut
            .expect("a cut");
        assert_eq!((cut.chunk, cut.from_slot), (1, Some(chain[4].slot)));
        assert_holds(&open(dir.path()).unwrap(), &chain, 4);
    }

    /// The protocol version in a header does not decide: a stored Conway block that names 13
    /// (which preprod and preview take) is kept by every start, like the blocks after it.
    #[test]
    fn a_stored_conway_block_may_name_any_version() {
        let mut chain = chain();
        for n in 7..LEN {
            let block = dugite_serialization::decode_block_minimal(&chain[n].cbor).unwrap();
            let sigma = block.header.operational_cert.sigma;
            let parent = chain[n - 1].hash;
            let cbor = &mut chain[n].cbor;
            let at = cbor
                .windows(32)
                .position(|w| w == block.header.prev_hash.as_bytes())
                .unwrap();
            cbor[at..at + 32].copy_from_slice(parent.as_bytes());
            if n < 9 {
                // `[major, minor]` is behind the certificate's signature.
                let at = cbor.windows(64).position(|w| w == &sigma[..]).unwrap() + 64;
                assert_eq!(cbor[at], 0x82, "control");
                cbor[at + 1] = 13;
            }
            let block = dugite_serialization::decode_block_minimal(cbor).unwrap();
            assert_eq!(block.header.protocol_version.major == 13, n < 9, "control");
            chain[n].hash = *block.hash();
        }
        // The version is in the last block, in a chunk before the last one, and in between.
        for len in [8, 9, LEN] {
            for clean in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let mut db = open(dir.path()).unwrap();
                append(&mut db, &chain[..len]);
                db.flush().unwrap();
                drop(db);
                if !clean {
                    std::fs::remove_file(dir.path().join(CLEAN_MARKER)).unwrap();
                }
                assert_holds(&open(dir.path()).unwrap(), &chain, len);
            }
        }
    }

    /// [`chain`] from block `first` on made of a real Dijkstra block (preview, slot
    /// 131,763,848), with the slots and parents of this chain.
    fn chain_into_dijkstra(first: usize) -> Vec<Stored> {
        let base = include_bytes!(
            "../../dugite-serialization/tests/fixtures/preview_dijkstra_block_5003366.cbor"
        );
        let mut chain = chain();
        for n in first..LEN {
            let mut cbor = base.to_vec();
            // [8, [[[number, slot, prev, ..], signature], body]]
            assert_eq!(cbor[..6], [0x82, 0x08, 0x82, 0x82, 0x8c, 0x1a], "control");
            assert_eq!((cbor[10], &cbor[15..17]), (0x1a, &[0x58, 0x20][..]));
            let slot = chain[n].slot;
            cbor[11..15].copy_from_slice(&u32::try_from(slot).unwrap().to_be_bytes());
            cbor[17..49].copy_from_slice(chain[n - 1].hash.as_bytes());
            // The hash of a Dijkstra header is over its body and the bare signature, which
            // has 448 bytes and a head of three.
            let (start, end) = dugite_serialization::block_header_span(&cbor).unwrap();
            let body = &cbor[start + 1..end - 451];
            let hash = blake2b_256(&[body, &cbor[end - 448..end]].concat());
            chain[n] = Stored { slot, hash, cbor };
        }
        chain
    }

    /// That chain on disk.
    fn stored_into_dijkstra(first: usize, clean: bool) -> (tempfile::TempDir, Vec<Stored>) {
        let dir = tempfile::tempdir().unwrap();
        let chain = chain_into_dijkstra(first);
        let mut db = open(dir.path()).unwrap();
        for (n, b) in chain.iter().enumerate() {
            db.append_block(b.slot, n as u64, &b.hash, &b.cbor, false)
                .unwrap();
        }
        db.flush().unwrap();
        drop(db);
        if !clean {
            std::fs::remove_file(dir.path().join(CLEAN_MARKER)).unwrap();
        }
        (dir, chain)
    }

    /// The start is refused for the block `n`, and no file is changed.
    fn assert_unsupported(dir: &Path, chain: &[Stored], n: usize, what: &str) {
        let before = files(dir);
        let Err(refused) = open(dir) else {
            panic!("{what}: opened");
        };
        let ImmutableDBError::Unsupported(found) = &refused else {
            panic!("{what}: {refused}");
        };
        assert_eq!(
            (found.chunk, found.slot, found.block.era_tag),
            (chain[n].slot / CHUNK, chain[n].slot, 8),
            "{what}"
        );
        let text = refused.to_string();
        for part in [
            &format!("slot {}", chain[n].slot),
            "era tag 8",
            "protocol version 12",
            "does not support",
            "nothing was changed",
        ] {
            assert!(text.contains(part), "{what}: {part}: {text}");
        }
        assert!(files(dir) == before, "{what}: a file was changed");
    }

    /// Intact blocks of a later era end the start, wherever they begin in a chunk. What a
    /// start writes otherwise, it does not write then: the index of a chunk, the hash index,
    /// `tip.meta` and the recorded chunk size.
    #[test]
    fn an_unsupported_era_ends_the_start_and_changes_no_file() {
        let _support = support_up_to_conway();
        for first in [6, 7, 8, 9, LEN - 1] {
            for clean in [true, false] {
                let what = format!("from block {first}, clean: {clean}");
                let (dir, chain) = stored_into_dijkstra(first, clean);
                assert_unsupported(dir.path(), &chain, first, &what);
                for file in [
                    crate::immutable_db::CHUNK_SIZE_MARKER,
                    "tip.meta",
                    "hash_index.dat",
                    "00001.primary",
                    "00001.secondary",
                ] {
                    let _ = std::fs::remove_file(dir.path().join(file));
                    assert_unsupported(dir.path(), &chain, first, &format!("{what}, {file}"));
                }
            }
        }
    }

    /// Damage before the first unsupported block is cut, also in the same chunk and also if
    /// that block itself is the damaged one. Damage after it does not count.
    #[test]
    fn damage_is_cut_only_before_the_first_unsupported_block() {
        let _support = support_up_to_conway();
        const FIRST: usize = 7;
        for n in 0..LEN {
            for clean in [true, false] {
                let what = format!("block {n}, clean: {clean}");
                let (dir, chain) = stored_into_dijkstra(FIRST, clean);
                damage(dir.path(), &chain, n);
                if n > FIRST {
                    assert_unsupported(dir.path(), &chain, FIRST, &what);
                } else {
                    let found = validate(dir.path(), CHUNK, &[genesis()], shelley_body_check);
                    let cut = found.unwrap().cut.expect("a cut");
                    assert_eq!(cut.from_slot, Some(chain[n].slot), "{what}");
                    assert!(cut.reason.contains("CRC32"), "{what}: {}", cut.reason);
                    assert_holds(&open(dir.path()).unwrap(), &chain, n);
                }
            }
        }
    }

    /// The rule goes by the era tag and the first fields of the header. A changed byte in them is
    /// damage and not a later era, also where the block still decodes and the index names its
    /// header, as with the era tag.
    #[test]
    fn a_flipped_byte_does_not_make_an_unsupported_block() {
        let last = LEN - 1;
        for at in 0..60 {
            let (dir, chain) = stored(false);
            let path = chunk_file(dir.path(), 4, "chunk");
            let mut data = std::fs::read(&path).unwrap();
            let start = data.len() - chain[last].cbor.len();
            data[start + at] ^= 0x0f;
            if at == 1 {
                assert_eq!(data[start + 1], 8, "control: Dijkstra's tag");
            }
            std::fs::write(&path, data).unwrap();
            assert_holds(&open(dir.path()).unwrap(), &chain, last);
        }
    }

    /// Blocks that are missing right before the first unsupported one are damage.
    #[test]
    fn a_gap_before_an_unsupported_block_is_cut() {
        let _support = support_up_to_conway();
        for clean in [true, false] {
            // The first one starts chunk 3, and chunk 2 is gone.
            let (dir, chain) = stored_into_dijkstra(9, clean);
            for extension in ["chunk", "secondary", "primary"] {
                std::fs::remove_file(chunk_file(dir.path(), 2, extension)).unwrap();
            }
            assert_holds(&open(dir.path()).unwrap(), &chain, 6);

            // The first one is the last of chunk 2, and the block before it is gone.
            let (dir, chain) = stored_into_dijkstra(8, clean);
            let path = chunk_file(dir.path(), 2, "chunk");
            let data = [&chain[6].cbor[..], &chain[8].cbor].concat();
            std::fs::write(&path, data).unwrap();
            let index = path.with_extension("secondary");
            let mut entries = std::fs::read(&index).unwrap();
            entries.drain(SECONDARY_ENTRY_SIZE..2 * SECONDARY_ENTRY_SIZE);
            let offset = (chain[6].cbor.len() as u64).to_be_bytes();
            entries[SECONDARY_ENTRY_SIZE..][..8].copy_from_slice(&offset);
            std::fs::write(&index, entries).unwrap();
            assert_holds(&open(dir.path()).unwrap(), &chain, 7);
        }
    }

    /// Of an era after Dijkstra only the tag is known: whatever its header holds is no gap.
    #[test]
    fn an_unknown_header_is_no_gap() {
        let (dir, chain) = stored(false);
        let path = chunk_file(dir.path(), 4, "chunk");
        let index = path.with_extension("secondary");
        let mut data = std::fs::read(&path).unwrap();
        let mut entries = std::fs::read(&index).unwrap();
        let start = data.len() - chain[LEN - 1].cbor.len();
        data[start + 1] = 9;
        // The parent's hash.
        let parent = chain[LEN - 2].hash;
        let at = data[start..]
            .windows(32)
            .position(|w| w == parent.as_bytes());
        data[start + at.unwrap()] ^= 1;
        let crc = crc32fast::hash(&data[start..]).to_be_bytes();
        entries[2 * SECONDARY_ENTRY_SIZE + 12..][..4].copy_from_slice(&crc);
        std::fs::write(&path, data).unwrap();
        std::fs::write(&index, entries).unwrap();
        let before = files(dir.path());
        let refused = open(dir.path()).err().expect("refused").to_string();
        let slot = format!("slot {}", chain[LEN - 1].slot);
        for part in [&slot, "era tag 9", "an unknown protocol version"] {
            assert!(refused.contains(part), "{part}: {refused}");
        }
        assert!(files(dir.path()) == before);
    }

    /// The end of the chain tells the first unsupported block, also behind damaged and empty
    /// chunks. A chain without one costs the reading of its last chunk.
    #[test]
    fn the_unsupported_end_is_found_from_the_last_chunk() {
        let _support = support_up_to_conway();
        let end = |dir: &Path| unsupported_end(dir).unwrap().map(|u| u.slot);
        for first in [5, 6, 9, LEN - 1] {
            let (dir, chain) = stored_into_dijkstra(first, true);
            assert_eq!(end(dir.path()), Some(chain[first].slot), "from {first}");
        }
        let (dir, chain) = stored_into_dijkstra(9, true);
        for n in 12..LEN {
            damage(dir.path(), &chain, n);
        }
        std::fs::write(chunk_file(dir.path(), 5, "chunk"), b"").unwrap();
        assert_eq!(end(dir.path()), Some(chain[9].slot));
        let (dir, _) = stored(true);
        // Only the last chunk is read.
        std::fs::write(chunk_file(dir.path(), 3, "chunk"), b"").unwrap();
        std::fs::remove_file(chunk_file(dir.path(), 3, "secondary")).unwrap();
        std::fs::create_dir(chunk_file(dir.path(), 3, "secondary")).unwrap();
        assert_eq!(end(dir.path()), None);
    }

    /// Byron chunk 3 of a chain with 21,600 slots per chunk: an EBB and the main
    /// blocks after it, made of preprod's first blocks. Each with its slot.
    fn byron_chunk() -> Vec<(u64, Hash32, Vec<u8>)> {
        const EPOCH: u8 = 3;
        let fixture = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/preprod_chunk0/blocks.txt"
        );
        let mut parents: Option<(Hash32, Hash32)> = None;
        std::fs::read_to_string(fixture)
            .unwrap()
            .lines()
            .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
            .map(|line| {
                let hex = line.split_whitespace().last().unwrap();
                let mut cbor: Vec<u8> = (0..hex.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                    .collect();
                let old = read_header(&cbor, 21_600).unwrap();
                if let Some((from, to)) = parents {
                    let at = cbor
                        .windows(32)
                        .position(|w| w == from.as_bytes())
                        .expect("the parent");
                    cbor[at..at + 32].copy_from_slice(to.as_bytes());
                }
                // The epoch follows the body proof: `[epoch, ..` in an EBB's consensus
                // data, `[[epoch, slot], ..` in a main block's.
                let (start, _) = dugite_serialization::block_header_span(&cbor).unwrap();
                let mut d = minicbor::Decoder::new(&cbor[start..]);
                d.array().unwrap();
                d.skip().unwrap();
                d.skip().unwrap();
                d.skip().unwrap();
                d.array().unwrap();
                if !old.is_ebb {
                    d.array().unwrap();
                }
                let at = start + d.position();
                assert_eq!(cbor[at], 0, "epoch 0");
                cbor[at] = EPOCH;
                let new = read_header(&cbor, 21_600).unwrap();
                assert_eq!(new.slot, old.slot + u64::from(EPOCH) * 21_600);
                parents = Some((old.hash, new.hash));
                (new.slot, new.hash, cbor)
            })
            .collect()
    }

    /// cardano-node writes the epoch in the place of an EBB's slot
    /// (`Secondary.hs`, `BlockOrEBB`). Such an index is taken as it is, and written
    /// the same when it is lost.
    #[test]
    fn a_byron_chunk_keeps_its_blocks_with_and_without_its_index() {
        let blocks = byron_chunk();
        assert!(blocks.len() > 3);
        let mut data = Vec::new();
        let mut index = Vec::new();
        for (n, (slot, hash, cbor)) in blocks.iter().enumerate() {
            let (start, end) = dugite_serialization::block_header_span(cbor).unwrap();
            index.extend_from_slice(&(data.len() as u64).to_be_bytes());
            index.extend_from_slice(&(start as u16).to_be_bytes());
            index.extend_from_slice(&((end - start) as u16).to_be_bytes());
            index.extend_from_slice(&crc32fast::hash(cbor).to_be_bytes());
            index.extend_from_slice(hash.as_bytes());
            index.extend_from_slice(&if n == 0 { 3 } else { *slot }.to_be_bytes());
            data.extend_from_slice(cbor);
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(chunk_file(dir.path(), 3, "chunk"), &data).unwrap();
        let path = chunk_file(dir.path(), 3, "secondary");
        std::fs::write(&path, &index).unwrap();
        let excerpt = |check: BodyCheck| validate_excerpt(dir.path(), 21_600, check).unwrap();
        let found = excerpt(shelley_body_check);
        assert_eq!(found.blocks, blocks.len() as u64);
        assert_eq!((found.cut, found.indexes_that_differ), (None, 0));

        // The body check is the node's, see `byron_blocks_without_an_index_are_kept`.
        // Only the last block goes: nothing names it any more.
        let reader = Reader {
            dir: dir.path(),
            numbers: &[3],
            chunk_size: 21_600,
            body_check: |_, _| true,
            newest_era_tag: newest_era_tag(),
            is_final: None,
            fail_read: None,
        };
        std::fs::remove_file(&path).unwrap();
        let read = reader.read_chunk(3).unwrap();
        let rebuilt: Vec<u8> = read.entries.iter().flat_map(|e| e.encode(3)).collect();
        assert_eq!(rebuilt, index[..index.len() - SECONDARY_ENTRY_SIZE]);
        // Without a body check that knows Byron, only the EBB is proven.
        assert_eq!(excerpt(shelley_body_check).blocks, 1);
    }

    /// The header reader agrees with the block decoder in every era.
    #[test]
    fn the_header_reader_agrees_with_the_decoder() {
        let serialization = concat!(env!("CARGO_MANIFEST_DIR"), "/../dugite-serialization/tests");
        let mut blocks = Vec::new();
        for file in [
            "test_vectors/shelley.hex",
            "test_vectors/mary.hex",
            "test_vectors/alonzo.hex",
            "test_vectors/babbage.hex",
            "test_vectors/conway.hex",
            "fixtures/byron_blocks/pallas_byron1.hex",
            "fixtures/byron_blocks/pallas_byron2.hex",
            "fixtures/byron_blocks/pallas_byron3.hex",
        ] {
            blocks.push(std::fs::read_to_string(format!("{serialization}/{file}")).unwrap());
        }
        let chunk0 = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/preprod_chunk0/blocks.txt"
        );
        let chunk0 = std::fs::read_to_string(chunk0).unwrap();
        blocks.extend(
            chunk0
                .lines()
                .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
                .filter_map(|l| l.split_whitespace().last())
                .map(String::from),
        );
        let reader = Reader {
            dir: Path::new(""),
            numbers: &[],
            chunk_size: 21_600,
            body_check: shelley_body_check,
            newest_era_tag: newest_era_tag(),
            is_final: None,
            fail_read: None,
        };
        let (mut read, mut ebbs) = (0, 0);
        for hex in blocks {
            let hex = hex.trim();
            let cbor: Vec<u8> = (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect();
            let facts = read_header(&cbor, 21_600).expect("a header");
            assert_eq!(Some(facts), reader.decoded_header(&cbor).map(|(f, _)| f));
            read += 1;
            ebbs += u32::from(facts.is_ebb);
        }
        assert!(read > 8 && ebbs > 0, "{read} blocks, {ebbs} EBBs");
    }

    /// The hash of a Dijkstra header is not that of its CBOR. Those expected here are the
    /// chain's.
    #[test]
    fn the_header_hash_of_a_dijkstra_block_is_that_of_the_chain() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../dugite-serialization/tests/fixtures/dijkstra");
        let table = std::fs::read_to_string(dir.join("expected.tsv")).unwrap();
        let mut last = None;
        for line in table.lines().skip(1) {
            let c: Vec<&str> = line.split('\t').collect();
            let cbor = std::fs::read(dir.join(c[0])).unwrap();
            let facts = read_header(&cbor, 21_600).expect("a header");
            assert_eq!(facts.hash.to_hex(), c[3], "{}", c[0]);
            assert_eq!(facts.slot.to_string(), c[1], "{}", c[0]);
            if facts.slot <= 131_760_054 {
                // The last Conway block and the first two of Dijkstra follow each other.
                if let Some(before) = last.replace(facts.hash) {
                    assert_eq!(facts.prev, Some(before), "{}", c[0]);
                }
                let mut damaged = cbor.clone();
                let block = dugite_serialization::decode_block_minimal(&cbor).unwrap();
                assert!(shelley_body_check(&block, &cbor), "{}", c[0]);
                *damaged.last_mut().unwrap() ^= 1;
                assert!(!shelley_body_check(&block, &damaged), "{}", c[0]);
            }
        }
        assert!(last.is_some());
    }
}
