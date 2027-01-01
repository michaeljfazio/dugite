//! Mithril snapshot import for fast initial sync.
//!
//! Downloads a Mithril-certified snapshot of the Cardano immutable DB via the
//! `mithril-client` SDK's **Cardano Database (V2)** API, unpacks the cardano-node
//! chunk files (and the Haskell ledger-state ancillary), verifies the chunk files
//! against the certified Merkle root, and places them into Dugite's ImmutableDB.
//! The SDK verifies the ancillary against a key that IOG owns, not the certificate.
//!
//! All networks use the V2 `/artifact/cardano-database` API. The legacy V1
//! `/artifact/snapshots` endpoint has been retired by the Mithril aggregators
//! (preview first) and is no longer used.
//!
//! After import, [`replay_from_chunk_files`] replays the certified chunks to
//! rebuild ledger state (or the node loads the ancillary Haskell ledger state).

use anyhow::{Context, Result};
use dugite_primitives::hash::Hash32;
#[cfg(test)]
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_storage::import_marker;
#[cfg(test)]
use memmap2::Mmap;
use std::fs;
use std::path::Path;
#[cfg(test)]
use tracing::debug;
use tracing::{info, warn};

/// Mithril aggregator endpoints per network
const MAINNET_AGGREGATOR: &str =
    "https://aggregator.release-mainnet.api.mithril.network/aggregator";
const PREVIEW_AGGREGATOR: &str =
    "https://aggregator.pre-release-preview.api.mithril.network/aggregator";
const PREPROD_AGGREGATOR: &str =
    "https://aggregator.release-preprod.api.mithril.network/aggregator";

// ---------------------------------------------------------------------------
// Mithril genesis verification keys (from mithril-infra/configuration/)
// ---------------------------------------------------------------------------

/// Mainnet genesis verification key (Ed25519, JSON hex-encoded).
/// Source: https://github.com/input-output-hk/mithril/blob/main/mithril-infra/configuration/release-mainnet/genesis.vkey
const MAINNET_GENESIS_VKEY: &str =
    "5b3139312c36362c3134302c3138352c3133382c31312c3233372c3230372c3235302c3134342c32372c322c3138382c33302c31322c38312c3135352c3230342c31302c3137392c37352c32332c3133382c3139362c3231372c352c31342c32302c35372c37392c33392c3137365d";

/// Preview genesis verification key (Ed25519, JSON hex-encoded).
/// Source: https://github.com/input-output-hk/mithril/blob/main/mithril-infra/configuration/pre-release-preview/genesis.vkey
const PREVIEW_GENESIS_VKEY: &str =
    "5b3132372c37332c3132342c3136312c362c3133372c3133312c3231332c3230372c3131372c3139382c38352c3137362c3139392c3136322c3234312c36382c3132332c3131392c3134352c31332c3233322c3234332c34392c3232392c322c3234392c3230352c3230352c33392c3233352c34345d";

/// Preprod genesis verification key (Ed25519, JSON hex-encoded).
/// Same key as preview.
/// Source: https://github.com/input-output-hk/mithril/blob/main/mithril-infra/configuration/release-preprod/genesis.vkey
const PREPROD_GENESIS_VKEY: &str =
    "5b3132372c37332c3132342c3136312c362c3133372c3133312c3231332c3230372c3131372c3139382c38352c3137362c3139392c3136322c3234312c36382c3132332c3131392c3134352c31332c3233322c3234332c34392c3232392c322c3234392c3230352c3230352c33392c3233352c34345d";

/// Get the genesis verification key for a given network magic.
fn genesis_verification_key(network_magic: u64) -> Option<&'static str> {
    match network_magic {
        764824073 => Some(MAINNET_GENESIS_VKEY),
        2 => Some(PREVIEW_GENESIS_VKEY),
        1 => Some(PREPROD_GENESIS_VKEY),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Secondary index parsing
// ---------------------------------------------------------------------------

/// Entry from a cardano-node secondary index file.
/// Each entry is 56 bytes in the secondary index.
#[derive(Debug, Clone)]
struct SecondaryIndexEntry {
    block_offset: u64,
    _header_offset: u16,
    _header_size: u16,
    _checksum: u32,
    _header_hash: [u8; 32],
    block_or_ebb: u64,
}

impl SecondaryIndexEntry {
    fn from_bytes(data: &[u8]) -> Option<Self> {
        if data.len() < 56 {
            return None;
        }
        let block_offset = u64::from_be_bytes(data[0..8].try_into().ok()?);
        let header_offset = u16::from_be_bytes(data[8..10].try_into().ok()?);
        let header_size = u16::from_be_bytes(data[10..12].try_into().ok()?);
        let checksum = u32::from_be_bytes(data[12..16].try_into().ok()?);
        let mut header_hash = [0u8; 32];
        header_hash.copy_from_slice(&data[16..48]);
        let block_or_ebb = u64::from_be_bytes(data[48..56].try_into().ok()?);

        Some(SecondaryIndexEntry {
            block_offset,
            _header_offset: header_offset,
            _header_size: header_size,
            _checksum: checksum,
            _header_hash: header_hash,
            block_or_ebb,
        })
    }
}

/// Verify a block's CRC32 checksum against the secondary index entry.
#[cfg(test)]
fn verify_block_checksum(block_data: &[u8], expected: u32) -> bool {
    crc32fast::hash(block_data) == expected
}

// ---------------------------------------------------------------------------
// Chunk corruption
// ---------------------------------------------------------------------------

/// What a replay callback returns when it cannot decode the block it was
/// handed. [`replay_from_chunk_files`] turns it into a [`ChunkCorruption`]
/// once it knows which chunk and offset the bytes came from.
///
/// A callback that skips an undecodable block instead of returning this
/// leaves the ledger missing a block that is on the chain (#1344).
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct BlockDecodeFailed(pub String);

/// What a replay callback returns for a block that does not follow the stored
/// block before it. [`replay_from_chunk_files`] turns it into a
/// [`ChunkCorruption::Gap`].
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct BlockAfterGap(pub String);

/// The stored block that a replay was handed last, to compare the next one with.
///
/// Blocks can be missing between two that are each intact: dugite v2.8.0 and older
/// left the first ones after a Mithril import out of the ImmutableDB. The two stored
/// blocks are compared with each other and not with the ledger: a ledger that a block
/// does not apply to says nothing about the storage.
#[derive(Debug, Default)]
pub struct StoredBefore(Option<Hash32>);

impl StoredBefore {
    /// `block` is the next stored block. An error if it does not follow the last one;
    /// the first one has nothing to be compared with.
    ///
    /// A lost Byron boundary block is a gap like any other. `LedgerState::apply_block`
    /// passes over one by the block numbers, and they cannot tell it from a lost main
    /// block with a boundary block after it, which has the same number.
    pub fn check_next(
        &mut self,
        block: &dugite_primitives::block::Block,
    ) -> Result<(), BlockAfterGap> {
        if let Some(before) = self.0.filter(|before| before != block.prev_hash()) {
            return Err(BlockAfterGap(format!(
                "block {} at slot {} names {} as the block before it, and the stored block \
                 before it is {}",
                block.block_number().0,
                block.slot().0,
                block.prev_hash().to_hex(),
                before.to_hex()
            )));
        }
        self.0 = Some(*block.hash());
        Ok(())
    }
}

/// Whether the bytes of a block still match the CRC32 its secondary index
/// entry recorded for them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrcCheck {
    /// The stored bytes are what the index recorded: the chunk is intact.
    Matches,
    /// The stored bytes differ from what was recorded: the chunk is damaged.
    Mismatch { expected: u32, actual: u32 },
    /// The entry carries no CRC (zero), so nothing can be said.
    NotRecorded,
}

impl CrcCheck {
    fn of(recorded: u32, block: &[u8]) -> Self {
        if recorded == 0 {
            return CrcCheck::NotRecorded;
        }
        let actual = crc32fast::hash(block);
        if actual == recorded {
            CrcCheck::Matches
        } else {
            CrcCheck::Mismatch {
                expected: recorded,
                actual,
            }
        }
    }
}

/// A chunk file that does not hold the blocks its index (or its neighbours)
/// say it holds. Replay stops: carrying on would apply later blocks to a
/// ledger that is missing one.
///
/// Haskell's ImmutableDB treats the same conditions as corruption and
/// truncates at the last valid block. ouroboros-consensus
/// `release-ouroboros-consensus-5.4.0.1`, `Storage/ImmutableDB/Impl/Parser.hs`:
/// `parseChunkFile` returns `ChunkErrRead` for a block that does not decode
/// (L50-52), `ChunkErrCorrupt` for one whose CRC differs from the secondary
/// index (L54-57), `ChunkErrHashMismatch` for one whose previous hash is not
/// the last block's hash (L61-62, `checkNext` L203-210).
/// `Impl/Validation.hs` `validateChunk` checks the first block of a chunk
/// against the last block of the previous chunk, `ChunkFileDoesntFit`
/// (L420-431), and truncates the chunk file at the last valid block on a
/// parse error (L435-442).
///
/// The replay does not repair: it stops the node, and the next start checks every
/// stored block and cuts the chain at the damage. cardano-node's replay stops the
/// same way: it streams whole blocks (`streamAPI`, `ImmutableDB/Stream.hs`), each
/// read compares the CRC (`readBlock`, `Impl/Iterator.hs` L681-686) and throws
/// `UnexpectedFailure (ChecksumMismatchError ..)`, for which the node shuts down
/// (`Node/RethrowPolicy.hs`; ouroboros-consensus 5.5.0.0).
#[derive(Debug, thiserror::Error)]
pub enum ChunkCorruption {
    /// The secondary index lists a block at `offset` and it does not decode.
    #[error(
        "chunk {} holds a block that does not decode: the secondary index lists one at byte \
         offset {offset} ({len} bytes, CRC check against the index: {crc:?}): {detail}",
        chunk.display()
    )]
    UndecodableIndexedBlock {
        chunk: std::path::PathBuf,
        offset: u64,
        len: usize,
        crc: CrcCheck,
        detail: String,
    },
    /// The bytes of a block are not the ones its index entry was written for.
    /// They may still decode, to another block than the one of the chain.
    #[error(
        "chunk {} is damaged: the block at byte offset {offset} ({len} bytes) has CRC32 {actual}, \
         and the secondary index recorded {expected}",
        chunk.display()
    )]
    ChecksumMismatch {
        chunk: std::path::PathBuf,
        offset: u64,
        len: usize,
        expected: u32,
        actual: u32,
    },
    /// The secondary index lists a block whose bytes do not lie inside the
    /// chunk file (or are empty or out of order): the listed block cannot be
    /// read, and neither can the one before it when the next entry is the
    /// bad one.
    #[error(
        "chunk {} is shorter than its secondary index says: entry {entry} lists a block at byte \
         offset {start} ending at {end}, but the chunk is {chunk_len} bytes",
        chunk.display()
    )]
    IndexOutOfRange {
        chunk: std::path::PathBuf,
        entry: usize,
        start: u64,
        end: u64,
        chunk_len: u64,
    },
    /// The chunk holds data, and its secondary index is missing or names no block.
    #[error("chunk {} has {chunk_len} bytes and no secondary index", chunk.display())]
    NoIndex {
        chunk: std::path::PathBuf,
        chunk_len: u64,
    },
    /// What is at `offset` is not the block that follows the one before it.
    #[error("chunk {} has a gap at byte offset {offset}: {detail}", chunk.display())]
    Gap {
        chunk: std::path::PathBuf,
        offset: u64,
        detail: String,
    },
}

/// What to do about a block whose bytes still match the CRC recorded for them and
/// that does not decode. It is not damaged: the decoder refused a block that is on
/// the chain, and re-importing the same bytes cannot help.
pub const INTACT_BLOCK_REMEDY: &str =
    "The stored block is intact (its CRC matches the secondary index) and the decoder rejected \
     it: this dugite version cannot replay this chain. Do not re-import; report it.";

/// A file of a chunk that could not be read. It says nothing about the blocks
/// in the file, so it is not a [`ChunkCorruption`].
#[derive(Debug, thiserror::Error)]
#[error("{}: {source}", file.display())]
pub struct ChunkReadError {
    file: std::path::PathBuf,
    source: std::io::Error,
}

/// What the ImmutableDB has to know of an error of [`replay_from_chunk_files`]:
/// the chunk that could not be read, why, and the file system's error number.
///
/// `None`: the error is not one of the storage. That includes a block that is
/// intact by its CRC and that the decoder refuses: a check of the database finds
/// nothing wrong with it, and it would come back from the peers as it is.
pub fn unreadable_chunk(err: &anyhow::Error) -> Option<(u64, String, Option<i32>)> {
    let (file, os_error) = if let Some(e) = err.downcast_ref::<ChunkReadError>() {
        (&e.file, e.source.raw_os_error())
    } else {
        match err.downcast_ref::<ChunkCorruption>()? {
            ChunkCorruption::UndecodableIndexedBlock {
                crc: CrcCheck::Matches,
                ..
            } => return None,
            ChunkCorruption::UndecodableIndexedBlock { chunk, .. }
            | ChunkCorruption::ChecksumMismatch { chunk, .. }
            | ChunkCorruption::IndexOutOfRange { chunk, .. }
            | ChunkCorruption::NoIndex { chunk, .. }
            | ChunkCorruption::Gap { chunk, .. } => (chunk, None),
        }
    };
    let chunk = file.file_stem()?.to_str()?.parse().ok()?;
    Some((chunk, err.to_string(), os_error))
}

/// Read a whole chunk or index file. Not through a memory map: there, an I/O
/// error is no error but a SIGBUS that ends the process without a word.
fn read_chunk_file(path: &Path) -> Result<Vec<u8>, ChunkReadError> {
    fs::read(path).map_err(|source| ChunkReadError {
        file: path.to_path_buf(),
        source,
    })
}

/// Map a callback's [`BlockDecodeFailed`] or [`BlockAfterGap`] to the chunk and
/// offset it came from.
fn locate_block_error(
    err: anyhow::Error,
    chunk: &Path,
    offset: u64,
    block: &[u8],
    crc: CrcCheck,
) -> anyhow::Error {
    match err.downcast::<BlockDecodeFailed>() {
        Ok(BlockDecodeFailed(detail)) => ChunkCorruption::UndecodableIndexedBlock {
            chunk: chunk.to_path_buf(),
            offset,
            len: block.len(),
            crc,
            detail,
        }
        .into(),
        Err(other) => match other.downcast::<BlockAfterGap>() {
            Ok(BlockAfterGap(detail)) => ChunkCorruption::Gap {
                chunk: chunk.to_path_buf(),
                offset,
                detail,
            }
            .into(),
            Err(other) => other,
        },
    }
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Get the aggregator URL for a given network magic
pub fn aggregator_url(network_magic: u64) -> &'static str {
    match network_magic {
        764824073 => MAINNET_AGGREGATOR,
        2 => PREVIEW_AGGREGATOR,
        1 => PREPROD_AGGREGATOR,
        _ => MAINNET_AGGREGATOR,
    }
}

/// What `dugite-node mithril-import` is asked to do.
#[derive(Clone, Copy)]
pub struct Import<'a> {
    pub network_magic: u64,
    pub database_path: &'a Path,
    pub temp_dir: Option<&'a Path>,
    pub genesis_vkey_override: Option<&'a str>,
    pub skip_verification: bool,
    pub allow_stale_pparams: bool,
    pub include_ancillary: bool,
    /// End successfully, before any network access, if the database has blocks and no import
    /// into it was interrupted.
    pub skip_if_present: bool,
}

/// Run the Mithril snapshot import.
///
/// Downloads the latest Mithril-certified **Cardano Database (V2)** snapshot via
/// the `mithril-client` SDK, unpacks the cardano-node immutable chunk files
/// (and, unless `--no-include-ancillary` is set, the Haskell ledger-state
/// ancillary archive), verifies the chunk files against the certified Merkle root
/// (the ancillary archive has a signature of its own, by a key that IOG owns), and
/// places them into Dugite's ImmutableDB layout under `database_path`.
///
/// All networks use the V2 `/artifact/cardano-database` API. The legacy V1
/// `/artifact/snapshots` endpoint has been retired by the Mithril aggregators
/// (preview first) and is no longer queried.
///
/// With [`Import::skip_if_present`] it ends before all that if `database_path` has blocks.
pub async fn import_snapshot(import: Import<'_>) -> Result<()> {
    let Import {
        network_magic,
        database_path,
        temp_dir,
        genesis_vkey_override,
        skip_verification,
        allow_stale_pparams,
        include_ancillary,
        skip_if_present,
    } = import;
    // Before anything is changed or downloaded: the import replaces the database, and
    // `--network-magic` has a default.
    refuse_another_network(database_path, network_magic)?;

    // Held until the import is done: a node that runs on this directory would have
    // its files replaced under it.
    fs::create_dir_all(database_path)?;
    let _dir_lock = dugite_storage::db_lock::DbDirLock::acquire(database_path)
        .context("the database directory is in use")?;

    let work_dir = temp_dir
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::env::temp_dir().join("dugite-mithril"));
    let target_dir = work_dir.join("cardano-database");
    let unfinished = import_marker::is_unfinished(database_path).with_context(|| {
        format!(
            "cannot tell whether an import into {} was interrupted",
            database_path.display()
        )
    })?;
    if unfinished {
        remove_interrupted_import(database_path);
    } else if skip_if_present && holds_blocks(database_path)? {
        remove_own_download(database_path, &target_dir);
        info!(
            path = %database_path.display(),
            "The database has blocks already: nothing is imported (--skip-if-present)"
        );
        return Ok(());
    }

    let aggregator = aggregator_url(network_magic);
    info!(aggregator = %aggregator, "Fetching latest Mithril Cardano Database (V2) snapshot");

    // The mithril-client builder wires the genesis verification key in up front,
    // so it is required even when certificate verification is skipped. Known
    // networks always have one; private networks must pass `--mithril-genesis-vkey`.
    let genesis_vkey = genesis_vkey_override
        .or_else(|| genesis_verification_key(network_magic))
        .context(
            "No Mithril genesis verification key for this network. \
             Use --mithril-genesis-vkey to provide one for private networks.",
        )?;

    let mut builder = mithril_client::ClientBuilder::new(
        mithril_client::AggregatorDiscoveryType::Url(aggregator.to_string()),
    )
    .set_genesis_verification_key(mithril_client::GenesisVerificationKey::JsonHex(
        genesis_vkey.to_string(),
    ));

    // The ancillary archive (Haskell ledger state + tip chunk) carries its own
    // Ed25519 manifest signature; wire the key in so the SDK verifies it on unpack.
    if include_ancillary {
        if let Some(akey) = ancillary_verification_key_hex(network_magic) {
            builder = builder.set_ancillary_verification_key(Some(akey.to_string()));
        } else {
            warn!(
                network_magic,
                "No Mithril ancillary verification key for this network; \
                 ancillary signature cannot be verified"
            );
        }
    }

    let client = builder.build().context("Failed to build Mithril client")?;
    let cardano_db = client.cardano_database_v2();

    // Step 1: List Cardano Database (V2) snapshots and pick the latest.
    let snapshots = cardano_db
        .list()
        .await
        .context("Failed to list Cardano Database (V2) snapshots")?;
    let latest = snapshots
        .first()
        .context("No Cardano Database (V2) snapshots available from aggregator")?;

    // Step 2: Fetch the full snapshot detail (Merkle root, immutables, ancillary).
    let snapshot = cardano_db
        .get(&latest.hash)
        .await
        .context("Failed to fetch Cardano Database (V2) snapshot detail")?
        .with_context(|| format!("Cardano Database snapshot {} not found", latest.hash))?;

    info!(
        hash = %snapshot.hash,
        epoch = %snapshot.beacon.epoch,
        immutable = snapshot.beacon.immutable_file_number,
        "Mithril Cardano Database snapshot found",
    );

    // Step 3: Verify the certificate chain back to the genesis certificate.
    //
    // `verify_chain` walks every certificate's STM multi-signature back to the
    // genesis certificate (Ed25519 over the hardcoded genesis key). The returned
    // certificate is the trust anchor the Merkle-proof check (Step 5) is bound to.
    let certificate = if skip_verification {
        warn!(
            "Mithril certificate chain verification SKIPPED (--skip-certificate-verification). \
             The snapshot is trusted without cryptographic proof. \
             Do NOT use this in production."
        );
        None
    } else {
        info!("Verifying Mithril certificate chain...");
        let certificate = client
            .certificate()
            .verify_chain(&snapshot.certificate_hash)
            .await
            .context("Mithril certificate chain verification FAILED — snapshot rejected")?;
        info!(
            certificate_hash = %snapshot.certificate_hash,
            epoch = %certificate.epoch,
            "Certificate chain verified"
        );
        Some(certificate)
    };

    // Step 4: Download + unpack into a fresh target directory.
    //
    // The SDK writes the standard cardano-node `db/` layout: `immutable/` holds
    // the chunk files (0..=N, plus the ancillary tip chunk N+1 when ancillary is
    // included) and `ledger/` holds the Haskell ledger-state snapshot. Immutable
    // files are fetched per-file in parallel (`max_parallel_downloads`).
    // Start from a clean target so chunk files from a prior (different) snapshot
    // cannot leak into this import. An interrupted download therefore restarts
    // from scratch rather than resuming.
    if target_dir.exists() {
        fs::remove_dir_all(&target_dir).with_context(|| {
            format!("Failed to clear stale target dir {}", target_dir.display())
        })?;
    }
    fs::create_dir_all(&target_dir)?;

    // Operator override for download concurrency (per-immutable-file). The SDK
    // default is 20; clamp to a sane range.
    let parallelism = std::env::var("DUGITE_MITHRIL_DOWNLOAD_PARALLELISM")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .map(|n| n.clamp(1, 32))
        .unwrap_or(20);

    let range = mithril_client::cardano_database_client::ImmutableFileRange::Full;

    info!(
        include_ancillary,
        parallelism, "Downloading Mithril snapshot (Cardano Database V2)..."
    );

    let has_ledger_state = download_with_fallback(
        include_ancillary,
        allow_stale_pparams,
        |include_ancillary| {
            cardano_db.download_unpack(
                &snapshot,
                &range,
                &target_dir,
                mithril_client::cardano_database_client::DownloadUnpackOptions {
                    allow_override: true,
                    include_ancillary,
                    max_parallel_downloads: parallelism,
                },
            )
        },
    )
    .await?;

    // Step 5: Verify the unpacked database against the certified Merkle root.
    //
    // `verify_cardano_database` recomputes the per-immutable-file digests over the
    // unpacked files, rebuilds the Merkle tree, and checks the root against the
    // certificate's signed message — proving the bytes on disk are exactly what
    // >= 2/3 of Cardano stake signed. Skipped only under --skip-certificate-verification.
    if let Some(certificate) = certificate.as_ref() {
        info!("Verifying unpacked database against certificate (Merkle proof)...");
        let verified_digests = cardano_db
            .download_and_verify_digests(certificate, &snapshot)
            .await
            .context("Failed to download/verify Mithril digests")?;
        cardano_db
            .verify_cardano_database(
                certificate,
                &snapshot,
                &range,
                /* allow_missing */ false,
                &target_dir,
                &verified_digests,
            )
            .await
            .context(
                "Mithril Cardano Database verification FAILED — the unpacked snapshot does \
                 not match the certified Merkle root; snapshot rejected",
            )?;
        info!("Database content verified against certificate");
    }

    // Steps 6 to 10.
    put_in_place(
        database_path,
        network_magic,
        &target_dir,
        has_ledger_state,
        allow_stale_pparams,
        certificate.is_some(),
        |from, to| fs::rename(from, to),
    )?;

    // Step 11: Clean up the temporary download directory. The database is whole by now: an
    // import that is killed here need not be repeated.
    info!("Cleaning up temporary files");
    if let Err(e) = fs::remove_dir_all(&target_dir) {
        warn!(error = %e, "Failed to remove temporary download directory");
    }

    info!("Mithril import complete");
    Ok(())
}

/// Replace the database with the import in `target_dir`, steps 6 to 10. Before the first change
/// the database gets a mark that it is not whole, see [`import_marker`], and only after the last
/// one it goes. An error leaves the mark there, as a kill does.
fn put_in_place(
    database_path: &Path,
    network_magic: u64,
    target_dir: &Path,
    has_ledger_state: bool,
    allow_stale_pparams: bool,
    verified: bool,
    rename: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<()> {
    // Step 6: Move immutable chunk files into permanent ImmutableDB storage.
    // ChainDB reads historical blocks directly from these chunk files; the
    // directory is NOT deleted after replay — it is the permanent immutable store.
    let src_immutable = target_dir.join("immutable");
    if !src_immutable.is_dir() {
        anyhow::bail!(
            "Mithril download produced no immutable/ directory at {}",
            src_immutable.display()
        );
    }
    let dest_immutable = database_path.join("immutable");
    refuse_another_chain(database_path, network_magic, &src_immutable)?;
    refuse_unsupported_era(database_path, target_dir)?;
    // Not only in step 7: ending there leaves the mark, and every later import would delete the
    // blocks and download the chain again.
    require_ledger_state(
        &target_dir.join("ledger"),
        has_ledger_state,
        allow_stale_pparams,
    )?;
    import_marker::begin(database_path)
        .context("marking the database as not whole before it is replaced")?;
    #[cfg(test)]
    tests_kill::point()?;
    // From here on only an import of this network can make the database usable again, so it is
    // marked for the network already: an interrupted import of another one is refused too. If
    // that fails, nothing has been replaced yet, and the mark above makes the import run again.
    dugite_storage::chain_db::write_db_marker(database_path, network_magic)
        .context("marking the database for its network before it is replaced")?;

    #[cfg(test)]
    tests_kill::point()?;
    info!("Moving chunk files to permanent storage");
    let only_verified_files = replace_immutable(&src_immutable, &dest_immutable, rename)?;
    #[cfg(test)]
    tests_kill::point()?;

    // Step 7: Replace the Haskell ledger state, which Node::new deserialises directly to
    // skip the full block-replay path.
    replace_ledger_state(
        database_path,
        &target_dir.join("ledger"),
        has_ledger_state,
        allow_stale_pparams,
    )?;

    #[cfg(test)]
    tests_kill::point()?;

    // Step 8: Clear stale dugite ledger snapshots, then the UTxO store.
    //
    // The on-disk LSM UTxO store and any `ledger-snapshot*.bin` reference the
    // previous immutable tip; left in place they would leave phantom UTxOs and
    // cause invalid transaction propagation. The newly-placed haskell-ledger/
    // directory is intentionally kept — Node::new reads from it on startup.
    //
    // Ledger snapshots go FIRST and every removal must succeed: an LSM-mode
    // ledger snapshot keeps its UTxOs in the store, so one left behind over a
    // removed store would describe a UTxO set that no longer exists.
    for entry in fs::read_dir(database_path).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with("ledger-snapshot") {
            info!(file = %name_str, "Removing stale ledger snapshot");
            fs::remove_file(entry.path()).with_context(|| {
                format!("removing stale ledger snapshot {}", entry.path().display())
            })?;
        }
    }
    #[cfg(test)]
    tests_kill::point()?;
    let utxo_store_path = database_path.join("utxo-store");
    if utxo_store_path.exists() {
        info!("Removing stale UTxO store (will be rebuilt during replay)");
        fs::remove_dir_all(&utxo_store_path)
            .with_context(|| format!("removing stale UTxO store {}", utxo_store_path.display()))?;
    }

    #[cfg(test)]
    tests_kill::point()?;

    // Step 9: The clean marker. Without it the first start checks every stored block. The
    // Mithril client writes one for cardano-node too (into the directory above `immutable/`,
    // and before the verification). Chunks 0..=N were verified in Step 5 against the
    // certificate; the chunk after them comes with the signed ancillary archive, and as the
    // last chunk it is checked block by block at every start.
    let clean = verified && only_verified_files;
    mark_if_verified(&dest_immutable, clean)?;
    #[cfg(test)]
    tests_kill::point()?;

    // Step 10: The database is whole. The clean marker has written the blocks through already.
    let ledger_state = database_path.join(crate::node::start_point::MITHRIL_STATE);
    let mut to_write: Vec<&Path> = vec![&ledger_state];
    if !clean {
        to_write.push(&dest_immutable);
    }
    import_marker::finish(database_path, &to_write)
        .context("the import could not be written through to the disk; run it again")
}

/// Refuse to start a node on a database that an import was replacing when it was interrupted.
///
/// A node could cut the chain at the first missing block, or replay what it finds, which can take
/// very long, and neither is what the operator asked for. It cannot finish the import either:
/// that needs the download. Deleting the rest and syncing from genesis is left to the operator.
pub(crate) fn refuse_unfinished_import(database_path: &Path) -> Result<()> {
    let marker = database_path.join(import_marker::UNFINISHED_IMPORT);
    let unfinished = import_marker::is_unfinished(database_path)
        .with_context(|| format!("cannot look for {}", marker.display()))?;
    anyhow::ensure!(
        !unfinished,
        "The start stops: a Mithril import into {} has not ended. It is still running, or it was \
         interrupted while it replaced the database, and a part of the blocks or of the ledger \
         state may be missing or old. Nothing was changed. Run `dugite-node mithril-import` again \
         with this --database-path, or delete everything in that directory to sync from genesis. \
         Do not delete only {}",
        database_path.display(),
        marker.display(),
    );
    Ok(())
}

/// Whether there is a block in the ImmutableDB of `database_path`, or a damaged file where the
/// first one should be: a node checks its blocks at the start, and says what is wrong with them.
fn holds_blocks(database_path: &Path) -> Result<bool> {
    use dugite_storage::immutable_validation::FirstBlock;
    Ok(first_block_of(&database_path.join("immutable"))? != FirstBlock::NoBlock)
}

/// Delete the blocks of a database that an import was replacing when it was interrupted. No node
/// starts on them. A volume that is sized for one chain has no room for them beside the next
/// download.
fn remove_interrupted_import(database_path: &Path) {
    warn!(
        path = %database_path.display(),
        "An earlier import was interrupted while it replaced the database: importing again"
    );
    let immutable = database_path.join("immutable");
    match fs::remove_dir_all(&immutable) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => warn!(
            error = %e,
            path = %immutable.display(),
            "The blocks of the interrupted import cannot be deleted yet; the disk needs room for \
             them and for the download"
        ),
    }
}

/// Delete the download that an import left which was killed after its last step.
///
/// Only inside the database directory, whose lock is held: another temporary folder may be in
/// use by an import into another database.
fn remove_own_download(database_path: &Path, target_dir: &Path) {
    let (Ok(database), Ok(target)) = (database_path.canonicalize(), target_dir.canonicalize())
    else {
        return;
    };
    if !target.starts_with(&database) {
        return;
    }
    info!(path = %target.display(), "Removing the temporary files of an earlier import");
    if let Err(e) = fs::remove_dir_all(&target) {
        warn!(error = %e, "Failed to remove the temporary files of an earlier import");
    }
}

/// Run `download`, which is told whether to fetch the ancillary archive too. The answer is
/// whether the download that succeeded had it, and with it a ledger state.
///
/// Without the ancillary archive there is no live ledger state, so the node would fall back to
/// genesis-default protocol parameters at the imported tip (issue #335). Its failure is fatal
/// unless the caller opted into the stale-PParams path. Then the download is repeated without
/// it, and the ledger state is derived by replaying from genesis.
async fn download_with_fallback<F, D>(
    include_ancillary: bool,
    allow_stale_pparams: bool,
    mut download: F,
) -> Result<bool>
where
    F: FnMut(bool) -> D,
    D: std::future::Future<Output = Result<()>>,
{
    match download(include_ancillary).await {
        Ok(()) => Ok(include_ancillary),
        Err(e) if include_ancillary && allow_stale_pparams => {
            warn!(
                error = format!("{e:#}"),
                "Snapshot download (with ancillary) failed — retrying WITHOUT ancillary \
                 because --allow-stale-pparams was set. Querying protocol-parameters will \
                 return stale values until the chain is replayed from genesis (issue #335)."
            );
            download(false)
                .await
                .context("Mithril snapshot download failed (no-ancillary fallback)")?;
            Ok(false)
        }
        Err(e) => Err(e).context("Mithril snapshot download/unpack failed"),
    }
}

/// End the import if the ancillary archive was fetched and no ledger state was unpacked to `new`,
/// unless the caller opted into the stale-PParams path.
fn require_ledger_state(new: &Path, has_new: bool, allow_stale_pparams: bool) -> Result<()> {
    anyhow::ensure!(
        !has_new || allow_stale_pparams || new.is_dir(),
        "Ancillary requested but no ledger/ directory was unpacked. Without it the \
         imported ledger state would use genesis-default protocol parameters \
         (issue #335). Re-run with --allow-stale-pparams to override (NOT recommended)."
    );
    Ok(())
}

/// Put the unpacked ledger state `new` where the next start looks for one, and delete that of
/// an earlier import. The stored chain is the new one already.
///
/// Without a new state (`has_new` is false) the next start has to replay the chain. An older
/// state left there would be imported instead. `new` can exist all the same: the client moves
/// the files there one by one, and a download that failed may have left some of them.
fn replace_ledger_state(
    database_path: &Path,
    new: &Path,
    has_new: bool,
    allow_stale_pparams: bool,
) -> Result<()> {
    use crate::node::start_point;
    require_ledger_state(new, has_new, allow_stale_pparams)?;
    let new = (has_new && new.is_dir()).then_some(new);
    if new.is_none() {
        if !has_new {
            info!(
                "Imported without the ancillary archive; the next `dugite-node run` will derive \
                 the ledger state by replaying the certified chunks from genesis"
            );
        } else {
            warn!(
                "No ledger/ directory was unpacked; proceeding with genesis-default \
                 protocol parameters because --allow-stale-pparams was set (issue #335)."
            );
        }
    }

    // Under its other names too: a start that was killed while it renamed the folder leaves
    // it there, and the next one gives it back its name.
    for old in [
        start_point::MITHRIL_STATE,
        start_point::MITHRIL_STATE_TRIED,
        start_point::MITHRIL_STATE_DONE,
    ] {
        let old = database_path.join(old);
        let remove = || {
            #[cfg(test)]
            start_point::tests_failed_read::check(&old)?;
            fs::remove_dir_all(&old)
        };
        match remove() {
            Ok(()) => info!(path = %old.display(), "Removed the ledger state of an earlier import"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "The import is not complete: the ledger state of an earlier import in {} \
                         cannot be deleted, and a later start would use it or stop at it. Delete \
                         that folder \
                         (it must not be a mount point) and run the import again",
                        old.display()
                    )
                })
            }
        }
    }

    if let Some(new) = new {
        let place = database_path.join(start_point::MITHRIL_STATE);
        if let Err(e) = fs::rename(new, &place) {
            warn!(error = %e, "rename of ledger/ failed, falling back to copy");
            copy_dir_recursive(new, &place)?;
        }
        info!(path = %place.display(), "Haskell ledger state saved");
    }
    Ok(())
}

/// Refuse to import `network_magic` over the database of another network, as far as that
/// can be told without the download.
fn refuse_another_network(database_path: &Path, network_magic: u64) -> Result<()> {
    use dugite_storage::immutable_validation::FirstBlock;
    if dugite_storage::chain_db::check_db_marker(database_path, network_magic)? {
        return Ok(());
    }
    if let FirstBlock::Block {
        byron_magic: Some(found),
        ..
    } = first_block_of(&database_path.join("immutable"))?
    {
        anyhow::ensure!(
            u64::from(found) == network_magic,
            "{} has no network marker, and its first block is of network magic {found}, not \
             {network_magic}. Nothing was changed. Check --database-path and --network-magic, \
             or remove the old database",
            database_path.display(),
        );
    }
    Ok(())
}

/// Refuse to replace a chain that is not the downloaded one in `src`.
///
/// Only for a database without a marker. An import has no genesis file, so the download
/// says what the first block of this network follows. An old chain whose first block is
/// damaged is replaced: an import is the way to repair it.
fn refuse_another_chain(database_path: &Path, network_magic: u64, src: &Path) -> Result<()> {
    use dugite_storage::immutable_validation::FirstBlock;
    if dugite_storage::chain_db::check_db_marker(database_path, network_magic)? {
        return Ok(());
    }
    let old = first_block_of(&database_path.join("immutable"))?;
    let new = first_block_of(src)?;
    if let (FirstBlock::Block { prev: old, .. }, FirstBlock::Block { prev: new, .. }) = (old, new) {
        let name = |p: Option<dugite_primitives::hash::Hash32>| {
            p.map_or("no block".to_string(), |h| h.to_string())
        };
        anyhow::ensure!(
            old == new,
            "{} has no network marker, and its chain is not the one of network magic \
             {network_magic}: its first block follows {}, and the first block of the import \
             follows {}. The stored chain was not changed. Check --database-path and \
             --network-magic, or remove the old database",
            database_path.display(),
            name(old),
            name(new),
        );
    }
    Ok(())
}

/// Refuse a download that goes on in an era this program does not support: no start would get
/// past it, and the database that is there may be one this program can use.
fn refuse_unsupported_era(database_path: &Path, target_dir: &Path) -> Result<()> {
    let immutable = target_dir.join("immutable");
    if let Some(found) = dugite_storage::immutable_validation::unsupported_end(&immutable)? {
        anyhow::bail!(
            "The import stops: in the downloaded snapshot, {found}. The download is intact, but \
             this version cannot follow this network. The database in {} was not replaced. Use a \
             version of dugite that supports this era. The download in {} can be deleted",
            database_path.display(),
            target_dir.display(),
        );
    }
    Ok(())
}

/// The slot of the block is not used, so any chunk size will do.
fn first_block_of(immutable: &Path) -> Result<dugite_storage::immutable_validation::FirstBlock> {
    Ok(dugite_storage::immutable_validation::first_block(
        immutable, 1,
    )?)
}

/// Put the chunk files of the import in the place of the old ones. Returns whether
/// the database now holds the files of the import themselves and nothing else.
fn replace_immutable(
    src: &Path,
    dest: &Path,
    rename: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<bool> {
    // What is there from now on is not clean until this import says so, also if
    // the removal below stops half-way.
    dugite_storage::immutable_db::remove_clean_marker(dest)
        .context("removing the clean marker of the old immutable directory")?;
    // Remove any pre-existing immutable directory so stale chunk files from a
    // prior run cannot pollute the new import (hash_index.dat is rebuilt on open).
    let mut only_these_files = true;
    if dest.exists() {
        if let Err(e) = fs::remove_dir_all(dest) {
            only_these_files = false;
            warn!(error = %e, "Failed to remove old immutable directory before import");
        }
    }
    if let Err(e) = rename(src, dest) {
        // rename can fail across filesystems (e.g. tmpfs -> APFS); fall back to copy.
        warn!(error = %e, "rename failed, falling back to copy");
        copy_dir_recursive(src, dest)?;
        // The verified files were the ones that were copied.
        only_these_files = false;
    }
    Ok(only_these_files)
}

/// Write the clean marker if the files in `immutable` are the ones that were verified.
fn mark_if_verified(immutable: &Path, verified: bool) -> Result<()> {
    if verified {
        info!("Writing the imported files through to the disk");
        dugite_storage::immutable_db::mark_verified_import(immutable)
            .context("writing the clean marker of the imported immutable directory")?;
    } else {
        warn!(
            "The files in the database are not all known to be the verified ones, so the first \
             start of the node checks every stored block"
        );
    }
    Ok(())
}

/// Copy a directory recursively (fallback when rename fails across filesystems).
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        #[cfg(test)]
        tests_kill::point()?;
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else {
            fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

/// Iterate blocks from cardano-node immutable chunk files in sequential order.
///
/// This is used for fast ledger replay after Mithril import. Reading chunk files
/// sequentially is orders of magnitude faster than random LSM lookups because
/// chunk files are already laid out in block order on disk.
///
/// Uses secondary index entries for block boundaries to avoid redundant
/// decode — the callback receives raw CBOR slices that are decoded once by the
/// caller for ledger application.
///
/// `start_after_slot` enables gap-fill skipping (issue #502): when the caller's
/// ledger tip is at slot `s`, passing `start_after_slot = s` makes this function
/// binary-search the chunk list to find the first chunk that may contain blocks
/// past `s`. Pass `0` to iterate from genesis (e.g. for offline dump/replay).
/// `byron_epoch_length` is required for slot computation on Byron blocks during
/// the binary-search probe and may be `0` when `start_after_slot == 0`.
///
/// Calls the provided callback for each block in order. The callback receives
/// the raw CBOR bytes. Returns the total number of blocks iterated.
///
/// The block boundaries of a chunk without a secondary index are probed, and the
/// bytes of its blocks are not checked. The node's own replay does not accept such a
/// chunk: [`replay_indexed_chunk_files`].
pub fn replay_from_chunk_files<F>(
    immutable_dir: &Path,
    start_after_slot: u64,
    byron_epoch_length: u64,
    on_block: F,
) -> Result<u64>
where
    F: FnMut(&[u8]) -> Result<()>,
{
    replay_chunks(
        immutable_dir,
        start_after_slot,
        byron_epoch_length,
        false,
        on_block,
    )
}

/// As [`replay_from_chunk_files`], for a ledger that is kept: a chunk that holds data
/// and has no index is [`ChunkCorruption::NoIndex`]. Without the CRC of the index a
/// changed byte of a block that still decodes would go into the ledger unseen.
///
/// The open of the ImmutableDB lets no such chunk pass, so the index went after it.
/// The next start checks the blocks and writes the index again.
pub fn replay_indexed_chunk_files<F>(
    immutable_dir: &Path,
    start_after_slot: u64,
    byron_epoch_length: u64,
    on_block: F,
) -> Result<u64>
where
    F: FnMut(&[u8]) -> Result<()>,
{
    replay_chunks(
        immutable_dir,
        start_after_slot,
        byron_epoch_length,
        true,
        on_block,
    )
}

fn replay_chunks<F>(
    immutable_dir: &Path,
    start_after_slot: u64,
    byron_epoch_length: u64,
    needs_index: bool,
    mut on_block: F,
) -> Result<u64>
where
    F: FnMut(&[u8]) -> Result<()>,
{
    let mut chunk_numbers: Vec<u64> = Vec::new();
    for entry in fs::read_dir(immutable_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if let Some(num_str) = name_str.strip_suffix(".chunk") {
            if let Ok(num) = num_str.parse::<u64>() {
                chunk_numbers.push(num);
            }
        }
    }
    chunk_numbers.sort();

    // Gap-fill optimization (#502): when start_after_slot > 0, skip whole
    // chunks whose blocks are already applied. Without this, a fresh Mithril
    // import that lands a few hundred slots behind the immutable tip iterates
    // every chunk entry from genesis (4.3M on preview, ~10M on mainnet) just
    // to apply ~20 blocks.
    let start_idx = find_replay_start_chunk_idx(&chunk_numbers, start_after_slot, |chunk_num| {
        read_chunk_first_block_slot(immutable_dir, chunk_num, byron_epoch_length)
    })?;

    let mut total_blocks = 0u64;
    // Hash of the last block replayed, so the first block of the next
    // index-less chunk can be checked against it. After an indexed chunk it
    // is the header hash its last secondary-index entry records. Unknown
    // only at the start of the replay (or after chunks that were skipped).
    let mut last_hash: Option<Hash32> = None;

    for chunk_num in &chunk_numbers[start_idx..] {
        let chunk_path = immutable_dir.join(format!("{chunk_num:05}.chunk"));
        let secondary_path = immutable_dir.join(format!("{chunk_num:05}.secondary"));

        // Fast path: use secondary index for block boundaries (no full decode)
        let secondary = match read_chunk_file(&secondary_path) {
            Ok(data) => Some(data),
            Err(e) if e.source.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        if let Some(secondary) = secondary {
            let (count, indexed_last_hash) =
                replay_chunk_with_index(&chunk_path, &secondary, &mut on_block)?;
            if count > 0 {
                total_blocks += count;
                last_hash = indexed_last_hash;
                continue;
            }
        }

        if needs_index {
            let chunk_len = read_chunk_file(&chunk_path)?.len() as u64;
            if chunk_len > 0 {
                return Err(ChunkCorruption::NoIndex {
                    chunk: chunk_path,
                    chunk_len,
                }
                .into());
            }
            continue;
        }

        // Fallback: sequential CBOR probe for block boundaries (no full decode)
        warn!(
            chunk = %chunk_path.display(),
            "The chunk has no secondary index. Its blocks are found by probing, and their \
             bytes are not checked"
        );
        let count = replay_chunk_sequential(
            &chunk_path,
            byron_epoch_length,
            &mut last_hash,
            &mut on_block,
        )?;
        total_blocks += count;
    }

    Ok(total_blocks)
}

/// Locate the first chunk index that may contain blocks past `start_after_slot`.
///
/// Binary-searches `chunk_numbers` (already sorted ascending) by probing each
/// chunk's first block slot via `chunk_first_slot`. Returns the start of the
/// range that must be scanned to find all blocks > `start_after_slot`.
///
/// The result is the smallest index `i` such that `chunk_first_slot(i) > start_after_slot`,
/// minus one — the step-back includes any straggler blocks in the boundary chunk
/// whose slots lie between `chunk_first_slot(i-1)` and `start_after_slot`.
///
/// When `start_after_slot == 0` (full replay from genesis) or the chunk list is
/// empty, returns 0 without probing.
///
/// A chunk without a first slot (`None`: empty, missing, corrupt) says nothing about
/// where the target is, so the next chunk that has one answers for it. An epoch or
/// more without blocks leaves empty chunks, and taking one for a chunk after the
/// target began the replay far too early. With none up to the end of the range, the
/// search goes on before it, so that no block is left out.
fn find_replay_start_chunk_idx<F>(
    chunk_numbers: &[u64],
    start_after_slot: u64,
    mut chunk_first_slot: F,
) -> Result<usize>
where
    F: FnMut(u64) -> Result<Option<u64>>,
{
    if start_after_slot == 0 || chunk_numbers.is_empty() {
        return Ok(0);
    }

    let mut lo = 0usize;
    let mut hi = chunk_numbers.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        let mut probe = mid;
        let slot = loop {
            if probe == hi {
                break None;
            }
            match chunk_first_slot(chunk_numbers[probe])? {
                None => probe += 1,
                slot => break slot,
            }
        };
        match slot {
            Some(slot) if slot <= start_after_slot => lo = probe + 1,
            _ => hi = mid,
        }
    }
    Ok(lo.saturating_sub(1))
}

/// Read the first block's slot for a chunk, used by [`find_replay_start_chunk_idx`]
/// to binary-search for the gap-fill start chunk without iterating every block.
///
/// The slot is taken from the secondary index entry 0's `block_or_ebb` field
/// (bytes 48..56). cardano-node serialises `BlockOrEBB` as a raw u64 BE:
///
///   * for Shelley+ blocks and Byron main blocks the value is the absolute
///     `SlotNo`,
///   * for a Byron EBB the value is its `EpochNo`, which in the Byron layout
///     (one chunk per epoch) is the chunk number. dugite writes the same.
///
/// Read as a slot, an EBB's epoch number is far too small. The binary search
/// then treats the chunk as starting before the target and moves right, past
/// the chunk that holds the target. So an EBB-first chunk is recognised from
/// its first block's envelope (`[0, ebb]`, CBOR `0x82 0x00`, the test
/// `ImmutableDB::first_block_is_ebb_envelope` uses), and its slot is the
/// first slot of its epoch: `epoch * byron_epoch_length`. An EBB entry whose
/// value is not the chunk number was written by an older dugite that stored
/// the absolute slot, and is taken as it is.
///
/// Returns `None` on missing files, empty chunks, a missing/short secondary
/// index, a chunk that ends before the block its index names, or an EBB-first chunk
/// when `byron_epoch_length` is unknown (zero). Callers treat `None` as a hint to
/// include the chunk in replay rather than risk dropping a block.
///
/// A file that is there and cannot be read is an error. As `None` it would send the
/// search to an earlier chunk, down to a replay from genesis; as "no EBB" it would
/// send it past the chunk it looks for.
fn read_chunk_first_block_slot(
    immutable_dir: &Path,
    chunk_num: u64,
    byron_epoch_length: u64,
) -> Result<Option<u64>> {
    let chunk_path = immutable_dir.join(format!("{chunk_num:05}.chunk"));
    let secondary_path = immutable_dir.join(format!("{chunk_num:05}.secondary"));

    // Fast path: read slot directly from the on-disk secondary index entry 0.
    // No decoder dependency; for an EBB-first chunk, two bytes of the block.
    let missing = |e: &ChunkReadError| e.source.kind() == std::io::ErrorKind::NotFound;
    let secondary_data = match read_chunk_file(&secondary_path) {
        Ok(data) => data,
        Err(e) if missing(&e) => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    if let Some(entry) = SecondaryIndexEntry::from_bytes(&secondary_data) {
        if entry.block_or_ebb == chunk_num {
            match block_is_ebb_envelope(&chunk_path, entry.block_offset) {
                Ok(true) if byron_epoch_length == 0 => return Ok(None),
                Ok(true) => return Ok(Some(chunk_num.saturating_mul(byron_epoch_length))),
                Ok(false) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::UnexpectedEof
                    ) =>
                {
                    return Ok(None)
                }
                Err(source) => {
                    return Err(ChunkReadError {
                        file: chunk_path,
                        source,
                    }
                    .into())
                }
            }
        }
        return Ok(Some(entry.block_or_ebb));
    }

    // Fallback (no secondary index): probe the chunk for the first CBOR item
    // and decode just enough to extract the slot. This path is only exercised
    // for partial / un-finalised chunks.
    let chunk_data = match read_chunk_file(&chunk_path) {
        Ok(data) => data,
        Err(e) if missing(&e) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let chunk_len = chunk_data.len();
    let (block_start, block_end) = probe_first_cbor_item(&chunk_data);
    if block_start >= chunk_len || block_end > chunk_len || block_start >= block_end {
        return Ok(None);
    }
    match dugite_serialization::decode_block_minimal_with_byron_epoch_length(
        &chunk_data[block_start..block_end],
        byron_epoch_length,
    ) {
        Ok(block) => Ok(Some(block.slot().0)),
        Err(_) => Ok(None),
    }
}

/// Scan a chunk buffer for the first valid CBOR item, returning its byte range.
/// Returns `(len, len)` (empty range) when no item is found.
fn probe_first_cbor_item(chunk_data: &[u8]) -> (usize, usize) {
    let mut offset = 0;
    while offset < chunk_data.len() {
        let remaining = &chunk_data[offset..];
        match cbor_item_size(remaining) {
            Some(size) if size > 0 => return (offset, offset + size),
            _ => offset += 1,
        }
    }
    (chunk_data.len(), chunk_data.len())
}

/// Whether the block at `offset` of a chunk file is a Byron Epoch Boundary
/// Block: its envelope is `[0, ebb]`, CBOR `0x82 0x00`, where a Byron main
/// block is `0x82 0x01` and a Shelley+ block carries its own era tag.
fn block_is_ebb_envelope(chunk_path: &Path, offset: u64) -> std::io::Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    let mut buf = [0u8; 2];
    let mut file = fs::File::open(chunk_path)?;
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut buf)?;
    Ok(buf == [0x82, 0x00])
}

/// Replay a single chunk file using secondary index for block boundaries.
/// Returns raw CBOR slices without a full block decode (the caller decodes once).
/// No block is handed over whose bytes differ from the CRC the index has for them.
fn replay_chunk_with_index<F>(
    chunk_path: &Path,
    secondary_data: &[u8],
    on_block: &mut F,
) -> Result<(u64, Option<Hash32>)>
where
    F: FnMut(&[u8]) -> Result<()>,
{
    let chunk_data = read_chunk_file(chunk_path)?;

    let mut entries = Vec::new();
    let mut offset = 0;
    while offset + 56 <= secondary_data.len() {
        if let Some(entry) = SecondaryIndexEntry::from_bytes(&secondary_data[offset..]) {
            entries.push(entry);
        }
        offset += 56;
    }

    // Blocks before the first entry's: their entries are gone. (After it, the
    // block before a lost entry reaches too far, and its CRC shows that.)
    if let Some(first) = entries.first().filter(|e| e.block_offset != 0) {
        return Err(ChunkCorruption::Gap {
            chunk: chunk_path.to_path_buf(),
            offset: 0,
            detail: format!(
                "the first block in the secondary index is at byte {}",
                first.block_offset
            ),
        }
        .into());
    }

    let mut count = 0u64;
    for i in 0..entries.len() {
        let entry = &entries[i];
        let block_start = entry.block_offset as usize;
        let block_end = if i + 1 < entries.len() {
            entries[i + 1].block_offset as usize
        } else {
            chunk_data.len()
        };

        // An entry whose bytes are not inside the chunk (or are empty, or
        // run backwards) is a block that cannot be read, not one to step
        // over: dropping it, and the block before it when it is the NEXT
        // entry's offset that is bad, would leave the ledger missing blocks.
        if block_start >= block_end || block_end > chunk_data.len() {
            return Err(ChunkCorruption::IndexOutOfRange {
                chunk: chunk_path.to_path_buf(),
                entry: i,
                start: block_start as u64,
                end: block_end as u64,
                chunk_len: chunk_data.len() as u64,
            }
            .into());
        }

        // A block the index lists that does not decode is corruption, not a
        // slice to step over: the callback reports it and replay stops here.
        let block = &chunk_data[block_start..block_end];
        let crc = CrcCheck::of(entry._checksum, block);
        if let CrcCheck::Mismatch { expected, actual } = crc {
            return Err(ChunkCorruption::ChecksumMismatch {
                chunk: chunk_path.to_path_buf(),
                offset: block_start as u64,
                len: block.len(),
                expected,
                actual,
            }
            .into());
        }
        on_block(block)
            .map_err(|e| locate_block_error(e, chunk_path, block_start as u64, block, crc))?;
        count += 1;
    }

    // The header hash the last entry records is the hash the next block of
    // the chain names as its parent (Haskell compares the same value,
    // `Secondary.headerHash`, in `checkNext`). A zero hash is "not recorded".
    let last_hash = entries
        .last()
        .map(|e| Hash32::from_bytes(e._header_hash))
        .filter(|h| *h != Hash32::ZERO);
    Ok((count, last_hash))
}

/// Replay a single chunk file by sequential CBOR probing.
///
/// There is no secondary index, so the probe cannot tell a block that fails
/// to decode from a slice that was never a block. Slices that are not blocks
/// are stepped over only before the first block of the chunk. A chunk file
/// is a plain concatenation of blocks, so once one block has been accepted
/// the next block starts exactly where it ends: bytes there that do not
/// decode are an undecodable block, not padding. Every accepted block must
/// also name the previously accepted block as its parent, across chunks
/// (`last_hash`), or a block was lost between them.
fn replay_chunk_sequential<F>(
    chunk_path: &Path,
    byron_epoch_length: u64,
    last_hash: &mut Option<Hash32>,
    on_block: &mut F,
) -> Result<u64>
where
    F: FnMut(&[u8]) -> Result<()>,
{
    let chunk_data = read_chunk_file(chunk_path)?;

    let gap = |offset: usize, detail: String| -> anyhow::Error {
        ChunkCorruption::Gap {
            chunk: chunk_path.to_path_buf(),
            offset: offset as u64,
            detail,
        }
        .into()
    };

    let mut count = 0u64;
    let mut offset = 0;
    // True while `offset` is the end of the block just accepted: the next
    // block must start here.
    let mut at_block_boundary = false;
    while offset < chunk_data.len() {
        let remaining = &chunk_data[offset..];
        // Validate the probed boundary actually yields a decodable block
        // before invoking the callback. Without this gate, every random
        // byte sequence inside a block body that looks like a CBOR item
        // (which is very common: tx CBOR has nested arrays/maps/strings)
        // would call into the callback and log "decode failed" warnings.
        let probed = match cbor_item_size(remaining) {
            Some(size) if size > 0 => {
                dugite_serialization::decode_block_minimal_with_byron_epoch_length(
                    &remaining[..size],
                    byron_epoch_length,
                )
                .map(|block| (size, block))
                .map_err(|e| e.to_string())
            }
            _ => Err("not a complete CBOR item".to_string()),
        };
        let (item_size, block) = match probed {
            Ok(found) => found,
            Err(detail) if at_block_boundary => {
                return Err(gap(
                    offset,
                    format!(
                        "the bytes after the last accepted block are not a block ({detail}); \
                         {} bytes of the chunk remain",
                        remaining.len()
                    ),
                ));
            }
            Err(_) => {
                offset += 1;
                continue;
            }
        };
        if let Some(expected) = last_hash.as_ref() {
            if block.prev_hash() != expected {
                return Err(gap(
                    offset,
                    format!(
                        "the block at slot {} names parent {} but the last accepted block is {}: \
                         a block between them did not decode",
                        block.slot().0,
                        block.prev_hash().to_hex(),
                        expected.to_hex()
                    ),
                ));
            }
        }
        on_block(&remaining[..item_size]).map_err(|e| {
            let block = &remaining[..item_size];
            locate_block_error(e, chunk_path, offset as u64, block, CrcCheck::NotRecorded)
        })?;
        *last_hash = Some(*block.hash());
        count += 1;
        offset += item_size;
        at_block_boundary = true;
    }

    Ok(count)
}

/// A parsed block: (slot, hash, block_number, raw_cbor)
#[cfg(test)]
type ParsedBlock = (SlotNo, Hash32, BlockNo, Vec<u8>);

/// Parse a chunk file using the secondary index for block boundaries.
///
/// Uses memory-mapped I/O for the chunk file to avoid loading the entire file
/// into memory. The secondary index is small enough to read directly.
#[cfg(test)]
fn parse_chunk_with_index(
    chunk_path: &Path,
    secondary_path: &Path,
    checksum_failures: &mut u64,
) -> Result<Vec<ParsedBlock>> {
    let secondary_data = fs::read(secondary_path).context("Failed to read secondary index file")?;

    // Memory-map the chunk file instead of reading it entirely into memory
    let chunk_file = fs::File::open(chunk_path).context("Failed to open chunk file")?;
    // SAFETY: File is opened read-only and not modified externally during the lifetime of this Mmap.
    let chunk_data = unsafe { Mmap::map(&chunk_file).context("Failed to mmap chunk file")? };

    // Parse secondary index entries (56 bytes each, no header)
    let mut entries = Vec::new();
    let mut offset = 0;
    while offset + 56 <= secondary_data.len() {
        if let Some(entry) = SecondaryIndexEntry::from_bytes(&secondary_data[offset..]) {
            entries.push(entry);
        }
        offset += 56;
    }

    if entries.is_empty() {
        return Ok(Vec::new());
    }

    let mut blocks = Vec::with_capacity(entries.len());

    for i in 0..entries.len() {
        let entry = &entries[i];
        let block_start = entry.block_offset as usize;

        // Block end is either the next block's offset or the end of the chunk file
        let block_end = if i + 1 < entries.len() {
            entries[i + 1].block_offset as usize
        } else {
            chunk_data.len()
        };

        if block_start >= chunk_data.len() || block_end > chunk_data.len() {
            warn!(
                block_start,
                block_end,
                chunk_len = chunk_data.len(),
                "Invalid block offset in secondary index, skipping"
            );
            continue;
        }

        let block_cbor = &chunk_data[block_start..block_end];

        // Verify CRC32 checksum from secondary index
        if entry._checksum != 0 && !verify_block_checksum(block_cbor, entry._checksum) {
            *checksum_failures += 1;
            warn!(
                chunk = %chunk_path.display(),
                offset = block_start,
                expected_crc = entry._checksum,
                actual_crc = crc32fast::hash(block_cbor),
                "Block CRC32 checksum mismatch"
            );
            // Continue importing — the block may still be valid (checksum
            // could be computed over a different range in some eras)
        }

        // Extract block identity (slot + block_no) via the in-house
        // serialization layer. The hash comes from the secondary index;
        // we trust the index over re-decoding the header.
        match dugite_serialization::extract_block_identity(block_cbor) {
            Ok((slot, block_no, _header_hash)) => {
                let hash = Hash32::from_bytes(entry._header_hash);
                blocks.push((slot, hash, block_no, block_cbor.to_vec()));
            }
            Err(e) => {
                // Log but continue — might be an EBB or corrupted block
                debug!(
                    chunk = %chunk_path.display(),
                    offset = block_start,
                    error = %e,
                    "Failed to decode block from chunk file"
                );
            }
        }
    }

    Ok(blocks)
}

/// Parse a chunk file by sequential CBOR decoding (fallback when no secondary index).
///
/// Uses memory-mapped I/O and proper CBOR size probing to avoid O(n^2)
/// byte-by-byte scanning on decode failures.
#[cfg(test)]
fn parse_chunk_sequential(chunk_path: &Path) -> Result<Vec<ParsedBlock>> {
    let chunk_file = fs::File::open(chunk_path).context("Failed to open chunk file")?;
    let chunk_len = chunk_file.metadata()?.len() as usize;
    if chunk_len == 0 {
        return Ok(Vec::new());
    }

    // SAFETY: File is opened read-only and not modified externally during the lifetime of this Mmap.
    let chunk_data = unsafe { Mmap::map(&chunk_file).context("Failed to mmap chunk file")? };

    let mut blocks = Vec::new();
    let mut offset = 0;

    while offset < chunk_data.len() {
        let remaining = &chunk_data[offset..];
        if remaining.is_empty() {
            break;
        }

        // First, probe the CBOR item size to know how many bytes to skip
        // regardless of whether the in-house decoder can decode this particular era/block.
        let item_size = match cbor_item_size(remaining) {
            Some(size) if size > 0 => size,
            _ => {
                // Not valid CBOR at this offset — skip one byte
                offset += 1;
                continue;
            }
        };

        // Try to decode the CBOR item as a Cardano block
        match dugite_serialization::extract_block_identity(&remaining[..item_size]) {
            Ok((slot, block_no, hash)) => {
                blocks.push((slot, hash, block_no, remaining[..item_size].to_vec()));
            }
            Err(_) => {
                // Valid CBOR but not a decodable Cardano block (e.g. EBB) — skip it
            }
        }

        offset += item_size;
    }

    Ok(blocks)
}

/// Determine the size of the next CBOR item in a byte slice
fn cbor_item_size(data: &[u8]) -> Option<usize> {
    let mut decoder = minicbor::Decoder::new(data);
    let start = decoder.position();
    skip_item(&mut decoder).ok()?;
    Some(decoder.position() - start)
}

/// Recursively skip one CBOR data item in the decoder.
fn skip_item(decoder: &mut minicbor::Decoder) -> Result<(), minicbor::decode::Error> {
    use minicbor::data::Type;
    match decoder.datatype()? {
        Type::Array | Type::ArrayIndef => {
            let len = decoder.array()?;
            if let Some(n) = len {
                for _ in 0..n {
                    skip_item(decoder)?;
                }
            } else {
                loop {
                    if decoder.datatype()? == Type::Break {
                        decoder.skip()?;
                        break;
                    }
                    skip_item(decoder)?;
                }
            }
            Ok(())
        }
        Type::Map | Type::MapIndef => {
            let len = decoder.map()?;
            if let Some(n) = len {
                for _ in 0..n {
                    skip_item(decoder)?;
                    skip_item(decoder)?;
                }
            } else {
                loop {
                    if decoder.datatype()? == Type::Break {
                        decoder.skip()?;
                        break;
                    }
                    skip_item(decoder)?;
                    skip_item(decoder)?;
                }
            }
            Ok(())
        }
        Type::Tag => {
            decoder.tag()?;
            skip_item(decoder)
        }
        _ => {
            decoder.skip()?;
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Ancillary verification keys per network
// ---------------------------------------------------------------------------
//
// These are hex-encoded JSON byte arrays (the same encoding Mithril uses for
// genesis verification keys). Each decodes to a 32-byte Ed25519 public key
// used to verify the ancillary manifest signature.
//
// Source: mithril-infra/configuration/<env>/ancillary.vkey

#[allow(dead_code)]
/// Preview ancillary verification key.
const PREVIEW_ANCILLARY_VKEY: &str = "5b3138392c3139322c3231362c3135302c3131342c3231362c3233372c3231302c34352c31382c32312c3139362c3230382c3234362c3134362c322c3235322c3234332c3235312c3139372c32382c3135372c3230342c3134352c33302c31342c3232382c3136382c3132392c38332c3133362c33365d";

#[allow(dead_code)]
/// Preprod ancillary verification key.
const PREPROD_ANCILLARY_VKEY: &str = "5b3138392c3139322c3231362c3135302c3131342c3231362c3233372c3231302c34352c31382c32312c3139362c3230382c3234362c3134362c322c3235322c3234332c3235312c3139372c32382c3135372c3230342c3134352c33302c31342c3232382c3136382c3132392c38332c3133362c33365d";

#[allow(dead_code)]
/// Mainnet ancillary verification key.
const MAINNET_ANCILLARY_VKEY: &str = "5b32332c37312c39362c3133332c34372c3235332c3232362c3133362c3233352c35372c3136342c3130362c3138362c322c32312c32392c3132302c3136332c38392c3132312c3137372c3133382c3230382c3133382c3231342c39392c35382c32322c302c35382c332c36395d";

/// Look up the ancillary verification key (raw Mithril hex-JSON encoding) for a
/// given network magic, as accepted by `ClientBuilder::set_ancillary_verification_key`.
/// Returns `None` for unknown/private networks.
fn ancillary_verification_key_hex(network_magic: u64) -> Option<&'static str> {
    match network_magic {
        764824073 => Some(MAINNET_ANCILLARY_VKEY),
        2 => Some(PREVIEW_ANCILLARY_VKEY),
        1 => Some(PREPROD_ANCILLARY_VKEY),
        _ => None,
    }
}

/// Write `blocks` (`(slot, cbor)`, in order) to `NNNNN.chunk` in `dir`, the
/// way cardano-node lays a chunk out: the blocks back to back, and, when
/// `with_index`, a `NNNNN.secondary` with one 56-byte entry per block. Each
/// entry records the block's header hash when the block decodes, and no CRC.
#[cfg(test)]
pub(crate) fn write_test_chunk(
    dir: &Path,
    chunk_number: u64,
    blocks: &[(u64, Vec<u8>)],
    with_index: bool,
) {
    write_test_chunk_with_crc(dir, chunk_number, blocks, with_index, |_, _| 0);
}

/// As [`write_test_chunk`], recording `crc(i, bytes)` for entry `i`.
#[cfg(test)]
pub(crate) fn write_test_chunk_with_crc(
    dir: &Path,
    chunk_number: u64,
    blocks: &[(u64, Vec<u8>)],
    with_index: bool,
    crc: impl Fn(usize, &[u8]) -> u32,
) {
    let mut chunk = Vec::new();
    let mut secondary = Vec::new();
    for (i, (slot, cbor)) in blocks.iter().enumerate() {
        let mut entry = vec![0u8; 56];
        entry[0..8].copy_from_slice(&(chunk.len() as u64).to_be_bytes());
        entry[12..16].copy_from_slice(&crc(i, cbor).to_be_bytes());
        if let Ok(block) = dugite_serialization::decode_block_minimal(cbor) {
            entry[16..48].copy_from_slice(block.hash().as_bytes());
        }
        entry[48..56].copy_from_slice(&slot.to_be_bytes());
        secondary.extend_from_slice(&entry);
        chunk.extend_from_slice(cbor);
    }
    fs::write(dir.join(format!("{chunk_number:05}.chunk")), chunk).unwrap();
    if with_index {
        fs::write(dir.join(format!("{chunk_number:05}.secondary")), secondary).unwrap();
    }
}

/// Test seam: the import ends at one of its points, as if it was killed there. Thread-local.
#[cfg(test)]
mod tests_kill {
    thread_local! {
        /// How many points it passes before.
        static AFTER: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    }

    pub(super) fn arm(after: usize) {
        AFTER.set(Some(after));
    }

    /// Whether the point was not met. Disarms it.
    pub(super) fn disarm() -> bool {
        AFTER.take().is_some()
    }

    pub(super) fn point() -> std::io::Result<()> {
        match AFTER.get() {
            None => Ok(()),
            Some(0) => {
                AFTER.set(None);
                Err(std::io::Error::other("killed"))
            }
            Some(after) => {
                AFTER.set(Some(after - 1));
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod skip_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn test_aggregator_url_mainnet() {
        assert_eq!(
            aggregator_url(764824073),
            "https://aggregator.release-mainnet.api.mithril.network/aggregator"
        );
    }

    #[test]
    fn test_aggregator_url_preview() {
        assert_eq!(
            aggregator_url(2),
            "https://aggregator.pre-release-preview.api.mithril.network/aggregator"
        );
    }

    #[test]
    fn test_aggregator_url_preprod() {
        assert_eq!(
            aggregator_url(1),
            "https://aggregator.release-preprod.api.mithril.network/aggregator"
        );
    }

    #[test]
    fn test_aggregator_url_unknown_defaults_to_mainnet() {
        assert_eq!(aggregator_url(999), aggregator_url(764824073));
    }

    #[test]
    fn test_secondary_index_entry_parse() {
        let mut data = [0u8; 56];
        // block_offset = 1024
        data[0..8].copy_from_slice(&1024u64.to_be_bytes());
        // header_offset = 2
        data[8..10].copy_from_slice(&2u16.to_be_bytes());
        // header_size = 100
        data[10..12].copy_from_slice(&100u16.to_be_bytes());
        // checksum = 12345
        data[12..16].copy_from_slice(&12345u32.to_be_bytes());
        // header_hash
        data[16..48].copy_from_slice(&[0xAB; 32]);
        // block_or_ebb (slot 5000)
        data[48..56].copy_from_slice(&5000u64.to_be_bytes());

        let entry = SecondaryIndexEntry::from_bytes(&data).unwrap();
        assert_eq!(entry.block_offset, 1024);
        assert_eq!(entry._header_offset, 2);
        assert_eq!(entry._header_size, 100);
        assert_eq!(entry._checksum, 12345);
        assert_eq!(entry._header_hash, [0xAB; 32]);
        assert_eq!(entry.block_or_ebb, 5000);
    }

    #[test]
    fn test_secondary_index_entry_too_short() {
        let data = [0u8; 55]; // 1 byte short
        assert!(SecondaryIndexEntry::from_bytes(&data).is_none());
    }

    #[test]
    fn test_cbor_item_size_simple() {
        // CBOR array of 2 elements: [1, 2]
        // 0x82 = array(2), 0x01 = unsigned(1), 0x02 = unsigned(2)
        let data = [0x82, 0x01, 0x02, 0xFF]; // extra byte should not be consumed
        let size = cbor_item_size(&data).unwrap();
        assert_eq!(size, 3);
    }

    #[test]
    fn test_cbor_item_size_nested() {
        // [[1, 2], [3]]
        // 0x82 (array 2), 0x82 0x01 0x02 (array [1,2]), 0x81 0x03 (array [3])
        let data = [0x82, 0x82, 0x01, 0x02, 0x81, 0x03];
        let size = cbor_item_size(&data).unwrap();
        assert_eq!(size, 6);
    }

    #[test]
    fn test_cbor_item_size_map() {
        // {1: 2} — 0xA1 0x01 0x02
        let data = [0xA1, 0x01, 0x02];
        let size = cbor_item_size(&data).unwrap();
        assert_eq!(size, 3);
    }

    #[test]
    fn test_cbor_item_size_tagged() {
        // tag(24) + bytes(2) [0x01, 0x02]
        // 0xD8 0x18 0x42 0x01 0x02
        let data = [0xD8, 0x18, 0x42, 0x01, 0x02];
        let size = cbor_item_size(&data).unwrap();
        assert_eq!(size, 5);
    }

    #[test]
    fn test_cbor_item_size_invalid() {
        let data = [0xFF]; // CBOR break — not a valid top-level item
                           // May or may not return None depending on minicbor's skip behaviour
                           // Just ensure it doesn't panic
        let _ = cbor_item_size(&data);
    }

    #[test]
    fn test_verify_block_checksum_valid() {
        let data = b"hello world";
        let crc = crc32fast::hash(data);
        assert!(verify_block_checksum(data, crc));
    }

    #[test]
    fn test_verify_block_checksum_invalid() {
        let data = b"hello world";
        assert!(!verify_block_checksum(data, 0xDEADBEEF));
    }

    #[test]
    fn test_verify_block_checksum_empty() {
        let data = b"";
        let crc = crc32fast::hash(data);
        assert!(verify_block_checksum(data, crc));
    }

    #[test]
    fn test_secondary_index_multiple_entries() {
        // Parse 3 sequential entries from a contiguous buffer
        let mut buf = [0u8; 56 * 3];
        for (i, offset_val) in [0u64, 1000, 2000].iter().enumerate() {
            let base = i * 56;
            buf[base..base + 8].copy_from_slice(&offset_val.to_be_bytes());
            buf[base + 8..base + 10].copy_from_slice(&0u16.to_be_bytes());
            buf[base + 10..base + 12].copy_from_slice(&100u16.to_be_bytes());
            buf[base + 12..base + 16].copy_from_slice(&(i as u32).to_be_bytes());
            buf[base + 16..base + 48].copy_from_slice(&[i as u8; 32]);
            buf[base + 48..base + 56].copy_from_slice(&(i as u64).to_be_bytes());
        }

        let mut entries = Vec::new();
        let mut offset = 0;
        while offset + 56 <= buf.len() {
            if let Some(entry) = SecondaryIndexEntry::from_bytes(&buf[offset..]) {
                entries.push(entry);
            }
            offset += 56;
        }

        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].block_offset, 0);
        assert_eq!(entries[1].block_offset, 1000);
        assert_eq!(entries[2].block_offset, 2000);
    }

    #[test]
    fn test_parse_chunk_sequential_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let chunk_path = dir.path().join("00000.chunk");
        fs::write(&chunk_path, b"").unwrap();

        let blocks = parse_chunk_sequential(&chunk_path).unwrap();
        assert!(blocks.is_empty());
    }

    #[test]
    fn test_parse_chunk_sequential_invalid_cbor() {
        let dir = tempfile::tempdir().unwrap();
        let chunk_path = dir.path().join("00000.chunk");
        // Write some random non-CBOR data
        fs::write(&chunk_path, [0xDE, 0xAD, 0xBE, 0xEF]).unwrap();

        let blocks = parse_chunk_sequential(&chunk_path).unwrap();
        assert!(blocks.is_empty());
    }

    #[test]
    fn test_parse_chunk_sequential_valid_cbor_not_block() {
        let dir = tempfile::tempdir().unwrap();
        let chunk_path = dir.path().join("00000.chunk");
        // Valid CBOR: [1, 2] — but not a Cardano block
        fs::write(&chunk_path, [0x82, 0x01, 0x02]).unwrap();

        let blocks = parse_chunk_sequential(&chunk_path).unwrap();
        // Should skip it (valid CBOR but not a decodable block)
        assert!(blocks.is_empty());
    }

    #[test]
    fn test_parse_chunk_with_index_missing_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let chunk_path = dir.path().join("00000.chunk");
        let secondary_path = dir.path().join("00000.secondary");

        // Only create secondary, not chunk
        fs::write(&secondary_path, [0u8; 56]).unwrap();

        let mut failures = 0;
        let result = parse_chunk_with_index(&chunk_path, &secondary_path, &mut failures);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_chunk_with_index_empty_secondary() {
        let dir = tempfile::tempdir().unwrap();
        let chunk_path = dir.path().join("00000.chunk");
        let secondary_path = dir.path().join("00000.secondary");

        fs::write(&chunk_path, b"some data").unwrap();
        fs::write(&secondary_path, b"").unwrap(); // empty secondary

        let mut failures = 0;
        let blocks = parse_chunk_with_index(&chunk_path, &secondary_path, &mut failures).unwrap();
        assert!(blocks.is_empty());
        assert_eq!(failures, 0);
    }

    #[test]
    fn test_parse_chunk_with_index_bad_offset() {
        let dir = tempfile::tempdir().unwrap();
        let chunk_path = dir.path().join("00000.chunk");
        let secondary_path = dir.path().join("00000.secondary");

        // Write a small chunk file
        fs::write(&chunk_path, [0x82, 0x01, 0x02]).unwrap();

        // Write a secondary index entry with an offset beyond the chunk file
        let mut entry_data = [0u8; 56];
        entry_data[0..8].copy_from_slice(&9999u64.to_be_bytes()); // offset way past end
        fs::write(&secondary_path, entry_data).unwrap();

        let mut failures = 0;
        let blocks = parse_chunk_with_index(&chunk_path, &secondary_path, &mut failures).unwrap();
        assert!(blocks.is_empty()); // should skip the invalid entry
    }

    #[test]
    fn test_beacon_hash_matches_mithril_test_vector() {
        // Test vector from Mithril source: compute_beacon_hash("testnet", {epoch: 10, immutable: 100})
        let mut hasher = Sha256::new();
        hasher.update("testnet".as_bytes());
        hasher.update(10u64.to_be_bytes());
        hasher.update(100u64.to_be_bytes());
        let beacon_hash = hex::encode(hasher.finalize());
        assert_eq!(
            beacon_hash,
            "48cbf709b56204d8315aefd3a416b45398094f6fd51785c5b7dcaf7f35aacbfb"
        );
    }

    #[test]
    fn test_genesis_verification_key_known_networks() {
        // Mainnet has a distinct key
        assert!(genesis_verification_key(764824073).is_some());
        let mainnet_key = genesis_verification_key(764824073).unwrap();
        assert!(mainnet_key.starts_with("5b31393"));
        assert_ne!(
            mainnet_key,
            genesis_verification_key(2).unwrap(),
            "mainnet key should differ from preview"
        );

        // Preview
        assert!(genesis_verification_key(2).is_some());

        // Preprod (same key as preview)
        assert!(genesis_verification_key(1).is_some());
        assert_eq!(
            genesis_verification_key(2).unwrap(),
            genesis_verification_key(1).unwrap(),
            "preview and preprod share the same genesis key"
        );
    }

    #[test]
    fn test_genesis_verification_key_unknown_network() {
        assert!(genesis_verification_key(999).is_none());
        assert!(genesis_verification_key(0).is_none());
    }

    #[test]
    fn test_genesis_keys_are_valid_hex() {
        // Each genesis key should be a valid hex string that decodes to a JSON array
        for magic in [764824073, 2, 1] {
            let key = genesis_verification_key(magic).unwrap();
            let decoded = hex::decode(key)
                .unwrap_or_else(|_| panic!("genesis key for magic {magic} is not valid hex"));
            let json_str = std::str::from_utf8(&decoded)
                .unwrap_or_else(|_| panic!("genesis key for magic {magic} is not valid UTF-8"));
            assert!(
                json_str.starts_with('[') && json_str.ends_with(']'),
                "genesis key for magic {magic} should decode to a JSON array, got: {json_str}"
            );
        }
    }

    /// Integration test: verify a real Mithril preview certificate chain.
    ///
    /// This test hits the real Mithril aggregator API and verifies that we can
    /// successfully build a client, fetch a snapshot, and verify its certificate
    /// chain back to genesis. Run manually with:
    ///   cargo nextest run -p dugite-node -E 'test(verify_preview_certificate_chain)' -- --ignored
    #[tokio::test]
    #[ignore = "network — hits the live Mithril preview aggregator"]
    async fn test_verify_preview_certificate_chain() {
        let aggregator = aggregator_url(2); // preview
        let genesis_vkey = genesis_verification_key(2).unwrap();

        // Build the Mithril client
        let client = mithril_client::ClientBuilder::new(
            mithril_client::AggregatorDiscoveryType::Url(aggregator.to_string()),
        )
        .set_genesis_verification_key(mithril_client::GenesisVerificationKey::JsonHex(
            genesis_vkey.to_string(),
        ))
        .build()
        .expect("Failed to build Mithril client");

        // Fetch latest snapshot to get its certificate_hash
        let http = reqwest::Client::builder()
            .user_agent("dugite-test/0.1")
            .build()
            .unwrap();

        let snapshots: Vec<serde_json::Value> = http
            .get(format!("{aggregator}/artifact/cardano-database"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();

        let cert_hash = snapshots[0]["certificate_hash"]
            .as_str()
            .expect("No certificate_hash in snapshot");

        // Verify the certificate chain — this is the core test
        let certificate = client
            .certificate()
            .verify_chain(cert_hash)
            .await
            .expect("Certificate chain verification failed");

        // Epoch implements Display, so just verify it's not the default
        let epoch_str = format!("{}", certificate.epoch);
        assert!(epoch_str != "0", "certificate epoch should be positive");
        println!(
            "Certificate chain verified: epoch={}, hash={}",
            certificate.epoch, cert_hash
        );
    }

    /// Build a chunk-first-slot lookup over `chunks: &[(chunk_num, first_slot)]`
    /// that also counts how many lookups the binary search performs. Returns
    /// (lookup_fn, counter handle).
    fn counting_lookup(
        chunks: Vec<(u64, u64)>,
    ) -> (
        impl FnMut(u64) -> Result<Option<u64>>,
        std::rc::Rc<std::cell::Cell<usize>>,
    ) {
        let counter = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let counter_clone = counter.clone();
        let lookup = move |chunk_num: u64| -> Result<Option<u64>> {
            counter_clone.set(counter_clone.get() + 1);
            Ok(chunks
                .iter()
                .find(|(n, _)| *n == chunk_num)
                .map(|(_, s)| *s))
        };
        (lookup, counter)
    }

    #[test]
    fn test_find_replay_start_chunk_idx_full_replay_from_genesis() {
        // start_after_slot == 0 means "replay from genesis"; no probing at all.
        let chunks = vec![(0u64, 0u64), (1, 100), (2, 200), (3, 300)];
        let chunk_nums: Vec<u64> = chunks.iter().map(|(n, _)| *n).collect();
        let (lookup, counter) = counting_lookup(chunks);
        let idx = find_replay_start_chunk_idx(&chunk_nums, 0, lookup).unwrap();
        assert_eq!(idx, 0, "genesis replay must start at index 0");
        assert_eq!(counter.get(), 0, "no probes should be performed");
    }

    #[test]
    fn test_find_replay_start_chunk_idx_empty_chunk_list() {
        let chunk_nums: Vec<u64> = vec![];
        let (lookup, counter) = counting_lookup(vec![]);
        let idx = find_replay_start_chunk_idx(&chunk_nums, 1000, lookup).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(counter.get(), 0);
    }

    #[test]
    fn test_find_replay_start_chunk_idx_boundary_chunk_included() {
        // Chunks 0,1,2,3 cover slot ranges [0..100), [100..200), [200..300), [300..400).
        // Ledger tip at slot 150 means we need to apply blocks 151..199 from chunk 1
        // plus all of chunks 2 and 3. find_replay_start_chunk_idx must return 1.
        let chunks = vec![(0u64, 0u64), (1, 100), (2, 200), (3, 300)];
        let chunk_nums: Vec<u64> = chunks.iter().map(|(n, _)| *n).collect();
        let (lookup, _counter) = counting_lookup(chunks);
        let idx = find_replay_start_chunk_idx(&chunk_nums, 150, lookup).unwrap();
        assert_eq!(
            idx, 1,
            "boundary chunk must be included so straggler blocks at slots > 150 aren't dropped"
        );
    }

    #[test]
    fn test_find_replay_start_chunk_idx_skips_when_tip_equals_chunk_first_slot() {
        // start_after_slot exactly equal to a chunk's first slot must still
        // include that chunk's predecessor (a block at slot 100 itself is
        // already applied, but the predecessor chunk may have blocks > 100
        // — no, actually predecessor's last slot < 100, so we could skip,
        // but our conservative step-back is fine).
        let chunks = vec![(0u64, 0u64), (1, 100), (2, 200)];
        let chunk_nums: Vec<u64> = chunks.iter().map(|(n, _)| *n).collect();
        let (lookup, _counter) = counting_lookup(chunks);
        let idx = find_replay_start_chunk_idx(&chunk_nums, 100, lookup).unwrap();
        // Binary search finds smallest i where first(i) > 100 → i=2; step back → 1.
        assert_eq!(idx, 1);
    }

    #[test]
    fn test_find_replay_start_chunk_idx_tip_past_all_chunks() {
        // If start_after_slot exceeds every chunk's first slot, we still
        // process the last chunk: its blocks may all be ≤ start_after_slot,
        // but the caller's existing per-block skip handles that. This is
        // the only chunk that *could* contain blocks past start_after_slot.
        let chunks = vec![(0u64, 0u64), (1, 100), (2, 200)];
        let chunk_nums: Vec<u64> = chunks.iter().map(|(n, _)| *n).collect();
        let (lookup, _counter) = counting_lookup(chunks);
        let idx = find_replay_start_chunk_idx(&chunk_nums, 9999, lookup).unwrap();
        assert_eq!(idx, 2);
    }

    #[test]
    fn test_find_replay_start_chunk_idx_large_chunk_list_uses_log_probes() {
        // The whole point of #502: avoid linear scans. With 26000 chunks,
        // binary search must probe O(log n) ≈ 15 — not 26000.
        let chunks: Vec<(u64, u64)> = (0..26_000u64).map(|n| (n, n * 100)).collect();
        let chunk_nums: Vec<u64> = chunks.iter().map(|(n, _)| *n).collect();
        let (lookup, counter) = counting_lookup(chunks);
        let _ = find_replay_start_chunk_idx(&chunk_nums, 100_000, lookup).unwrap();
        assert!(
            counter.get() < 20,
            "binary search must do O(log n) probes, got {}",
            counter.get()
        );
    }

    #[test]
    fn test_find_replay_start_chunk_idx_missing_chunk_treated_as_includable() {
        // A chunk that returns None (missing / corrupt) must not be skipped
        // — biases toward correctness over speed.
        let chunk_nums = vec![0u64, 1, 2, 3];
        let lookup = |chunk_num: u64| -> Result<Option<u64>> {
            // Only chunk 3 is there, with slot 300.
            Ok(if chunk_num == 3 { Some(300) } else { None })
        };
        let idx = find_replay_start_chunk_idx(&chunk_nums, 100, lookup).unwrap();
        // Chunk 3 is the first known one, and after the target: from the start.
        assert_eq!(idx, 0);
    }

    /// Against a walk over all chunks: whichever chunks are empty, the search gives the
    /// last chunk that begins at or before the target, and so leaves no block out.
    #[test]
    fn the_search_for_the_first_chunk_passes_empty_chunks() {
        let numbers: Vec<u64> = (0..9).collect();
        for empty in 0u32..1 << 9 {
            let first = |n: u64| (empty & (1 << n) == 0).then_some(n * 100);
            for target in (50..1000).step_by(50) {
                let want = numbers
                    .iter()
                    .rposition(|&n| first(n).is_some_and(|s| s <= target));
                let got = find_replay_start_chunk_idx(&numbers, target, |n| Ok(first(n))).unwrap();
                assert_eq!(got, want.unwrap_or(0), "empty {empty:b}, target {target}");
            }
        }
    }

    #[test]
    fn test_replay_from_chunk_files_empty_dir() {
        // Sanity: integration-style smoke test of the public entrypoint.
        let dir = tempfile::tempdir().unwrap();
        let count = replay_from_chunk_files(dir.path(), 0, 0, |_cbor| Ok(())).unwrap();
        assert_eq!(count, 0);
    }

    /// Synthesise a single 56-byte secondary index entry with the given
    /// `block_or_ebb` slot value (and a zero block_offset / dummy hash).
    fn make_secondary_entry(block_or_ebb_slot: u64) -> Vec<u8> {
        let mut buf = vec![0u8; 56];
        buf[0..8].copy_from_slice(&0u64.to_be_bytes()); // block_offset
        buf[8..10].copy_from_slice(&0u16.to_be_bytes()); // header_offset
        buf[10..12].copy_from_slice(&0u16.to_be_bytes()); // header_size
        buf[12..16].copy_from_slice(&0u32.to_be_bytes()); // checksum
                                                          // bytes [16..48] header_hash zeroed
        buf[48..56].copy_from_slice(&block_or_ebb_slot.to_be_bytes());
        buf
    }

    /// Regression: `read_chunk_first_block_slot` must NOT depend on the in-
    /// house block decoder. Mainnet replay bug (May 2026): 2722 of 8687
    /// chunks had Byron / edge-case bytes that the decoder couldn't parse,
    /// so the helper returned None for them; the binary search interpreted
    /// None as "search left" and landed at start_idx=0, triggering a
    /// full-chain replay from genesis (227K decode errors logged).
    ///
    /// The fix reads the slot from the secondary-index `block_or_ebb` field
    /// directly. This test plants a `.chunk` file with garbage bytes the
    /// decoder cannot parse and asserts the helper still returns the slot
    /// from the secondary index.
    #[test]
    fn test_read_chunk_first_block_slot_uses_secondary_index() {
        let dir = tempfile::tempdir().unwrap();
        let chunk_num = 5u64;
        // Chunk file with garbage bytes (NOT valid CBOR / block) — decoder
        // would error on this if invoked.
        fs::write(
            dir.path().join(format!("{chunk_num:05}.chunk")),
            b"this is not a valid block",
        )
        .unwrap();
        // Secondary index with block_or_ebb = 12345.
        fs::write(
            dir.path().join(format!("{chunk_num:05}.secondary")),
            make_secondary_entry(12345),
        )
        .unwrap();

        let slot = read_chunk_first_block_slot(dir.path(), chunk_num, 21600).unwrap();
        assert_eq!(slot, Some(12345));
    }

    /// Variant: missing secondary file → fallback path engages, returns None
    /// for un-decodable chunk bytes (preserved legacy behaviour).
    #[test]
    fn test_read_chunk_first_block_slot_fallback_on_missing_secondary() {
        let dir = tempfile::tempdir().unwrap();
        let chunk_num = 7u64;
        fs::write(
            dir.path().join(format!("{chunk_num:05}.chunk")),
            b"this is not a valid block",
        )
        .unwrap();
        // No secondary file present.
        let slot = read_chunk_first_block_slot(dir.path(), chunk_num, 21600).unwrap();
        assert_eq!(slot, None);
    }

    /// Variant: empty / short secondary file → fallback engages.
    #[test]
    fn test_read_chunk_first_block_slot_short_secondary_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let chunk_num = 9u64;
        fs::write(
            dir.path().join(format!("{chunk_num:05}.chunk")),
            b"this is not a valid block",
        )
        .unwrap();
        fs::write(
            dir.path().join(format!("{chunk_num:05}.secondary")),
            b"too short", // < 56 bytes
        )
        .unwrap();
        let slot = read_chunk_first_block_slot(dir.path(), chunk_num, 21600).unwrap();
        assert_eq!(slot, None);
    }

    /// An EBB-first chunk, the real mainnet epoch-1 EBB: cardano-node indexes
    /// it by its epoch number (1), which is the chunk's first slot only once
    /// multiplied by the Byron epoch length. An older dugite index that holds
    /// the absolute slot is read as it is. Without the epoch length, the slot
    /// is unknown.
    #[test]
    fn test_read_chunk_first_block_slot_ebb_first_chunk() {
        let ebb = fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/mainnet_byron_epoch_boundary/2_epoch1_ebb.cbor"),
        )
        .unwrap();
        assert_eq!(&ebb[..2], &[0x82, 0x00]);
        for (indexed, bel, expected) in [
            (1u64, 21_600u64, Some(21_600u64)),
            (21_600, 21_600, Some(21_600)),
            (1, 0, None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            write_test_chunk(dir.path(), 1, &[(indexed, ebb.clone())], true);
            assert_eq!(
                read_chunk_first_block_slot(dir.path(), 1, bel).unwrap(),
                expected,
                "indexed {indexed}, epoch length {bel}"
            );
        }
        // A main block indexed by a slot equal to its chunk number is a
        // slot, not an epoch.
        let main =
            fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join(
                "tests/fixtures/mainnet_byron_epoch_boundary/3_first_main_block_of_epoch1.cbor",
            ))
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        write_test_chunk(dir.path(), 1, &[(1, main)], true);
        assert_eq!(
            read_chunk_first_block_slot(dir.path(), 1, 21_600).unwrap(),
            Some(1)
        );
    }

    // -----------------------------------------------------------------
    // Chunk replay refuses a block it cannot decode
    // -----------------------------------------------------------------

    /// Three real blocks (Alonzo, Babbage, Conway test vectors) chained by
    /// their previous-block hashes: each vector's parent field is rewritten
    /// to the hash of the block before it. Returns `(slot, cbor)`.
    fn linked_vector_chain() -> Vec<(u64, Vec<u8>)> {
        let dir = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../dugite-serialization/tests/test_vectors/"
        );
        let mut chain: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut parent: Option<Hash32> = None;
        for name in ["alonzo", "babbage", "conway"] {
            let hex_text = fs::read_to_string(format!("{dir}{name}.hex")).unwrap();
            let mut raw = hex::decode(hex_text.trim()).unwrap();
            if let Some(parent) = parent {
                let original = dugite_serialization::decode_block_minimal(&raw)
                    .unwrap()
                    .prev_hash()
                    .to_owned();
                let at: Vec<usize> = raw
                    .windows(32)
                    .enumerate()
                    .filter(|(_, w)| *w == original.as_bytes())
                    .map(|(i, _)| i)
                    .collect();
                assert_eq!(at.len(), 1, "{name}: the parent hash appears once");
                raw[at[0]..at[0] + 32].copy_from_slice(parent.as_bytes());
            }
            let block = dugite_serialization::decode_block_minimal(&raw).unwrap();
            if let Some(parent) = parent {
                assert_eq!(*block.prev_hash(), parent);
            }
            parent = Some(*block.hash());
            chain.push((block.slot().0, raw));
        }
        chain
    }

    /// The block with its era tag replaced by one that names no era. The
    /// bytes stay one well-formed CBOR item of the same length, so the chunk
    /// layout does not change: only the decode fails.
    fn undecodable(cbor: &[u8]) -> Vec<u8> {
        let mut out = cbor.to_vec();
        assert_eq!(out[0], 0x82, "[era, block]");
        out[1] = 20;
        assert!(dugite_serialization::decode_block_minimal(&out).is_err());
        out
    }

    /// The decode the node's chunk replay does, reporting failure as the
    /// node does.
    fn decode_like_the_node(seen: &mut Vec<Hash32>) -> impl FnMut(&[u8]) -> Result<()> + '_ {
        move |cbor| {
            let block = dugite_serialization::decode_block_minimal_with_byron_epoch_length(cbor, 0)
                .map_err(|e| BlockDecodeFailed(e.to_string()))?;
            seen.push(*block.hash());
            Ok(())
        }
    }

    fn corruption(err: &anyhow::Error) -> &ChunkCorruption {
        err.downcast_ref::<ChunkCorruption>()
            .unwrap_or_else(|| panic!("expected ChunkCorruption, got: {err:#}"))
    }

    /// Positive control: a clean chunk replays every block, with and without
    /// a secondary index, and across two chunks.
    #[test]
    fn clean_chunks_replay_every_block() {
        let chain = linked_vector_chain();
        for with_index in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            write_test_chunk(dir.path(), 0, &chain, with_index);
            let mut seen = Vec::new();
            let n =
                replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen)).unwrap();
            assert_eq!(n, 3, "with_index={with_index}");
            assert_eq!(seen.len(), 3);
        }
        // Two chunks, no index: the second chunk's first block names the
        // first chunk's last.
        let dir = tempfile::tempdir().unwrap();
        write_test_chunk(dir.path(), 0, &chain[..2], false);
        write_test_chunk(dir.path(), 1, &chain[2..], false);
        let mut seen = Vec::new();
        let n = replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen)).unwrap();
        assert_eq!(n, 3);
    }

    /// Bytes ahead of the first block are still stepped over.
    #[test]
    fn leading_junk_before_the_first_block_is_still_skipped() {
        let chain = linked_vector_chain();
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = vec![0xff, 0xff, 0xff];
        for (_, cbor) in &chain {
            bytes.extend_from_slice(cbor);
        }
        fs::write(dir.path().join("00000.chunk"), bytes).unwrap();
        let mut seen = Vec::new();
        let n = replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen)).unwrap();
        assert_eq!(n, 3);
    }

    /// Bytes after the LAST indexed block of a chunk: the index reads that block as
    /// `offset..chunk_len`, so the junk is inside its slice. Haskell reads the same slice and
    /// `parseBlock` throws `TrailingDataError` (ouroboros-consensus 5.4.0.1
    /// `Storage/ImmutableDB/Impl/Iterator.hs` L741-754). Replay must stop with the corruption
    /// error at that block, not replay it with the junk kept as its bytes.
    #[test]
    fn indexed_chunk_refuses_junk_after_its_last_block() {
        let chain = linked_vector_chain();
        let last_offset: u64 = chain[..2].iter().map(|(_, b)| b.len() as u64).sum();
        for junk in [&[0x00u8][..], &[0xf6], &[0x82, 0x00, 0x00]] {
            let dir = tempfile::tempdir().unwrap();
            write_test_chunk(dir.path(), 0, &chain, true);
            let path = dir.path().join("00000.chunk");
            let mut bytes = fs::read(&path).unwrap();
            bytes.extend_from_slice(junk);
            fs::write(&path, bytes).unwrap();

            let mut seen = Vec::new();
            let err = replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen))
                .expect_err("a last block followed by junk must stop replay");
            match corruption(&err) {
                ChunkCorruption::UndecodableIndexedBlock {
                    offset,
                    len,
                    detail,
                    ..
                } => {
                    assert_eq!(*offset, last_offset, "junk {junk:02x?}");
                    assert_eq!(*len, chain[2].1.len() + junk.len(), "junk {junk:02x?}");
                    assert!(detail.contains("DecoderErrorLeftover"), "{detail}");
                }
                other => panic!("junk {junk:02x?}: wrong corruption: {other}"),
            }
            assert_eq!(seen.len(), 2, "the blocks before it replayed");
        }
    }

    /// The secondary index lists a block, the block does not decode: replay
    /// stops at it and never reaches the block after it.
    #[test]
    fn indexed_chunk_refuses_a_listed_block_that_does_not_decode() {
        let chain = linked_vector_chain();
        let bad_offset = chain[0].1.len() as u64;
        let blocks = vec![
            chain[0].clone(),
            (chain[1].0, undecodable(&chain[1].1)),
            chain[2].clone(),
        ];
        let dir = tempfile::tempdir().unwrap();
        write_test_chunk(dir.path(), 0, &blocks, true);
        let mut seen = Vec::new();
        let err = replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen))
            .expect_err("a listed block that does not decode must stop replay");
        match corruption(&err) {
            ChunkCorruption::UndecodableIndexedBlock { offset, len, .. } => {
                assert_eq!(*offset, bad_offset);
                assert_eq!(*len, chain[1].1.len());
            }
            other => panic!("wrong corruption: {other}"),
        }
        assert_eq!(seen.len(), 1, "only the block before it was handed over");
    }

    /// No index, the middle block does not decode: the probe refuses at the
    /// end of the last accepted block instead of stepping over it.
    #[test]
    fn probed_chunk_refuses_an_undecodable_block_between_two_good_ones() {
        let chain = linked_vector_chain();
        let blocks = vec![
            chain[0].clone(),
            (chain[1].0, undecodable(&chain[1].1)),
            chain[2].clone(),
        ];
        let dir = tempfile::tempdir().unwrap();
        write_test_chunk(dir.path(), 0, &blocks, false);
        let mut seen = Vec::new();
        let err = replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen))
            .expect_err("a gap in the chunk must stop replay");
        match corruption(&err) {
            ChunkCorruption::Gap { offset, .. } => {
                assert_eq!(*offset, chain[0].1.len() as u64)
            }
            other => panic!("wrong corruption: {other}"),
        }
        assert_eq!(seen.len(), 1);
    }

    /// The undecodable block is the LAST one of the chunk: nothing after it
    /// to compare, so only the boundary rule can see it.
    #[test]
    fn probed_chunk_refuses_an_undecodable_final_block() {
        let chain = linked_vector_chain();
        let blocks = vec![chain[0].clone(), (chain[1].0, undecodable(&chain[1].1))];
        let dir = tempfile::tempdir().unwrap();
        write_test_chunk(dir.path(), 0, &blocks, false);
        let mut seen = Vec::new();
        let err = replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen))
            .expect_err("a trailing block that does not decode must stop replay");
        assert!(matches!(corruption(&err), ChunkCorruption::Gap { .. }));
    }

    /// The undecodable block is the FIRST of its chunk: the probe cannot see
    /// it at a boundary, so the next block's parent hash must catch it.
    #[test]
    fn probed_chunk_refuses_when_the_next_block_names_a_different_parent() {
        let chain = linked_vector_chain();
        let dir = tempfile::tempdir().unwrap();
        write_test_chunk(dir.path(), 0, &chain[..1], false);
        write_test_chunk(
            dir.path(),
            1,
            &[(chain[1].0, undecodable(&chain[1].1)), chain[2].clone()],
            false,
        );
        let mut seen = Vec::new();
        let err = replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen))
            .expect_err("the third block's parent is the unreadable second");
        assert!(
            matches!(corruption(&err), ChunkCorruption::Gap { detail, .. } if detail.contains("names parent")),
            "{err:#}"
        );
        assert_eq!(seen.len(), 1);
    }

    /// A block missing from between two chunks altogether.
    #[test]
    fn probed_chunks_refuse_a_missing_block_between_them() {
        let chain = linked_vector_chain();
        let dir = tempfile::tempdir().unwrap();
        write_test_chunk(dir.path(), 0, &chain[..1], false);
        write_test_chunk(dir.path(), 1, &chain[2..], false);
        let mut seen = Vec::new();
        let err = replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen))
            .expect_err("block 2 is gone");
        assert!(matches!(corruption(&err), ChunkCorruption::Gap { .. }));
    }

    // -----------------------------------------------------------------
    // Seeding from the index, out-of-range entries, the remedy
    // -----------------------------------------------------------------

    /// An index-less chunk that follows an indexed one is parent-checked
    /// against the indexed chunk's last entry, so the first block of the
    /// unindexed run can no longer be an undecodable one that nothing sees.
    #[test]
    fn the_first_block_of_an_unindexed_run_is_checked_against_the_indexed_chunk_before() {
        let chain = linked_vector_chain();
        // Clean: the probe's first block names the indexed chunk's last.
        let dir = tempfile::tempdir().unwrap();
        write_test_chunk(dir.path(), 0, &chain[..2], true);
        write_test_chunk(dir.path(), 1, &chain[2..], false);
        let mut seen = Vec::new();
        let n = replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen)).unwrap();
        assert_eq!(n, 3);

        // The first block of the unindexed chunk is undecodable; the block
        // after it names that block, not the indexed chunk's last.
        let dir = tempfile::tempdir().unwrap();
        write_test_chunk(dir.path(), 0, &chain[..1], true);
        write_test_chunk(
            dir.path(),
            1,
            &[(chain[1].0, undecodable(&chain[1].1)), chain[2].clone()],
            false,
        );
        let mut seen = Vec::new();
        let err = replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen))
            .expect_err("block 2 names a parent the indexed chunk does not end with");
        assert!(
            matches!(corruption(&err), ChunkCorruption::Gap { detail, .. } if detail.contains("names parent")),
            "{err:#}"
        );
        assert_eq!(seen.len(), 1);
    }

    /// An index entry whose block is not inside the chunk file cannot be
    /// read. Cutting the chunk before entry 2's start puts entry 2's offset
    /// past the end, which is also entry 1's END: the old `continue` dropped
    /// block 1 as well as block 2.
    #[test]
    fn an_index_entry_past_the_end_of_the_chunk_is_refused() {
        let chain = linked_vector_chain();
        let dir = tempfile::tempdir().unwrap();
        write_test_chunk(dir.path(), 0, &chain, true);
        let chunk_path = dir.path().join("00000.chunk");
        let bytes = fs::read(&chunk_path).unwrap();

        // Cut inside block 2: entry 2 starts inside the file, the block is a
        // truncated item that does not decode.
        let cut = chain[0].1.len() + chain[1].1.len() + 10;
        fs::write(&chunk_path, &bytes[..cut]).unwrap();
        let mut seen = Vec::new();
        let err = replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen))
            .expect_err("a truncated listed block must stop replay");
        assert!(
            matches!(
                corruption(&err),
                ChunkCorruption::UndecodableIndexedBlock { .. }
            ),
            "{err:#}"
        );
        assert_eq!(seen.len(), 2);

        // Cut inside block 1: entry 1's end (entry 2's start) is past the end.
        let cut = chain[0].1.len() + chain[1].1.len() - 10;
        fs::write(&chunk_path, &bytes[..cut]).unwrap();
        let mut seen = Vec::new();
        let err = replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen))
            .expect_err("entries past the end of the chunk must stop replay");
        match corruption(&err) {
            ChunkCorruption::IndexOutOfRange { entry, .. } => assert_eq!(*entry, 1),
            other => panic!("wrong corruption: {other}"),
        }
        assert_eq!(seen.len(), 1, "only block 0 was handed over");
    }

    /// An entry that runs backwards is refused rather than panicking on the
    /// slice.
    #[test]
    fn an_index_entry_that_runs_backwards_is_refused() {
        let chain = linked_vector_chain();
        let dir = tempfile::tempdir().unwrap();
        write_test_chunk(dir.path(), 0, &chain, true);
        let sec_path = dir.path().join("00000.secondary");
        let mut sec = fs::read(&sec_path).unwrap();
        // Entry 2's offset := entry 1's offset.
        let e1 = sec[56..64].to_vec();
        sec[112..120].copy_from_slice(&e1);
        fs::write(&sec_path, sec).unwrap();
        let mut seen = Vec::new();
        let err = replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen))
            .expect_err("a backwards entry must stop replay");
        assert!(matches!(
            corruption(&err),
            ChunkCorruption::IndexOutOfRange { .. }
        ));
    }

    /// A listed block that does not decode is damage of the storage unless its
    /// bytes still match the CRC the index recorded for them.
    #[test]
    fn an_undecodable_block_is_damage_unless_its_crc_matches() {
        let chain = linked_vector_chain();
        let bad = undecodable(&chain[1].1);
        let blocks = vec![chain[0].clone(), (chain[1].0, bad)];

        // CRC of exactly the stored bytes: intact, the decoder refused it.
        let dir = tempfile::tempdir().unwrap();
        write_test_chunk_with_crc(dir.path(), 0, &blocks, true, |_, b| crc32fast::hash(b));
        let mut seen = Vec::new();
        let err = replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen))
            .expect_err("undecodable");
        let c = corruption(&err);
        assert!(matches!(
            c,
            ChunkCorruption::UndecodableIndexedBlock {
                crc: CrcCheck::Matches,
                ..
            }
        ));
        assert_eq!(unreadable_chunk(&err), None);

        // CRC of the original bytes: the chunk was damaged since.
        let dir = tempfile::tempdir().unwrap();
        let originals = [chain[0].1.clone(), chain[1].1.clone()];
        write_test_chunk_with_crc(dir.path(), 0, &blocks, true, |i, _| {
            crc32fast::hash(&originals[i])
        });
        let mut seen = Vec::new();
        let err = replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen))
            .expect_err("undecodable");
        let c = corruption(&err);
        assert!(matches!(
            c,
            ChunkCorruption::ChecksumMismatch { offset, .. } if *offset == originals[0].len() as u64
        ));
        assert_eq!(seen.len(), 1, "the damaged block was not handed over");
        assert_eq!(unreadable_chunk(&err), Some((0, err.to_string(), None)));

        // No CRC recorded: no claim that it is intact.
        let dir = tempfile::tempdir().unwrap();
        write_test_chunk(dir.path(), 0, &blocks, true);
        let mut seen = Vec::new();
        let err = replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen))
            .expect_err("undecodable");
        let c = corruption(&err);
        assert!(matches!(
            c,
            ChunkCorruption::UndecodableIndexedBlock {
                crc: CrcCheck::NotRecorded,
                ..
            }
        ));
        assert_eq!(unreadable_chunk(&err), Some((0, err.to_string(), None)));
    }

    /// Every changed bit of a stored block stops the replay at it, also where the
    /// block still decodes. Without a recorded CRC the replay cannot tell.
    #[test]
    fn a_block_with_a_changed_byte_is_never_handed_over() {
        let chain = linked_vector_chain();
        let start = chain[0].1.len();
        let len = chain[1].1.len();
        let mut still_decodes = 0;
        for at in (0..len).step_by(97) {
            let mut changed = chain[1].1.clone();
            changed[at] ^= 1;
            still_decodes +=
                usize::from(dugite_serialization::decode_block_minimal(&changed).is_ok());
            let dir = tempfile::tempdir().unwrap();
            write_test_chunk_with_crc(dir.path(), 7, &chain, true, |_, b| crc32fast::hash(b));
            let path = dir.path().join("00007.chunk");
            let mut bytes = fs::read(&path).unwrap();
            bytes[start + at] ^= 1;
            fs::write(&path, bytes).unwrap();
            let mut seen = Vec::new();
            let err = replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen))
                .expect_err("damage");
            assert!(
                matches!(corruption(&err), ChunkCorruption::ChecksumMismatch { .. }),
                "byte {at}: {err:#}"
            );
            assert_eq!(unreadable_chunk(&err).unwrap().0, 7);
            assert_eq!(seen.len(), 1, "byte {at}");
        }
        assert!(still_decodes > 0, "control: some changes still decode");

        let dir = tempfile::tempdir().unwrap();
        write_test_chunk_with_crc(dir.path(), 7, &chain, true, |_, b| crc32fast::hash(b));
        let mut seen = Vec::new();
        replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen)).unwrap();
        assert_eq!(seen.len(), 3, "control: the right checksums");
    }

    /// The first index entry, or one after it, is lost: no block is left out.
    #[test]
    fn a_lost_index_entry_stops_the_replay() {
        let chain = linked_vector_chain();
        for lost in [0, 1, 2] {
            let dir = tempfile::tempdir().unwrap();
            write_test_chunk_with_crc(dir.path(), 0, &chain, true, |_, b| crc32fast::hash(b));
            let path = dir.path().join("00000.secondary");
            let mut index = fs::read(&path).unwrap();
            index.drain(lost * 56..(lost + 1) * 56);
            fs::write(&path, index).unwrap();
            let mut seen = Vec::new();
            let err = replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen))
                .expect_err("a lost entry");
            assert!(unreadable_chunk(&err).is_some(), "entry {lost}: {err:#}");
            assert_eq!(seen.len(), lost.saturating_sub(1), "entry {lost}");
        }
    }

    /// A file that cannot be read is an error with the file system's number, not
    /// damage, and not a missing index that the replay can do without.
    #[test]
    fn a_file_that_cannot_be_read_is_an_io_error() {
        let chain = linked_vector_chain();
        for extension in ["chunk", "secondary"] {
            let dir = tempfile::tempdir().unwrap();
            write_test_chunk(dir.path(), 3, &chain, true);
            let path = dir.path().join(format!("00003.{extension}"));
            fs::remove_file(&path).unwrap();
            fs::create_dir(&path).unwrap();
            let mut seen = Vec::new();
            let err = replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen))
                .expect_err("a directory cannot be read");
            assert!(err.downcast_ref::<ChunkCorruption>().is_none(), "{err:#}");
            let (chunk, reason, os_error) = unreadable_chunk(&err).expect("noted");
            assert_eq!((chunk, os_error), (3, Some(libc::EISDIR)), "{reason}");
            assert!(reason.contains(extension), "{reason}");
            assert!(seen.is_empty());
        }
    }

    /// The search for the chunk to start in does not take a file that cannot be read
    /// for a chunk without a slot (it would go to an earlier one) or for one that does
    /// not begin with an EBB (it would go past the chunk it looks for).
    #[test]
    fn a_failed_read_stops_the_search_for_the_first_chunk() {
        let chain = linked_vector_chain();
        // Which file is unreadable, whether there is an index, and what the index
        // names: a slot equal to the chunk number asks for the envelope.
        for (unreadable, with_index, slot) in [
            ("secondary", true, 2000),
            ("chunk", false, 2000),
            ("chunk", true, 1),
        ] {
            let what = format!("{unreadable}, index: {with_index}, slot {slot}");
            let dir = tempfile::tempdir().unwrap();
            write_test_chunk(dir.path(), 0, &[(10, chain[0].1.clone())], true);
            write_test_chunk(dir.path(), 1, &[(slot, chain[1].1.clone())], with_index);
            let path = dir.path().join(format!("00001.{unreadable}"));
            fs::remove_file(&path).unwrap();
            fs::create_dir(&path).unwrap();
            let err = read_chunk_first_block_slot(dir.path(), 1, 21_600).expect_err(&what);
            let (chunk, reason, os_error) = unreadable_chunk(&err).expect(&what);
            assert_eq!((chunk, os_error), (1, Some(libc::EISDIR)), "{what}");
            assert!(reason.contains(unreadable), "{what}: {reason}");

            // Through the replay: nothing is handed over before the error.
            let mut seen = Vec::new();
            let err =
                replay_from_chunk_files(dir.path(), 1000, 21_600, decode_like_the_node(&mut seen))
                    .expect_err(&what);
            assert_eq!(unreadable_chunk(&err).expect(&what).0, 1, "{what}");
            assert!(seen.is_empty(), "{what}");
        }
    }

    /// A chunk that ends before the block its index names has no slot: the search
    /// does not go past it, and the replay finds the damage.
    #[test]
    fn a_chunk_shorter_than_its_index_is_not_passed_over_by_the_search() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("00005.chunk"), [0x82]).unwrap();
        fs::write(dir.path().join("00005.secondary"), make_secondary_entry(5)).unwrap();
        let slot = read_chunk_first_block_slot(dir.path(), 5, 21_600).unwrap();
        assert_eq!(slot, None);
    }

    /// The node's replay takes no chunk that has data and no index: not without the
    /// file, with an empty one, or with less than one entry. An empty chunk has
    /// nothing to index.
    #[test]
    fn the_nodes_replay_refuses_a_chunk_without_an_index() {
        let chain = linked_vector_chain();
        for index in [None, Some(&[][..]), Some(&[0u8; 55][..])] {
            let dir = tempfile::tempdir().unwrap();
            write_test_chunk(dir.path(), 0, &chain[..1], true);
            write_test_chunk(dir.path(), 1, &[], false);
            write_test_chunk(dir.path(), 2, &[], true);
            write_test_chunk(dir.path(), 3, &chain[1..], false);
            if let Some(index) = index {
                fs::write(dir.path().join("00003.secondary"), index).unwrap();
            }
            let what = format!("index of {:?} bytes", index.map(<[u8]>::len));
            let mut seen = Vec::new();
            let err = replay_indexed_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen))
                .expect_err(&what);
            let data: u64 = chain[1..].iter().map(|(_, b)| b.len() as u64).sum();
            assert!(
                matches!(corruption(&err), ChunkCorruption::NoIndex { chunk_len, .. } if *chunk_len == data),
                "{what}: {err:#}"
            );
            assert_eq!(unreadable_chunk(&err), Some((3, err.to_string(), None)));
            assert_eq!(seen.len(), 1, "{what}: the chunks before it are replayed");

            // Control: with its index the chunk is replayed.
            write_test_chunk(dir.path(), 3, &chain[1..], true);
            let mut seen = Vec::new();
            let n = replay_indexed_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen))
                .unwrap();
            assert_eq!(n, 3, "{what}");
        }
    }

    // -----------------------------------------------------------------
    // Byron EBB, main, main
    // -----------------------------------------------------------------

    fn golden(name: &str) -> Vec<u8> {
        let path = format!(
            "{}/tests/fixtures/byron_golden/{name}.hex",
            env!("CARGO_MANIFEST_DIR")
        );
        hex::decode(fs::read_to_string(path).unwrap().trim()).unwrap()
    }

    /// Replace the `prev_hash` field of a Byron header (array(5): magic,
    /// prev_hash, ...) with `prev`.
    fn with_byron_parent(header: &[u8], prev: &Hash32) -> Vec<u8> {
        let mut d = minicbor::Decoder::new(header);
        assert_eq!(d.array().unwrap(), Some(5));
        d.skip().unwrap(); // protocol magic
        let at = d.position();
        assert_eq!(d.bytes().unwrap().len(), 32);
        let mut out = header.to_vec();
        out[at + 2..at + 34].copy_from_slice(prev.as_bytes());
        out
    }

    /// `[era, [header, body, extra]]` with every part already encoded.
    fn byron_block(era: u8, header: &[u8], body: &[u8], extra: &[u8]) -> Vec<u8> {
        let mut out = vec![0x82, era, 0x83];
        out.extend_from_slice(header);
        out.extend_from_slice(body);
        out.extend_from_slice(extra);
        out
    }

    /// A Byron epoch-boundary block, then two main blocks, each naming the
    /// decoder's hash of the one before: the chunk probe takes all three,
    /// with and without an index. The pieces are the cardano-ledger Byron
    /// golden vectors (see `tests/fixtures/byron_golden/README.md`): encoder
    /// output for the Byron block grammar, NOT chain bytes, and the parent
    /// links are the decoder's own hashes. So this checks the probe's
    /// handling of the Byron shapes (EBB tag 0, main tag 1, an EBB first)
    /// and NOT that the decoder's EBB hash equals the hash a real next block
    /// names: that needs real chain bytes.
    #[test]
    fn a_byron_ebb_then_two_main_blocks_replay_through_the_probe() {
        let extra = golden("ExtraBodyData");
        let mut blocks: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut parent = Hash32::from_bytes([0x11; 32]);
        for (i, era) in [0u8, 1, 1].into_iter().enumerate() {
            let (header, body) = if era == 0 {
                (golden("BoundaryBlockHeader"), golden("BoundaryBody"))
            } else {
                (golden("Header"), golden("Body"))
            };
            let header = with_byron_parent(&header, &parent);
            let cbor = byron_block(era, &header, &body, &extra);
            let block = dugite_serialization::decode_block_minimal(&cbor)
                .unwrap_or_else(|e| panic!("golden Byron block {i} (era tag {era}): {e}"));
            assert_eq!(block.era, dugite_primitives::era::Era::Byron);
            assert_eq!(*block.prev_hash(), parent);
            parent = *block.hash();
            blocks.push((i as u64, cbor));
        }

        for with_index in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            write_test_chunk(dir.path(), 0, &blocks, with_index);
            let mut seen = Vec::new();
            let n =
                replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen)).unwrap();
            assert_eq!(n, 3, "with_index={with_index}");
        }

        // The middle block no longer decodes: the probe refuses at it.
        let mut broken = blocks.clone();
        broken[1].1[1] = 20;
        let dir = tempfile::tempdir().unwrap();
        write_test_chunk(dir.path(), 0, &broken, false);
        let mut seen = Vec::new();
        let err = replay_from_chunk_files(dir.path(), 0, 0, decode_like_the_node(&mut seen))
            .expect_err("a Byron main block between two good ones must not be stepped over");
        assert!(matches!(corruption(&err), ChunkCorruption::Gap { .. }));
        assert_eq!(seen.len(), 1);
    }

    /// An import for an unknown network without a key, so that nothing is fetched in any case.
    pub(super) fn unknown_network(database_path: &Path) -> Import<'_> {
        Import {
            network_magic: 0xdead,
            database_path,
            temp_dir: None,
            genesis_vkey_override: None,
            skip_verification: true,
            allow_stale_pparams: false,
            include_ancillary: false,
            skip_if_present: false,
        }
    }

    /// An import into the directory of a running node is refused before anything is
    /// fetched or removed.
    #[tokio::test]
    async fn an_import_into_a_database_in_use_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let _node = dugite_storage::db_lock::DbDirLock::acquire(dir.path()).unwrap();
        let import = import_snapshot(unknown_network(dir.path()));
        let err = format!("{:#}", import.await.unwrap_err());
        assert!(err.contains("in use"), "{err}");
    }

    /// A database with a ledger state of an earlier import under each name it can have, and
    /// those folders.
    fn database_with_an_older_ledger_state() -> (tempfile::TempDir, [std::path::PathBuf; 3]) {
        use crate::node::start_point::{MITHRIL_STATE, MITHRIL_STATE_DONE, MITHRIL_STATE_TRIED};
        let dir = tempfile::tempdir().unwrap();
        let old = [MITHRIL_STATE, MITHRIL_STATE_TRIED, MITHRIL_STATE_DONE]
            .map(|name| dir.path().join(name));
        for folder in &old {
            write_ledger_state(folder, "10");
        }
        (dir, old)
    }

    fn write_ledger_state(folder: &Path, slot: &str) {
        fs::create_dir_all(folder.join(slot)).unwrap();
        fs::write(folder.join(slot).join("state"), slot).unwrap();
    }

    /// The two ways to an import without a new ledger state: `--no-include-ancillary`, and
    /// `--allow-stale-pparams` where the download with the ancillary archive fails. The next
    /// start replays, so it must find no older state, nor what the failed download left.
    #[tokio::test]
    async fn an_import_without_a_ledger_state_leaves_no_older_one() {
        for (include_ancillary, allow_stale_pparams, downloads) in
            [(false, false, 1), (false, true, 1), (true, true, 2)]
        {
            let (db, old) = database_with_an_older_ledger_state();
            let unpacked = tempfile::tempdir().unwrap();
            let new = unpacked.path().join("ledger");
            let mut asked = Vec::new();
            let has_ledger_state =
                download_with_fallback(include_ancillary, allow_stale_pparams, |ancillary| {
                    asked.push(ancillary);
                    if ancillary {
                        write_ledger_state(&new, "20");
                    }
                    async move {
                        anyhow::ensure!(!ancillary, "the ancillary archive has no signature");
                        Ok(())
                    }
                })
                .await
                .unwrap();
            assert_eq!((asked.len(), asked.last()), (downloads, Some(&false)));
            assert_eq!(new.exists(), include_ancillary, "control");

            replace_ledger_state(db.path(), &new, has_ledger_state, allow_stale_pparams).unwrap();
            for folder in &old {
                assert!(!folder.exists(), "{} is left", folder.display());
            }
        }
    }

    /// A new ledger state takes the place of the older one, and nothing of that is left in it.
    /// Where the archive was fetched and has none, the import ends and changes nothing.
    #[tokio::test]
    async fn an_import_with_a_ledger_state_replaces_the_older_one() {
        let has_ledger_state = download_with_fallback(true, false, |_| async { Ok(()) }).await;
        assert!(has_ledger_state.unwrap());
        let failed = download_with_fallback(true, false, |_| async { anyhow::bail!("no") }).await;
        assert!(failed.is_err());

        let (db, old) = database_with_an_older_ledger_state();
        let unpacked = tempfile::tempdir().unwrap();
        let new = unpacked.path().join("ledger");
        replace_ledger_state(db.path(), &new, true, false).expect_err("no ledger/ was unpacked");
        assert!(old.iter().all(|folder| folder.join("10/state").exists()));

        write_ledger_state(&new, "20");
        replace_ledger_state(db.path(), &new, true, false).unwrap();
        assert!(old[0].join("20/state").exists() && !old[0].join("10").exists());
        assert!(!old[1].exists() && !old[2].exists());
    }

    /// The next start would use an older ledger state that cannot be deleted, with a new one
    /// beside it or without. The import ends with an error that names it.
    #[test]
    fn an_older_ledger_state_that_cannot_be_deleted_ends_the_import() {
        use crate::node::start_point::tests_failed_read;
        for has_new in [false, true] {
            for n in 0..3 {
                let (db, old) = database_with_an_older_ledger_state();
                let unpacked = tempfile::tempdir().unwrap();
                let new = unpacked.path().join("ledger");
                write_ledger_state(&new, "20");
                tests_failed_read::arm(&old[n], libc::EBUSY, 0);
                let result = replace_ledger_state(db.path(), &new, has_new, false);
                assert!(!tests_failed_read::disarm(), "control: it was met");
                let error = format!("{:#}", result.expect_err("refused"));
                assert!(error.contains(&old[n].display().to_string()), "{error}");
                assert!(old[n].join("10/state").exists(), "control");
                assert!(
                    !old[0].join("20").exists(),
                    "the new state is not put in place"
                );
            }
        }
    }

    /// The first block of preprod, which follows the genesis, and the one after it.
    pub(super) fn first_preprod_blocks() -> Vec<Vec<u8>> {
        fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../dugite-storage/tests/fixtures/preprod_chunk0/blocks.txt"
        ))
        .unwrap()
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .take(2)
        .map(|l| hex::decode(l.split_whitespace().last().unwrap()).unwrap())
        .collect()
    }

    /// `--network-magic` has a default, and an import replaces the database: that of another
    /// network is refused before anything is fetched or changed.
    #[tokio::test]
    async fn an_import_over_the_database_of_another_network_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("protocolMagicId"), "1").unwrap();
        let import = import_snapshot(unknown_network(dir.path()));
        let err = format!("{:#}", import.await.unwrap_err());
        assert!(
            err.contains("holds network magic 1") && err.contains("57005"),
            "{err}"
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1, "no lock file");
    }

    /// Without a marker the chains themselves are compared, before the old one goes. A
    /// Byron block names its network magic, so that is told before the download.
    #[test]
    fn an_import_compares_an_unmarked_chain_with_the_download() {
        let blocks = first_preprod_blocks();
        let database = |first: Option<&[u8]>| {
            let dir = tempfile::tempdir().unwrap();
            if let Some(data) = first {
                fs::create_dir(dir.path().join("immutable")).unwrap();
                fs::write(dir.path().join("immutable/00000.chunk"), data).unwrap();
            }
            dir
        };
        let import = database(Some(&blocks[0]));
        let src = import.path().join("immutable");
        // The first block of preprod, a boundary block of 83 bytes, without its second half.
        let damaged = &blocks[0][..blocks[0].len() / 2];
        let first = first_block_of(&database(Some(damaged)).path().join("immutable")).unwrap();
        let unreadable = dugite_storage::immutable_validation::FirstBlock::Unreadable;
        assert_eq!(first, unreadable, "control");
        for (what, old, replaced) in [
            ("no database", None, true),
            ("the same chain", Some(&blocks[0][..]), true),
            ("a damaged chain", Some(damaged), true),
            ("another chain", Some(&blocks[1][..]), false),
        ] {
            let db = database(old);
            let checked = refuse_another_chain(db.path(), 1, &src);
            assert_eq!(checked.is_ok(), replaced, "{what}: {checked:?}");
            refuse_another_network(db.path(), 1).expect("the same network magic");
            let tells = matches!(what, "the same chain" | "another chain");
            let other = refuse_another_network(db.path(), 764_824_073);
            assert_eq!(other.is_err(), tells, "{what}: {other:?}");
            let marker = db.path().join("protocolMagicId");
            assert!(!marker.exists(), "{what}: the comparison marks nothing");
        }
    }

    /// The clean marker says that nobody has to look for damage. It is written over the
    /// verified files only, not over copies of them, and an old one never stays.
    #[test]
    fn copied_files_get_no_clean_marker() {
        for rename_works in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (src, dest) = (dir.path().join("src"), dir.path().join("immutable"));
            for (at, name) in [
                (&src, "00000.chunk"),
                (&dest, "00001.chunk"),
                (&dest, "clean"),
            ] {
                fs::create_dir_all(at).unwrap();
                fs::write(at.join(name), b"data").unwrap();
            }
            let verified = replace_immutable(&src, &dest, |from, to| {
                assert!(!dest.join("clean").exists(), "the old marker went first");
                if rename_works {
                    fs::rename(from, to)
                } else {
                    Err(std::io::Error::from(std::io::ErrorKind::CrossesDevices))
                }
            })
            .unwrap();
            assert_eq!(verified, rename_works);
            mark_if_verified(&dest, verified).unwrap();
            assert_eq!(fs::read(dest.join("00000.chunk")).unwrap(), b"data");
            assert!(!dest.join("00001.chunk").exists(), "the old files are gone");
            assert_eq!(dest.join("clean").exists(), rename_works);
        }
    }

    /// Preprod's first Byron chunk after an unclean stop, checked with the node's own
    /// body check: every block is kept, and a lost index is written again as it was.
    #[test]
    fn byron_blocks_without_an_index_are_kept() {
        use dugite_storage::immutable_validation::validate;
        const PREPROD_GENESIS: &str =
            "d4b8de7a11d929a323373cbab6c1a9bdc931beffff11db111cf9d57356ee1937";
        let fixture = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../dugite-storage/tests/fixtures/preprod_chunk0/blocks.txt"
        );
        let blocks: Vec<Vec<u8>> = fs::read_to_string(fixture)
            .unwrap()
            .lines()
            .map(|l| hex::decode(l.split_once(' ').unwrap().1).unwrap())
            .collect();
        assert_eq!(blocks.len(), 5);
        let dir = tempfile::tempdir().unwrap();
        let genesis = [dugite_primitives::hash::Hash32::from_hex(PREPROD_GENESIS).unwrap()];
        let check = || {
            validate(
                dir.path(),
                21_600,
                &genesis,
                crate::node::stored_body_bound_to_header,
            )
            .unwrap()
        };
        // The last block is named by the next one only, which is not here.
        let kept = blocks.len() as u64 - 1;
        fs::write(dir.path().join("00000.chunk"), blocks.concat()).unwrap();
        let found = check();
        assert_eq!(found.blocks, kept);
        found.apply().unwrap();
        let index = fs::read(dir.path().join("00000.secondary")).unwrap();
        assert_eq!(index.len() as u64, kept * 56);
        assert!(check().is_intact(), "the index that was written fits");

        // The last byte of the third block.
        let mut data = fs::read(dir.path().join("00000.chunk")).unwrap();
        let end: usize = blocks[..3].iter().map(Vec::len).sum();
        data[end - 1] ^= 1;
        fs::write(dir.path().join("00000.chunk"), &data).unwrap();
        assert_eq!(check().cut.expect("a cut").chunk, 0);
        assert_eq!(check().blocks, 2);
    }
}
