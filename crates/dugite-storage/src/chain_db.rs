//! ChainDB — block storage coordinator backed by ImmutableDB + VolatileDB.
//!
//! Blocks arrive from the network into the VolatileDB (in-memory). Once a
//! block is deeper than k (the security parameter), it is flushed to the
//! ImmutableDB (append-only chunk files on disk). The VolatileDB is lost on
//! crash and re-synced from peers.
//!
//! This design matches Haskell cardano-node's storage architecture and
//! eliminates the need for snapshot-based persistence of block data.

mod range;
mod visible;
pub use range::VisibleRange;
pub use visible::{ChainUpdate, StoredBlock};

use dugite_primitives::block::{Point, Tip};
use dugite_primitives::hash::{BlockHeaderHash, Hash32};
use dugite_primitives::leios::LeiosPoint;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_serialization::leios::inline_endorsed;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;
use tracing::{debug, trace, warn};

use crate::config::ImmutableConfig;
use crate::immutable_db::{ImmutableDB, ImmutableDBError, StorageFailure};
use crate::immutable_validation::{
    first_block, shelley_body_check, BodyCheck, FirstBlock, GenesisStart, StartOf,
};
use crate::leios_db::{EbStoreError, EndorserBlocks, Finals, InHeader, LeiosDb, Limits};
use crate::stop::{StopCause, StopState};
use crate::volatile_db::{Durability, Shown, UnreachablePrune, VolatileDB};
use crate::write_failure::WriteFailure;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Error, Debug)]
pub enum ChainDBError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Block not found: {0}")]
    BlockNotFound(String),
    #[error("ImmutableDB error: {0}")]
    Immutable(#[from] crate::immutable_db::ImmutableDBError),
    #[error(
        "database directory is locked by another dugite process — refusing concurrent \
         open of {lock_path}: a second writer would corrupt the ImmutableDB. The holder is \
         {holder}, or a tool that only reads, such as `dugite-node db info`. Such a tool \
         does not write its pid there, so the pid may belong to an unrelated process: look \
         at the process before you stop it"
    )]
    DatabaseLocked { lock_path: String, holder: String },
    /// The ImmutableDB has no block after the cursor, and the cursor is not its
    /// tip. Going on from the VolatileDB would leave blocks out.
    #[error("no block follows {hash} at slot {slot} in the ImmutableDB, whose tip is {tip}")]
    NotTheImmutableTip {
        slot: u64,
        hash: String,
        tip: String,
    },
    /// A reader stands on a block that has left the visible chain.
    #[error("{0} is not on the chain")]
    NotOnVisibleChain(Point),
    /// A flush moved `moved` blocks to the ImmutableDB and then failed.
    #[error("{source} (after {moved} blocks were moved to the ImmutableDB)")]
    PartlyFlushed {
        moved: u64,
        source: Box<ChainDBError>,
    },
    /// The selected chain does not continue the ImmutableDB. Copying it would
    /// leave blocks out.
    #[error("the selected chain does not follow the ImmutableDB: {0}")]
    NotTheNextBlock(String),
    /// Nothing is written any more, from the operation that failed on.
    #[error("{0}")]
    Stopped(#[from] StopCause),
    #[error("cannot open the VolatileDB in {path}: {source}")]
    VolatileOpen {
        path: String,
        source: std::io::Error,
    },
    #[error("the store of endorser blocks: {0}")]
    EndorserBlocks(#[from] EbStoreError),
}

impl ChainDBError {
    /// The stored blocks that could not be read, if that is what went wrong.
    pub fn storage_failure(&self) -> Option<&StorageFailure> {
        match self {
            Self::Immutable(ImmutableDBError::UnreadableChunk(failure))
            | Self::Stopped(StopCause::Unreadable(failure)) => Some(failure),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Default security parameter k (number of blocks before immutability).
///
/// This is the mainnet value. For testnets (e.g. preview k=432, preprod k=432),
/// the actual value should be read from Byron genesis `protocolConsts.k` and
/// passed to [`ChainDB::open_with_config`].
pub const DEFAULT_SECURITY_PARAM_K: usize = 2160;

/// How many endorser blocks one garbage collection deletes, while nobody else can use the ChainDB.
const MAX_ENDORSER_BLOCKS_DELETED: usize = 256;

/// `true` iff the stored block CBOR is a Byron Epoch Boundary Block.
///
/// Every stored block is the multi-era envelope `array(2) [era_tag, inner]`;
/// era_tag 0 = ByronEbb (see `dugite-serialization` `EraTag::from_u64`), so
/// an EBB always starts with the bytes `0x82 0x00`.  cardano-node records the
/// same fact out-of-band via the primary-index relative slot (rel slot 0 of
/// an EBB-capable chunk = EBB, `Ouroboros.Consensus.Storage.ImmutableDB.
/// Chunks.Layout.relativeSlotIsEBB`); dugite's variable-length chunks derive
/// it from the envelope tag instead — same information, byte-exact blocks.
///
/// Note: unlike cardano-node's `BlockOrEBB` secondary-index convention
/// (EpochNo for EBBs), the flush path stores the EBB's ABSOLUTE slot in the
/// secondary-index slot field.  Dugite chunks span many epochs, the slot
/// field drives binary search (`ChunkMeta.first_slot`/`last_slot`), and the
/// pre-existing EBB entries already use absolute slots — keeping it absolute
/// preserves the monotonic non-decreasing slot invariant.
#[inline]
pub(crate) fn is_byron_ebb_envelope(cbor: &[u8]) -> bool {
    cbor.len() >= 2 && cbor[0] == 0x82 && cbor[1] == 0x00
}

/// cardano-node's database marker file.
///
/// `Ouroboros.Consensus.Node.DbMarker` writes the network magic in decimal with
/// no trailing newline, and REFUSES to open a non-empty directory that lacks it:
///
/// ```text
/// cardano-node: Missing ".../protocolMagicId" but the folder was not empty
/// ```
///
/// Measured — that is the exact error cardano-node 11.0.1 gives for a dugite
/// database whose ImmutableDB is otherwise byte-identical to its own. Writing
/// it is the difference between a database another implementation can open and
/// one it rejects before reading a single chunk (issue #1081).
const DB_MARKER: &str = "protocolMagicId";

/// The network magic in the `protocolMagicId` marker of a database directory.
/// `None`: there is no marker. Changes nothing.
///
/// A marker that cannot be read, or that holds no network magic, is an error, as in
/// cardano-node (`CorruptDbMarker`): it is not known whose blocks these are.
pub fn read_db_marker(db_path: &Path) -> Result<Option<u32>, ChainDBError> {
    let path = db_path.join(DB_MARKER);
    let refused = |what: String| {
        ChainDBError::Io(std::io::Error::other(format!(
            "the network marker {} {what}",
            path.display()
        )))
    };
    match std::fs::read(&path) {
        Ok(found) => {
            let found = String::from_utf8_lossy(&found);
            match found.trim().parse() {
                Ok(magic) => Ok(Some(magic)),
                Err(_) => {
                    let start: String = found.chars().take(40).collect();
                    Err(refused(format!(
                        "holds {start:?}, which is no network magic"
                    )))
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(refused(format!("cannot be read: {e}"))),
    }
}

/// Check that the marker of a database directory names the network
/// `network_magic`. Returns whether there is a marker. Changes nothing.
///
/// cardano-node: `checkDbMarker`, ouroboros-consensus 5.5.0.0 `Node/DbMarker.hs`.
/// It also refuses a directory that has files and no marker; see
/// [`check_network`] for those.
pub fn check_db_marker(db_path: &Path, network_magic: u64) -> Result<bool, ChainDBError> {
    let advice = "Nothing was changed. Check the database path and the network of the \
                  configuration";
    match read_db_marker(db_path) {
        Ok(None) => Ok(false),
        Ok(Some(found)) if u64::from(found) == network_magic => Ok(true),
        Ok(Some(found)) => Err(ChainDBError::Io(std::io::Error::other(format!(
            "this database belongs to another network: {} holds network magic {found}, and \
             {network_magic} is expected. {advice}",
            db_path.join(DB_MARKER).display(),
        )))),
        Err(e) => Err(ChainDBError::Io(std::io::Error::other(format!(
            "{e}; {network_magic} is expected. {advice}"
        )))),
    }
}

/// Check that the database at `db_path` belongs to the network `network_magic`, and
/// change nothing. Call this before anything in the directory is opened: an open
/// repairs what it takes for damage. cardano-node checks its marker first of all too.
///
/// A database of an older dugite release has no marker. Its first stored block is then
/// compared with `genesis`. `true`: this network's database, or a new one. Mark it with
/// [`write_db_marker`], and this comparison is not needed again. `false`: it cannot be
/// told, so it must not be marked: a marker says that somebody checked.
///
/// Another genesis with the same network magic passes when there is a marker, as in
/// cardano-node.
pub fn check_network(
    db_path: &Path,
    network_magic: u64,
    genesis: &GenesisStart,
    chunk_size: u64,
) -> Result<bool, ChainDBError> {
    if check_db_marker(db_path, network_magic)? {
        return Ok(true);
    }
    let marker = db_path.join(DB_MARKER);
    let start = match first_block(&db_path.join("immutable"), chunk_size)? {
        FirstBlock::NoBlock => return Ok(true),
        FirstBlock::Block { prev, slot, .. } => genesis.judge(prev, slot),
        FirstBlock::Unreadable => StartOf::Unknown,
    };
    match start {
        StartOf::ThisNetwork => Ok(true),
        StartOf::Another(why) => Err(ImmutableDBError::NotThisChain {
            chunk: 0,
            reason: format!(
                "there is no network marker {}, and the first stored block {why}. The likely \
                 cause is the genesis configuration or the database path of another network; \
                 nothing was changed",
                marker.display(),
            ),
        }
        .into()),
        StartOf::Unknown => {
            warn!(
                "It is not known which network this database belongs to: there is no network \
                 marker {marker}, and the first stored block does not tell. The start goes on, \
                 for network magic {network_magic}. If that is right, write {network_magic} into \
                 this file; if not, stop the node and correct the database path",
                marker = marker.display(),
            );
            Ok(false)
        }
    }
}

/// Write cardano-node's `protocolMagicId` marker into a database directory. It is
/// there as a whole or not at all: an empty one would refuse the next start.
///
/// Idempotent, and refuses to overwrite a marker naming a DIFFERENT network —
/// that would relabel one chain's database as another's.
pub fn write_db_marker(db_path: &Path, network_magic: u64) -> Result<(), ChainDBError> {
    use std::io::Write;
    if check_db_marker(db_path, network_magic)? {
        return Ok(());
    }
    let unfinished = db_path.join(format!("{DB_MARKER}.tmp"));
    let mut file = std::fs::File::create(&unfinished)?;
    file.write_all(network_magic.to_string().as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&unfinished, db_path.join(DB_MARKER))?;
    crate::immutable_db::sync_dir(db_path)?;
    Ok(())
}

/// Slots per ImmutableDB chunk, `10 * k`.
///
/// This is the Byron epoch length, and cardano-node uses it as the chunk size
/// for the WHOLE chain — the hard-fork combinator takes its `ChunkInfo` from
/// the first era and never revisits it, so a Shelley epoch of 432000 slots
/// spans 20 chunks rather than one:
///
/// ```haskell
/// -- ouroboros-consensus, HardFork/Combinator/Node/InitStorage.hs
/// instance CanHardFork xs => NodeInitStorage (HardForkBlock xs) where
///   -- We use the chunk info from the first era
///   nodeImmutableDbChunkInfo cfg = ... nodeImmutableDbChunkInfo (hd cfgs)
///
/// -- ouroboros-consensus-cardano, Byron/Node.hs
/// instance NodeInitStorage ByronBlock where
///   nodeImmutableDbChunkInfo = simpleChunkInfo . coerce . kEpochSlots . gdK ...
///
/// -- cardano-ledger, Cardano/Chain/ProtocolConstants.hs
/// kEpochSlots = EpochSlots . (*) 10 . unBlockCount
/// ```
///
/// mainnet and preprod (k = 2160) use 21600; preview (k = 432) uses 4320.
/// Both confirmed by measuring real databases (issue #1081).
pub fn immutable_chunk_size(k: usize) -> u64 {
    (k as u64) * 10
}

/// The offsets (blocks back from the tip) of the points a ChainSync client
/// offers in `MsgFindIntersect`.
///
/// ouroboros-consensus 5.4.0.1,
/// `Ouroboros/Consensus/MiniProtocol/ChainSync/Client.hs` L2045-2049:
///
/// ```haskell
/// mkOffsets :: SecurityParam -> Word64 -> [Word64]
/// mkOffsets (SecurityParam k) maxOffset =
///   [0] ++ takeWhile (< l) [fib n | n <- [2 ..]] ++ [l]
///  where
///   l = unNonZero k `min` maxOffset
/// ```
///
/// `fib 2 = 1`, `fib 3 = 2`, so for `k = 2160` this is
/// `[0,1,2,3,5,8,13,21,34,55,89,144,233,377,610,987,1597,2160]` (the doc
/// comment at L2034-2036). `maxOffset` is the length of the current chain
/// fragment (L1059), so `l` is the oldest point we could roll back to.
pub fn mk_offsets(k: u64, max_offset: u64) -> Vec<u64> {
    let l = k.min(max_offset);
    let mut out = vec![0];
    // (fib n, fib (n + 1)) starting at n = 2.
    let (mut fib_n, mut fib_n1) = (1u64, 2u64);
    while fib_n < l {
        out.push(fib_n);
        let next = fib_n.saturating_add(fib_n1);
        fib_n = fib_n1;
        fib_n1 = next;
    }
    out.push(l);
    out
}

/// The `MsgFindIntersect` offer for an intersection window (see
/// [`ChainDB::intersection_window`]): `AF.selectPoints (mkOffsets k maxOffset)`
/// (Client.hs L1059-1064).
///
/// `window[i]` is the point `i` blocks back from the tip and its last element
/// is offset `l`, so `mk_offsets(k, window.len() - 1)` yields exactly the
/// offsets Haskell computes (`min k (min k len) == min k len`). Offsets past
/// the window are dropped, as `selectPointsSpec` drops offsets `>= len`.
/// Haskell keeps duplicates (an empty fragment gives `[0, 0]`, the anchor
/// twice); so does this.
pub fn select_intersection_points(window: &[Point], k: u64) -> Vec<Point> {
    let Some(max_offset) = window.len().checked_sub(1) else {
        return Vec::new();
    };
    mk_offsets(k, max_offset as u64)
        .into_iter()
        .filter_map(|o| usize::try_from(o).ok().and_then(|o| window.get(o)).cloned())
        .collect()
}

// ---------------------------------------------------------------------------
// ChainDB
// ---------------------------------------------------------------------------

/// A block on its way to the ImmutableDB: `(slot, hash, block_no, cbor)`.
type BlockToMove = (u64, Hash32, u64, Vec<u8>);

/// The answer of [`ChainDB::count_blocks_back_from`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlocksBack {
    pub blocks: u64,
    /// The store has the chain back to before the slot, or to its beginning.
    /// Otherwise there may be more blocks.
    pub complete: bool,
}

/// A stored block that claims to certify an endorser block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CertifyingBlock {
    pub hash: Hash32,
    /// Its predecessor, whose header announces the endorser block.
    pub announced_by: Hash32,
    pub certifies: LeiosPoint,
}

/// Block storage coordinator: ImmutableDB (on-disk) + VolatileDB (in-memory).
///
/// Blocks are first stored in the VolatileDB. When they are deeper than k
/// blocks from the tip, they are flushed to the ImmutableDB. The ImmutableDB
/// is append-only chunk files that are inherently durable.
pub struct ChainDB {
    _path: PathBuf,
    immutable: ImmutableDB,
    volatile: VolatileDB,
    immutable_tip: Option<(SlotNo, Hash32, BlockNo)>,
    /// Security parameter k — blocks deeper than k from the tip are flushed
    /// to immutable storage, and a fork switch rolls back at most k. It is
    /// consensus's k (the node passes the Shelley genesis `securityParam`),
    /// NOT the Byron k that fixes the ImmutableDB chunk size.
    security_param_k: usize,
    /// The Limit on Eagerness published by the Genesis governor (None /
    /// `LoeState::Disabled` ⇒ praos behaviour — selection unconstrained).
    loe_handle: Option<std::sync::Arc<arc_swap::ArcSwap<dugite_consensus::loe::LoeState>>>,
    /// Cached index over the currently-published LoE (invalidated by Arc
    /// pointer identity when the governor republishes).
    loe_view: Option<crate::loe_trim::LoeView>,
    /// What the open-time crash-recovery prune removed from the VolatileDB.
    open_prune: UnreachablePrune,
    /// Whether this ChainDB may still be changed; the same for both databases.
    stop: StopState,
    /// `None` when this is open for reading.
    leios: Option<Arc<LeiosDb>>,
    /// Exclusive advisory lock on the database directory (issue #929).
    /// Held for the lifetime of this ChainDB; released on drop / process
    /// death. Prevents a second dugite process from interleaving writes.
    _dir_lock: Option<crate::db_lock::DbDirLock>,
}

/// The ChainDB as the tasks of the node share it.
///
/// Its only write lock is the guard that marks the ChainDB when a panic drops it, so
/// no writer can leave it half changed without a mark.
pub struct SharedChainDb(tokio::sync::RwLock<ChainDB>);

impl SharedChainDb {
    pub fn new(chain_db: ChainDB) -> Self {
        Self(tokio::sync::RwLock::new(chain_db))
    }

    pub async fn read(&self) -> tokio::sync::RwLockReadGuard<'_, ChainDB> {
        self.0.read().await
    }

    /// See [`tokio::sync::RwLock::blocking_read`].
    pub fn blocking_read(&self) -> tokio::sync::RwLockReadGuard<'_, ChainDB> {
        self.0.blocking_read()
    }

    pub fn try_read(
        &self,
    ) -> Result<tokio::sync::RwLockReadGuard<'_, ChainDB>, tokio::sync::TryLockError> {
        self.0.try_read()
    }

    pub fn try_write(&self) -> Result<ChangingChainDb<'_>, tokio::sync::TryLockError> {
        self.0.try_write().map(ChangingChainDb)
    }

    pub async fn write(&self) -> ChangingChainDb<'_> {
        ChangingChainDb(self.0.write().await)
    }
}

/// The write lock of a [`SharedChainDb`].
///
/// tokio's lock is not poisoned by a panic. This guard marks the ChainDB instead,
/// before it releases the lock: whoever waits for it finds the mark, and no flush
/// makes permanent what the panic left half changed.
///
/// No `.await` in the middle of a change: a task that is cancelled there drops the
/// guard without a panic, and a half change would stay unmarked.
pub struct ChangingChainDb<'a>(tokio::sync::RwLockWriteGuard<'a, ChainDB>);

impl std::ops::Deref for ChangingChainDb<'_> {
    type Target = ChainDB;
    fn deref(&self) -> &ChainDB {
        &self.0
    }
}

impl std::ops::DerefMut for ChangingChainDb<'_> {
    fn deref_mut(&mut self) -> &mut ChainDB {
        &mut self.0
    }
}

impl Drop for ChangingChainDb<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.stop.set(StopCause::Panicked);
        }
    }
}

impl ChainDB {
    /// Open or create a ChainDB at the given path using the default config.
    ///
    /// Opens ImmutableDB from `<path>/immutable/` for both reading existing
    /// chunk files and writing new ones. VolatileDB starts empty (re-synced
    /// from peers on restart).
    ///
    /// Uses default epoch parameters (epoch 0, length 432000, first slot 0).
    /// For production use, prefer `open_with_config` with accurate epoch info.
    pub fn open(db_path: &Path) -> Result<Self, ChainDBError> {
        Self::open_with_config(
            db_path,
            &ImmutableConfig::default(),
            DEFAULT_SECURITY_PARAM_K,
        )
    }

    /// Open or create a ChainDB at the given path with the given ImmutableDB config
    /// and security parameter k (number of blocks to retain in volatile storage).
    ///
    /// The ImmutableDB chunk size is derived from `k` — see
    /// [`immutable_chunk_size`].
    pub fn open_with_config(
        db_path: &Path,
        config: &ImmutableConfig,
        k: usize,
    ) -> Result<Self, ChainDBError> {
        Self::open_with_chunk_size(db_path, config, k, immutable_chunk_size(k))
    }

    /// Open a ChainDB for INSPECTION only — no writes of any kind.
    ///
    /// Tools that merely report on a database must use this. Every other open
    /// path enters write mode, which removes the `clean` marker and records the
    /// chunk size; a tool that guessed `k` (there is no genesis file in hand)
    /// would stamp the wrong slots-per-chunk into a database whose correctly
    /// configured node is then refused at startup (#1081). The ImmutableDB is
    /// opened with [`ImmutableDB::open_read_only`], which repairs nothing either;
    /// [`Self::immutable_findings`] says what is damaged. A lock file is used if
    /// there is one, and not written: see [`Self::is_locked`].
    ///
    /// The VolatileDB is not read, so this has no blocks of it, and its tip is the
    /// ImmutableDB's.
    pub fn open_read_only(db_path: &Path, body_check: BodyCheck) -> Result<Self, ChainDBError> {
        let dir_lock = crate::db_lock::DbDirLock::acquire_existing(db_path)?;
        let immutable = ImmutableDB::open_read_only(&db_path.join("immutable"), body_check)?;
        let immutable_tip = if immutable.total_blocks() > 0 {
            Some((
                SlotNo(immutable.tip_slot()),
                immutable.tip_hash(),
                BlockNo(immutable.tip_block_no()),
            ))
        } else {
            None
        };

        let stop = immutable.stop_state();
        let mut volatile = VolatileDB::new(Durability::NoImmutableStore);
        volatile.share_stop(stop.clone());
        Ok(Self {
            _path: db_path.to_path_buf(),
            immutable,
            volatile,
            immutable_tip,
            security_param_k: DEFAULT_SECURITY_PARAM_K,
            loe_handle: None,
            loe_view: None,
            open_prune: UnreachablePrune::default(),
            stop,
            leios: None,
            _dir_lock: dir_lock,
        })
    }

    /// Whether this open holds the lock of the database directory. Only
    /// [`Self::open_read_only`] goes on without one, when there is no lock file.
    pub fn is_locked(&self) -> bool {
        self._dir_lock.is_some()
    }

    /// The endorser blocks that the blocks of this ChainDB announce. `None` when it is open for
    /// reading only.
    pub fn endorser_blocks(&self) -> Option<&Arc<LeiosDb>> {
        self.leios.as_ref()
    }

    /// See [`ImmutableDB::findings`].
    pub fn immutable_findings(&self) -> &[String] {
        self.immutable.findings()
    }

    /// Open or create a ChainDB with an explicit ImmutableDB chunk size.
    ///
    /// Only tests and tools should need this; the node opens through
    /// [`Self::open_with_genesis`], with the consensus `k` (the rollback
    /// window), the chunk size of the genesis `k` and its genesis parents.
    pub fn open_with_chunk_size(
        db_path: &Path,
        config: &ImmutableConfig,
        k: usize,
        chunk_size: u64,
    ) -> Result<Self, ChainDBError> {
        Self::open_with_genesis_parents(db_path, config, k, chunk_size, &[], shelley_body_check)
    }

    /// As [`Self::open_with_chunk_size`], naming the parent hashes (besides the
    /// Shelley null prev hash, `Hash32::ZERO`) that mean "follows genesis": the
    /// Byron genesis hash a Byron chain's epoch-0 EBB carries. With an empty
    /// ImmutableDB, only blocks descending from a genesis parent are candidates
    /// of the restart selection. `body_check` is Haskell's `checkIntegrity`, for
    /// the validation of the stored blocks after an unclean stop.
    pub fn open_with_genesis_parents(
        db_path: &Path,
        config: &ImmutableConfig,
        k: usize,
        chunk_size: u64,
        genesis_parents: &[Hash32],
        body_check: BodyCheck,
    ) -> Result<Self, ChainDBError> {
        let genesis = GenesisStart {
            parents: genesis_parents.to_vec(),
            byron_slots: 0,
        };
        Self::open_with_genesis(db_path, config, k, chunk_size, &genesis, body_check)
    }

    /// As [`Self::open_with_genesis_parents`], also saying whether the chain starts in
    /// Byron. The node opens through this.
    pub fn open_with_genesis(
        db_path: &Path,
        config: &ImmutableConfig,
        k: usize,
        chunk_size: u64,
        genesis: &GenesisStart,
        body_check: BodyCheck,
    ) -> Result<Self, ChainDBError> {
        debug!(path = %db_path.display(), k, index_type = ?config.index_type, "Opening ChainDB");
        std::fs::create_dir_all(db_path)?;

        // Issue #929: take the exclusive DB-directory lock before touching
        // any other file. cardano-node does the same (`withLockDB`) — a
        // second writer on the same directory is guaranteed corruption.
        let dir_lock = crate::db_lock::DbDirLock::acquire(db_path)?;

        let immutable_dir = db_path.join("immutable");
        std::fs::create_dir_all(&immutable_dir)?;

        let finals = Finals::open(db_path, chunk_size)?;
        let immutable = ImmutableDB::open_for_writing_checked(
            &immutable_dir,
            config,
            chunk_size,
            genesis,
            body_check,
            Some(&|point| finals.holds(point)),
        )?;

        let immutable_tip = if immutable.total_blocks() > 0 {
            Some((
                SlotNo(immutable.tip_slot()),
                immutable.tip_hash(),
                BlockNo(immutable.tip_block_no()),
            ))
        } else {
            None
        };

        if let Some((slot, _, _)) = immutable_tip {
            debug!(
                slot = slot.0,
                blocks = immutable.total_blocks(),
                "ChainDB: ImmutableDB tip"
            );
        }

        let leios = LeiosDb::open(
            db_path,
            immutable_tip.map(|(slot, _, _)| slot),
            finals,
            Limits::default(),
            immutable.stop_state(),
        )?;

        // Open VolatileDB with WAL for crash recovery
        let volatile_dir = db_path.join("volatile");
        // Without its log every block of this run would be lost at the next start.
        // An `FsError` ends cardano-node's start as well.
        let mut volatile = VolatileDB::open(
            &volatile_dir,
            Durability::Store(immutable.durability_handle()),
        )
        .map_err(|source| ChainDBError::VolatileOpen {
            path: volatile_dir.display().to_string(),
            source,
        })?;
        let stop = immutable.stop_state();
        volatile.share_stop(stop.clone());

        // Haskell's initial chain selection considers only the blocks that descend
        // from the ImmutableDB's tip, or from genesis when that is empty, and
        // deletes nothing (`initialChainSelection`, `ChainSel.hs` L115-206 in
        // ouroboros-consensus 5.5.0.0). So a block above the tip that does not
        // connect to it stays stored: a crash can leave such a gap, or a cut at the
        // end of the ImmutableDB. Selecting it would put the ChainDB's tip above
        // blocks the ledger cannot apply; kept, it is selected as soon as the
        // blocks before it have arrived.
        //
        // At or below the tip the blocks are dropped, as Haskell's garbage
        // collection by slot does: the copy to the ImmutableDB defers WAL
        // reclamation (`remove_flushed_blocks`), so every restart, a clean one
        // included, replays the copied blocks.
        //
        // Opening does not fsync a pristine tail chunk, so blocks flushed into
        // it before a crash may be in the page cache only, and the prune
        // durably drops their stale WAL entries. Make the tail durable FIRST; if
        // that fails the open fails (and the prune does not run).
        immutable.sync_tail()?;
        let open_prune: UnreachablePrune;
        if let Some((anchor_slot, anchor_hash, anchor_block_no)) = immutable_tip {
            let dead_forks = volatile.count_dead_forks_above(
                &anchor_hash,
                anchor_slot.0,
                immutable
                    .tip_block_no_is_known()
                    .then_some(anchor_block_no.0),
            );
            open_prune = volatile.prune_unreachable_from(&anchor_hash, anchor_slot.0);
            if let Some(cause @ StopCause::WriteFailed(_)) = stop.cause() {
                return Err(cause.into());
            }
            if open_prune.at_or_below_anchor > 0 {
                debug!(
                    removed = open_prune.at_or_below_anchor,
                    anchor_slot = anchor_slot.0,
                    "VolatileDB: dropped persisted blocks at or below the immutable tip \
                     (already immutable or unadoptable forks)"
                );
            }
            if dead_forks > 0 {
                debug!(
                    blocks = dead_forks,
                    anchor_slot = anchor_slot.0,
                    "VolatileDB: holds blocks of forks that branched off before the \
                     immutable tip; they can no longer be adopted and are \
                     garbage-collected once the immutable tip has passed them"
                );
            }
            let disconnected = open_prune.above_anchor.saturating_sub(dead_forks);
            if disconnected > 0 {
                warn!(
                    blocks = disconnected,
                    anchor = %anchor_hash.to_hex(),
                    anchor_slot = anchor_slot.0,
                    "VolatileDB: holds blocks unreachable from the immutable tip, because \
                     blocks before them are missing. They are kept, and can be selected \
                     once the missing blocks have been fetched from peers"
                );
            }
            // The WAL replay selected among ALL stored blocks.
            volatile.anchor_at(anchor_slot, anchor_hash);
            if open_prune.total() > 0 {
                volatile.reselect_selected_chain();
            }
        } else {
            // An empty ImmutableDB: Haskell's anchor is genesis, so only blocks
            // that descend from the genesis point are candidates
            // (`initialChainSelection`, `ChainSel.hs` L158-166, L206). It only
            // SELECTS: nothing is deleted, and a subtree a crash left unconnected
            // to genesis stays stored (Haskell's VolatileDB drops blocks only by
            // slot, `garbageCollect`, once the ImmutableDB has passed them).
            open_prune = UnreachablePrune::default();
            volatile.set_genesis_anchor(genesis.parents.clone(), true);
            if volatile.genesis_anchor_has_no_root() {
                warn!(
                    "VolatileDB holds blocks but none follows genesis: no genesis \
                     parent is configured for this chain, so none can be selected"
                );
            }
        }

        let mut db = ChainDB {
            _path: db_path.to_path_buf(),
            immutable,
            volatile,
            immutable_tip,
            security_param_k: k,
            loe_handle: None,
            loe_view: None,
            open_prune,
            stop,
            leios: Some(leios),
            _dir_lock: Some(dir_lock),
        };
        db.wait_for_endorser_blocks()?;
        debug!(
            volatile_blocks = db.volatile.len(),
            "ChainDB opened successfully"
        );
        Ok(db)
    }

    /// Select among the chains without a block that waits for its endorser block, as Haskell's
    /// initial chain selection does (`ignoreParkedCertRBSuc`, ouroboros-consensus 12.0.1
    /// `ChainDB/Impl/ChainSel.hs`). These blocks stay stored.
    ///
    /// The node has validated the selected chain, so what its blocks certify is certified. Of
    /// another block that is not known: its header only claims it.
    fn wait_for_endorser_blocks(&mut self) -> Result<(), ChainDBError> {
        let Some(leios) = self.leios.clone() else {
            return Ok(());
        };
        let parked = self.parked();
        if let Some(first) = self.volatile.first_selected_of(&parked) {
            warn!(
                block = %first,
                "No chain with this stored block is selected before the endorser block that it \
                 certifies has arrived"
            );
            self.volatile.reselect_without(&parked);
        }
        for (_, block) in self.volatile.selected_blocks() {
            if let Some(block) = block.filter(|block| block.leios.certifies) {
                if let Some(point) = self.announced_by(&block.prev_hash)? {
                    leios.certify(point);
                }
            }
        }
        Ok(())
    }

    /// The stored blocks that certify an endorser block which is not complete. No chain with one
    /// is selected (Haskell `isParkedCertRB`, ouroboros-consensus 12.0.1
    /// `ChainDB/Impl/Leios.hs`).
    pub fn parked(&self) -> HashSet<Hash32> {
        let blocks = self.volatile.blocks();
        let parked = blocks.filter(|(_, b)| self.is_parked(&b.prev_hash, b.leios));
        parked.map(|(hash, _)| *hash).collect()
    }

    /// The blocks that are not final and claim to certify an endorser block which is not known to
    /// be certified, or which is not complete. A block of a fork can have a complete one: its
    /// certificate was verified before the last start, and until it is again the endorser block
    /// can be deleted to make room.
    pub fn uncertain_certificates(&self) -> Vec<CertifyingBlock> {
        let Some(store) = &self.leios else {
            return Vec::new();
        };
        let blocks = self.volatile.blocks();
        let blocks = blocks.filter(|(_, b)| b.leios.certifies);
        let blocks = blocks.filter_map(|(hash, b)| {
            Some(CertifyingBlock {
                hash: *hash,
                announced_by: b.prev_hash,
                certifies: self.announced_by(&b.prev_hash).ok().flatten()?,
            })
        });
        let done = |point| store.is_certified(point) && store.is_complete(point);
        blocks.filter(|block| !done(block.certifies)).collect()
    }

    /// Whether a block after `prev` with this in its header waits. It does also if its
    /// predecessor is not known, or announces nothing, or cannot be read.
    fn is_parked(&self, prev: &Hash32, leios: InHeader) -> bool {
        let Some(store) = self.leios.as_ref().filter(|_| leios.certifies) else {
            return false;
        };
        let announced = self.announced_by(prev).unwrap_or_else(|e| {
            warn!(block = %prev, "The announcement of a stored block cannot be read: {e}");
            None
        });
        !announced.is_some_and(|point| store.is_complete(point))
    }

    /// `block` as a client of this node gets it: with the transactions of the endorser block that
    /// it certifies in place of its own, of which it has none. A client has no other way to see
    /// them (`inlineCertifiedEbTxs`, ouroboros-consensus 12.0.1
    /// `MiniProtocol/ChainSync/Server.hs`). Peers get the stored block.
    ///
    /// An error if the endorser block is not there: cardano-node drops the client then.
    pub fn for_clients(&self, block: Vec<u8>) -> Result<Vec<u8>, ChainDBError> {
        if !InHeader::of(&block)?.certifies {
            return Ok(block);
        }
        let read = |e| EbStoreError::Read(format!("a stored block does not decode: {e}"));
        let header = dugite_serialization::split_block(&block[2..])
            .map_err(read)?
            .header;
        let hash = header.prev_hash;
        let point = self.announced_by(&hash)?.ok_or_else(|| {
            EbStoreError::Read(format!("block {hash} announces no endorser block"))
        })?;
        let store = self.leios.as_ref();
        let closure = store.map_or(Ok(None), |store| store.closure(point))?;
        let closure = closure.ok_or(EbStoreError::NotComplete(point))?;
        let inlined = inline_endorsed(&block, closure.transactions());
        Ok(inlined.map_err(read)?)
    }

    /// Whether a stored block that is not selected certifies an endorser block which is complete.
    pub fn has_unselected_certifying_block(&self) -> bool {
        self.volatile.blocks().any(|(hash, b)| {
            b.leios.certifies
                && !self.volatile.is_on_selected_chain(hash)
                && !self.is_parked(&b.prev_hash, b.leios)
        })
    }

    /// The endorser block that the stored block `hash` announces.
    fn announced_by(&self, hash: &Hash32) -> Result<Option<LeiosPoint>, ChainDBError> {
        if let Some(block) = self.volatile.get_block(hash) {
            return Ok(block.leios.announces);
        }
        let Some(cbor) = self.get_block(hash)? else {
            return Ok(None);
        };
        Ok(InHeader::of(&cbor)?.announces)
    }

    /// The stored blocks that did not descend from the immutable tip at the open:
    /// removed at or below it, kept above it.
    pub fn open_prune(&self) -> UnreachablePrune {
        self.open_prune
    }

    /// The security parameter k used by this ChainDB instance.
    pub fn security_param_k(&self) -> usize {
        self.security_param_k
    }

    /// Whether a block is ignored instead of stored, because no chain through it
    /// can be adopted: its number is at or below the immutable tip's.
    ///
    /// Haskell's `olderThanImmTip` (ouroboros-consensus 5.5.0.0,
    /// `ChainDB/Impl/ChainSel.hs` L572-579), with its one exception: an EBB
    /// shares the number of the block before it, so the EBB that follows the
    /// immutable tip has the tip's number and is not too old.
    ///
    /// Haskell compares with the block k below the tip of the selected chain,
    /// where its ImmutableDB ends within moments. Dugite's ImmutableDB ends
    /// further back, so some blocks are stored that cardano-node ignores, and
    /// none is ignored that cardano-node stores. The ImmutableDB's own tip is
    /// used because the ledger has applied everything up to it; the selected
    /// chain can hold blocks the ledger has yet to refuse.
    ///
    /// `false` while the tip's number is not known for certain
    /// (`ImmutableDB::tip_block_no_is_known`).
    pub fn is_older_than_immutable_tip(&self, block_no: BlockNo, is_ebb: bool) -> bool {
        match self.immutable_tip {
            Some((_, _, tip)) if self.immutable.tip_block_no_is_known() => {
                block_no < tip || (block_no == tip && !is_ebb)
            }
            _ => false,
        }
    }

    // -- Writes -------------------------------------------------------------

    /// Store a new block (goes to VolatileDB).
    ///
    /// Returns `Ok(true)` iff the block extended the selected chain (i.e. it
    /// became the new selected-chain tip). Returns `Ok(false)` when the block
    /// was stored as a fork block. Returns `Ok(false)` also when the block was
    /// already present (duplicate check short-circuits before VolatileDB write).
    ///
    /// An error is a [`StopCause`]: the block is not stored, nothing is
    /// known about its validity, and the node must stop.
    pub fn add_block(
        &mut self,
        hash: BlockHeaderHash,
        slot: SlotNo,
        block_no: BlockNo,
        prev_hash: BlockHeaderHash,
        cbor: Vec<u8>,
    ) -> Result<bool, ChainDBError> {
        self.stop.check()?;
        trace!(
            hash = %hash.to_hex(),
            slot = slot.0,
            block_no = block_no.0,
            "ChainDB: adding block to volatile"
        );

        if self.has_block(&hash) {
            trace!(hash = %hash.to_hex(), "ChainDB: block already exists, skipping");
            return Ok(false);
        }

        self.refresh_loe_view();
        let allow_extend = self.may_be_selected_after(&hash, &prev_hash, &cbor);
        let extends = self.volatile.store_block(
            hash,
            slot.0,
            block_no.0,
            prev_hash,
            cbor,
            None,
            allow_extend,
        )?;
        Ok(extends)
    }

    /// Variant of [`add_block`] that also keeps the block's `SelectView` in the
    /// VolatileDB, for chain selection (#497).
    pub fn add_block_with_view(
        &mut self,
        hash: BlockHeaderHash,
        slot: SlotNo,
        block_no: BlockNo,
        prev_hash: BlockHeaderHash,
        cbor: Vec<u8>,
        view: dugite_consensus::SelectView,
    ) -> Result<bool, ChainDBError> {
        self.stop.check()?;
        if self.has_block(&hash) {
            return Ok(false);
        }
        self.refresh_loe_view();
        let allow_extend = self.may_be_selected_after(&hash, &prev_hash, &cbor);
        let extends = self.volatile.store_block(
            hash,
            slot.0,
            block_no.0,
            prev_hash,
            cbor,
            Some(view),
            allow_extend,
        )?;
        Ok(extends)
    }

    /// Write a block to the VolatileDB and leave the selection alone (Haskell
    /// `VolatileDB.putBlock`): chain selection decides what to do with it. The
    /// caller has checked that the block is not stored yet.
    ///
    /// An error is a [`StopCause`]: the block is not stored, nothing is known about
    /// its validity, and the node must stop.
    pub fn store_block(
        &mut self,
        hash: BlockHeaderHash,
        slot: SlotNo,
        block_no: BlockNo,
        prev_hash: BlockHeaderHash,
        cbor: Vec<u8>,
        view: Option<dugite_consensus::SelectView>,
    ) -> Result<(), ChainDBError> {
        self.stop.check()?;
        self.volatile
            .store_block(hash, slot.0, block_no.0, prev_hash, cbor, view, false)?;
        Ok(())
    }

    /// See [`VolatileDB::fits_on_selection`].
    pub fn fits_on_selection(&self, hash: &BlockHeaderHash) -> bool {
        let immutable_tip = self.immutable_tip.as_ref().map(|(_, hash, _)| hash);
        self.volatile.fits_on_selection(hash, immutable_tip)
    }

    /// See [`VolatileDB::maximal_candidates`].
    pub fn maximal_candidates(
        &self,
        from: &BlockHeaderHash,
        skip: Option<&std::collections::HashSet<BlockHeaderHash>>,
    ) -> Vec<BlockHeaderHash> {
        self.volatile.maximal_candidates(from, skip)
    }

    /// See [`VolatileDB::has_invalid_ancestor_off_selection`].
    pub fn has_invalid_ancestor_off_selection(
        &self,
        hash: &BlockHeaderHash,
        invalid: &std::collections::HashSet<BlockHeaderHash>,
    ) -> bool {
        self.volatile
            .has_invalid_ancestor_off_selection(hash, invalid)
    }

    /// See [`VolatileDB::chain_contains`].
    pub fn stored_chain_contains(&self, tip: &BlockHeaderHash, block: &BlockHeaderHash) -> bool {
        self.volatile.chain_contains(tip, block)
    }

    /// See [`VolatileDB::extend_selection_with`].
    pub fn extend_selection_with(&mut self, hash: &BlockHeaderHash) {
        self.volatile.extend_selection_with(hash);
    }

    /// Install the LoE handle published by the Genesis governor.
    ///
    /// Absent handle (or a published `LoeState::Disabled`) keeps chain
    /// selection byte-identical to praos.
    pub fn set_loe_handle(
        &mut self,
        handle: std::sync::Arc<arc_swap::ArcSwap<dugite_consensus::loe::LoeState>>,
    ) {
        self.loe_handle = Some(handle);
        self.loe_view = None;
    }

    /// Refresh the cached LoE view if the governor republished or the immutable
    /// tip moved.
    pub fn refresh_loe_view(&mut self) {
        let Some(handle) = &self.loe_handle else {
            return;
        };
        let current = handle.load_full();
        let immutable_tip = self.immutable_tip.map(|(_, hash, _)| hash);
        if !self
            .loe_view
            .as_ref()
            .is_some_and(|v| v.is_view_of(&current, immutable_tip))
        {
            self.loe_view = Some(crate::loe_trim::LoeView::build(current, immutable_tip));
        }
    }

    /// `trimToLoE` verdict for a candidate tip in the VolatileDB.
    /// `Allowed` when no LoE is installed (praos).
    pub fn loe_verdict(&self, candidate_tip: &BlockHeaderHash) -> crate::loe_trim::LoeVerdict {
        match &self.loe_view {
            Some(view) if !view.disabled => {
                crate::loe_trim::loe_verdict_for_candidate(&self.volatile, candidate_tip, view)
            }
            _ => crate::loe_trim::LoeVerdict::Allowed,
        }
    }

    /// Whether a new block may become the tip of the selected chain.
    fn may_be_selected_after(
        &self,
        hash: &BlockHeaderHash,
        prev: &BlockHeaderHash,
        cbor: &[u8],
    ) -> bool {
        self.follows_the_selection(hash, prev)
            && self.loe_allows_extension(hash, prev)
            && !self.is_parked(prev, InHeader::of(cbor).unwrap_or_default())
    }

    /// Whether the block follows the end of the current chain. With no volatile
    /// block selected that is the ImmutableDB's tip, or genesis when that is
    /// empty: any other block is stored and not selected, as in cardano-node,
    /// where a block neither fits after the current chain nor is reachable from
    /// it (`constructPreferableCandidates`, `ChainSel.hs`). A peer can send one:
    /// a child of an old immutable block, or of a block that was refused.
    fn follows_the_selection(&self, hash: &BlockHeaderHash, prev: &BlockHeaderHash) -> bool {
        if self.volatile.selected_chain_len() > 0 {
            // The VolatileDB compares with the last selected block.
            return true;
        }
        match self.immutable_tip {
            Some((_, tip, _)) => *prev == tip,
            None => self.volatile.is_genesis_parent(hash, prev),
        }
    }

    /// Whether the LoE permits extending the selected chain with a block
    /// whose parent is the current tip. `true` when no LoE installed.
    fn loe_allows_extension(&self, hash: &BlockHeaderHash, prev: &BlockHeaderHash) -> bool {
        match &self.loe_view {
            Some(view) if !view.disabled => {
                crate::loe_trim::loe_allows_extension(&self.volatile, hash, prev, view)
            }
            _ => true,
        }
    }

    /// Cap the freshly-rebuilt selection at `max_depth` blocks past the
    /// immutable tip — Haskell's initial-chain-selection k-limit when the
    /// LoE is enabled (`maximalCandidates succsOf (Just k)`):
    ///
    /// > "Shutting down a syncing node and then restarting it should not
    /// >  cause it to select the longest chain in the VolDB, since that
    /// >  chain might be adversarial."
    ///
    /// Called by the node at startup in genesis mode, after the VolatileDB
    /// WAL replay rebuilt `selected_chain`. Truncated blocks stay in the
    /// VolatileDB and re-enter selection under the live LoE.
    pub fn truncate_selection_to_depth(&mut self, max_depth: u64) -> usize {
        self.volatile.truncate_selection_to_depth(max_depth)
    }

    /// Slot and block number of a VolatileDB block (LoE trim bookkeeping).
    pub fn get_volatile_block_meta(&self, hash: &BlockHeaderHash) -> Option<(SlotNo, BlockNo)> {
        self.volatile
            .get_block(hash)
            .map(|b| (SlotNo(b.slot), BlockNo(b.block_no)))
    }

    /// Slot, block number and parent hash of a VolatileDB block: enough to
    /// walk a stored chain back (the Genesis governor rebuilds a peer's
    /// candidate below the point where it met our chain).
    pub fn get_volatile_block_link(
        &self,
        hash: &BlockHeaderHash,
    ) -> Option<(SlotNo, BlockNo, BlockHeaderHash)> {
        self.volatile
            .get_block(hash)
            .map(|b| (SlotNo(b.slot), BlockNo(b.block_no), b.prev_hash))
    }

    /// What the chain order reads from a VolatileDB block, see
    /// [`VolatileDB::view_of`].
    pub fn volatile_view(
        &mut self,
        hash: &BlockHeaderHash,
    ) -> Option<dugite_consensus::SelectView> {
        self.volatile.view_of(hash)
    }

    /// [`Self::volatile_view`] for a caller with shared access, see
    /// [`VolatileDB::read_view_of`].
    pub fn read_volatile_view(
        &self,
        hash: &BlockHeaderHash,
    ) -> Option<dugite_consensus::SelectView> {
        self.volatile.read_view_of(hash)
    }

    /// Store multiple blocks in a batch (all go to VolatileDB).
    pub fn add_blocks_batch(
        &mut self,
        blocks: Vec<(BlockHeaderHash, SlotNo, BlockNo, BlockHeaderHash, Vec<u8>)>,
    ) -> Result<(), ChainDBError> {
        self.stop.check()?;
        if blocks.is_empty() {
            return Ok(());
        }

        for (hash, slot, block_no, prev_hash, cbor) in blocks {
            if self.has_block(&hash) {
                trace!(hash = %hash.to_hex(), slot = slot.0, "ChainDB: block already exists, skipping");
                continue;
            }
            let allow_extend = self.follows_the_selection(&hash, &prev_hash);
            self.volatile.store_block(
                hash,
                slot.0,
                block_no.0,
                prev_hash,
                cbor,
                None,
                allow_extend,
            )?;
        }
        Ok(())
    }

    /// Store multiple blocks for bulk import (directly to ImmutableDB).
    /// The blocks must be unique, in order, and follow the ImmutableDB's tip:
    /// that is not checked here. The node does not use this on its database;
    /// its copy is [`Self::flush_to_immutable_batch_retain`], which checks.
    ///
    /// The `is_ebb` flag in each tuple should be `true` for Byron Epoch
    /// Boundary Blocks (which store epoch number instead of slot in the
    /// secondary index).
    pub fn put_blocks_batch(
        &mut self,
        blocks: &[(SlotNo, &BlockHeaderHash, BlockNo, &[u8], bool)],
    ) -> Result<(), ChainDBError> {
        if blocks.is_empty() {
            return Ok(());
        }

        self.stop.check()?;
        for &(slot, hash, block_no, cbor, is_ebb) in blocks {
            self.immutable
                .append_block(slot.0, block_no.0, hash, cbor, is_ebb)
                .inspect_err(|e| self.keep_immutable_failure("appended to", e))?;
            self.immutable_tip = Some((slot, *hash, block_no));
            self.volatile.anchor_at(slot, *hash);
        }
        Ok(())
    }

    // -- Reads --------------------------------------------------------------

    /// Get block CBOR by hash. Checks VolatileDB first, then ImmutableDB.
    pub fn get_block(&self, hash: &BlockHeaderHash) -> Result<Option<Vec<u8>>, ChainDBError> {
        // Check volatile first (recent blocks)
        if let Some(cbor) = self.volatile.get_block_cbor(hash) {
            return Ok(Some(cbor.to_vec()));
        }
        // Fall back to immutable (historical blocks)
        if let Some(cbor) = self.immutable.get_block(hash) {
            return Ok(Some(cbor));
        }
        Ok(None)
    }

    /// Number of blocks currently in the volatile (in-memory) database.
    ///
    /// This includes the blocks of other forks, which remain in the store until
    /// the ImmutableDB has passed their slot. Use
    /// `volatile_selected_chain_count()` to count only the canonical-chain window.
    pub fn volatile_block_count(&self) -> usize {
        self.volatile.len()
    }

    /// Number of blocks on the active selected chain in the volatile database.
    ///
    /// Unlike `volatile_block_count()`, this excludes blocks that were
    /// displaced by a rollback. Returns 0 when the volatile chain is empty (e.g.,
    /// after rolling back past all volatile blocks to an immutable anchor point).
    pub fn volatile_selected_chain_count(&self) -> usize {
        self.volatile.selected_chain_len()
    }

    /// The database directory this ChainDB was opened from.
    ///
    /// Needed by #1057's genesis-divergence marker: the BlockFetch worker that
    /// detects the wedge has the ChainDB but not the node's config, and the marker
    /// must land next to the data it describes.
    pub fn db_path(&self) -> &Path {
        &self._path
    }

    /// Clear all volatile blocks. Used when the volatile DB has blocks from
    /// a fork that no longer connects to the ledger tip (e.g., after crash
    /// or restart with a different chain).
    pub fn clear_volatile(&mut self) {
        if self.stop.check().is_err() {
            return;
        }
        self.volatile.clear();
    }

    /// Lower the WAL compaction slack so a test can cross it with a few blocks.
    #[doc(hidden)]
    pub fn set_volatile_wal_compaction_slack(&mut self, bytes: u64) {
        self.volatile.set_wal_compaction_slack(bytes);
    }

    /// Control whether every VolatileDB WAL append issues an `fsync`.
    ///
    /// See [`VolatileDB::set_wal_sync_per_write`].  Wired into the at-tip
    /// detector so durability follows the standard cardano-node model:
    /// per-block fsync at tip, periodic batched fsync during catch-up.
    pub fn set_volatile_wal_sync_per_write(&mut self, sync: bool) {
        self.volatile.set_wal_sync_per_write(sync);
    }

    /// Force an `fsync` of the VolatileDB WAL.  See
    /// [`VolatileDB::sync_wal`] — pair with `set_volatile_wal_sync_per_write(false)`
    /// from a periodic background task during catch-up.
    pub fn sync_volatile_wal(&mut self) -> std::io::Result<()> {
        self.stop.check()?;
        self.volatile.sync_wal()
    }

    /// Get the current chain tip (higher of volatile and immutable).
    pub fn get_tip(&self) -> Tip {
        let vol_tip = self.volatile.get_tip().map(|(slot, hash, block_no)| Tip {
            point: Point::Specific(SlotNo(slot), hash),
            block_number: BlockNo(block_no),
        });

        let imm_tip = self.immutable_tip.map(|(slot, hash, block_no)| Tip {
            point: Point::Specific(slot, hash),
            block_number: block_no,
        });

        match (vol_tip, imm_tip) {
            (Some(v), Some(i)) => {
                if v.point.slot().unwrap_or(SlotNo(0)) >= i.point.slot().unwrap_or(SlotNo(0)) {
                    v
                } else {
                    i
                }
            }
            (Some(t), None) | (None, Some(t)) => t,
            (None, None) => Tip::origin(),
        }
    }

    /// The genesis parents this ChainDB was opened with (besides `ZERO`).
    pub fn genesis_parents(&self) -> &[Hash32] {
        self.volatile.genesis_parents()
    }

    /// Get the tip info (slot, hash, block_no) if available.
    pub fn get_tip_info(&self) -> Option<(SlotNo, BlockHeaderHash, BlockNo)> {
        let vol = self
            .volatile
            .get_tip()
            .map(|(s, h, b)| (SlotNo(s), h, BlockNo(b)));
        let imm = self.immutable_tip;

        match (vol, imm) {
            (Some(v), Some(i)) => {
                if v.0 >= i.0 {
                    Some(v)
                } else {
                    Some(i)
                }
            }
            (Some(v), None) => Some(v),
            (None, Some(i)) => Some(i),
            (None, None) => None,
        }
    }

    /// Get the ImmutableDB tip as a `Tip`.
    ///
    /// Returns `Tip::origin()` when the ImmutableDB is empty (no blocks have
    /// been finalised yet).  Used by the `ChainFragment` initialisation at
    /// startup to establish the anchor point of the volatile chain window.
    pub fn get_immutable_tip(&self) -> Tip {
        match self.immutable_tip {
            Some((slot, hash, block_no)) => Tip {
                point: Point::Specific(slot, hash),
                block_number: block_no,
            },
            None => Tip::origin(),
        }
    }

    /// Get the ImmutableDB tip as a `Point`.
    ///
    /// Returns `None` when the ImmutableDB is empty.  Used for:
    /// - Fork snapshot detection on startup (canonicality check)
    /// - ChainSync intersection negotiation when fork divergence is detected
    ///   (the ImmutableDB tip is a finalized canonical anchor guaranteed to be
    ///   known by all peers on the correct network)
    pub fn get_immutable_tip_point(&self) -> Option<Point> {
        self.immutable_tip
            .map(|(slot, hash, _block_no)| Point::Specific(slot, hash))
    }

    /// Return minimal `BlockHeader` stubs for the current volatile selected
    /// chain, ordered oldest → newest (same order as the selected chain).
    ///
    /// Only the fields required by `ChainFragment` are populated:
    /// - `header_hash` — the block hash
    /// - `prev_hash`   — the predecessor hash
    /// - `slot`        — absolute slot number
    /// - `block_number`— height
    ///
    /// All other `BlockHeader` fields (keys, VRF output, KES sig, etc.) are
    /// zeroed.  Callers that need the full header should fetch it from
    /// VolatileDB via `get_block`.
    /// The volatile selected-chain points (immutable tip exclusive →
    /// selection tip inclusive) as `(slot, hash)`, oldest first: the node's
    /// own already-adopted volatile window. The Genesis governor puts its
    /// prefix back under a peer's fragment that starts on it.
    pub fn volatile_selected_points(&self) -> Vec<(u64, [u8; 32])> {
        self.volatile
            .selected_chain_entries()
            .into_iter()
            .map(|(hash, slot, _block_no, _prev)| (slot, *hash.as_bytes()))
            .collect()
    }

    /// How many blocks of the selected chain have a slot in `[from_slot, to_slot]`.
    ///
    /// The volatile selected chain is read from its in-memory index and the immutable part from
    /// the secondary indexes, so no block body is read. The immutable part is only consulted
    /// when every volatile block is already at or after `from_slot`: slots ascend along the
    /// chain, so a volatile block before `from_slot` puts every immutable block before it too.
    pub fn count_selected_blocks_in_slot_range(
        &self,
        from_slot: u64,
        to_slot: u64,
    ) -> Result<usize, ChainDBError> {
        let points = self.volatile_selected_points();
        let in_range = points
            .iter()
            .filter(|(slot, _)| *slot >= from_slot && *slot <= to_slot);
        if points.iter().any(|(slot, _)| *slot < from_slot) {
            return Ok(in_range.count());
        }
        // The immutable tip is the block just below the volatile window.
        Ok(in_range.count()
            + self
                .immutable
                .count_blocks_in_slot_range(from_slot, to_slot)?)
    }

    /// The blocks from `from_slot` on along the chain that ends with the block `tip`,
    /// which need not be our selected chain. `None` when that block is not stored.
    ///
    /// No block body is read except that of the first immutable block. A Byron
    /// boundary block counts as a block.
    pub fn count_blocks_back_from(
        &self,
        tip: &BlockHeaderHash,
        from_slot: u64,
    ) -> Result<Option<BlocksBack>, ChainDBError> {
        let mut blocks = 0;
        let mut at = *tip;
        while let Some((slot, _, parent)) = self.get_volatile_block_link(&at) {
            if slot.0 < from_slot {
                return Ok(Some(BlocksBack {
                    blocks,
                    complete: true,
                }));
            }
            blocks += 1;
            at = parent;
        }
        let Some(slot) = self.immutable.slot_of(&at)? else {
            let complete = at == Hash32::ZERO || self.genesis_parents().contains(&at);
            return Ok((blocks > 0).then_some(BlocksBack { blocks, complete }));
        };
        blocks += self.immutable.count_blocks_in_slot_range(from_slot, slot)? as u64;
        let first = self.immutable.get_block_at_or_after_slot(0)?;
        Ok(Some(BlocksBack {
            blocks,
            complete: first.is_some_and(|(first, ..)| first < from_slot),
        }))
    }

    pub fn get_volatile_chain_headers(&self) -> Vec<dugite_primitives::block::BlockHeader> {
        // Walk the selected chain from oldest to newest, building header stubs
        // from the VolatileBlock metadata (no CBOR decode needed).
        self.volatile
            .selected_chain_entries()
            .into_iter()
            .map(|(hash, slot, block_no, prev_hash)| {
                dugite_primitives::block::BlockHeader {
                    header_hash: hash,
                    prev_hash,
                    slot: dugite_primitives::time::SlotNo(slot),
                    block_number: dugite_primitives::time::BlockNo(block_no),
                    // Remaining fields are not needed for ChainFragment and
                    // are zeroed / empty.
                    issuer_vkey: Vec::new(),
                    vrf_vkey: Vec::new(),
                    vrf_result: dugite_primitives::block::VrfOutput {
                        output: Vec::new(),
                        proof: Vec::new(),
                    },
                    epoch_nonce: dugite_primitives::hash::Hash32::ZERO,
                    body_size: 0,
                    body_hash: dugite_primitives::hash::Hash32::ZERO,
                    operational_cert: dugite_primitives::block::OperationalCert {
                        hot_vkey: Vec::new(),
                        sequence_number: 0,
                        kes_period: 0,
                        sigma: Vec::new(),
                    },
                    protocol_version: dugite_primitives::block::ProtocolVersion {
                        major: 0,
                        minor: 0,
                    },
                    kes_signature: Vec::new(),
                    nonce_vrf_output: Vec::new(),
                    nonce_vrf_proof: Vec::new(),
                    header_protocol: dugite_primitives::block::HeaderProtocol::Praos,
                    leios: None,
                }
            })
            .collect()
    }

    /// Check if a block exists by hash.
    pub fn has_block(&self, hash: &BlockHeaderHash) -> bool {
        self.volatile.has_block(hash) || self.immutable.has_block(hash)
    }

    /// Check if a block hash is on the current canonical chain.
    ///
    /// The canonical chain is:
    ///   * every block on the volatile `selected_chain` (the active chain
    ///     within the rollback window), AND
    ///   * every block in the ImmutableDB (k-deep blocks are finalised).
    ///
    /// A fork block that exists in `self.blocks` but has been displaced by
    /// a chain switch returns `false`.
    ///
    /// Used by the ChainSync server to detect when its cursor's block has
    /// been rolled back off the active chain and to trigger a downstream
    /// `MsgRollBackward` before serving any further `MsgRollForward`.
    pub fn is_on_chain(&self, hash: &BlockHeaderHash) -> bool {
        self.volatile.is_on_selected_chain(hash) || self.immutable.has_block(hash)
    }

    /// Actual slot of `hash` **if it is on the canonical chain** (#908).
    ///
    /// The canonical chain is the volatile `selected_chain` plus the whole
    /// ImmutableDB. A fork block stored alongside the chain returns `None`, as
    /// does an unknown hash.
    ///
    /// This exists because the ChainSync server must validate a client's
    /// `MsgFindIntersect` point — is this hash canonical, and does the client's
    /// claimed slot match? — and [`Self::find_chain_ancestor`] cannot answer
    /// that for the deep history: it resolves only the volatile selected chain
    /// and the single immutable *tip*, so ANY immutable block below the tip
    /// came back `None` and the point was rejected. Dugite's client offered such
    /// deep anchors then (`get_immutable_historical_points`), so a dugite server
    /// answered `MsgIntersectNotFound` to every well-formed deep point a peer
    /// offered — the server-side half of the #908 reconnect loop, and the
    /// reason a peer could only intersect on our live tip block.
    ///
    /// An immutable index that cannot be read is an error, not "not canonical".
    pub fn canonical_point_slot(
        &self,
        hash: &BlockHeaderHash,
    ) -> Result<Option<SlotNo>, ChainDBError> {
        if self.volatile.is_on_selected_chain(hash) {
            return Ok(self.volatile.get_block(hash).map(|b| SlotNo(b.slot)));
        }
        if let Some((slot, immutable_tip_hash, _)) = self.immutable_tip {
            if &immutable_tip_hash == hash {
                return Ok(Some(slot));
            }
        }
        Ok(self.immutable.slot_of(hash)?.map(SlotNo))
    }

    /// Find the most recent ancestor of `start_hash` that is on the current
    /// canonical chain.  Returns `Some((slot, hash, block_no))` for that
    /// ancestor, or `None` when no ancestor on the active chain can be
    /// located.
    ///
    /// Designed for the ChainSync server's cursor-revalidation flow: callers
    /// invoke this after observing `!is_on_chain(cursor_hash)`, i.e.
    /// `start_hash` is a fork block in VolatileDB (or not present at all).
    ///
    /// Resolution order:
    ///   1. `start_hash` is on the volatile `selected_chain` → return it.
    ///   2. `start_hash` is the immutable tip → return it.
    ///   3. Walk `prev_hash` through volatile, find the first hash on the
    ///      selected chain → return it.
    ///   4. Walk halted at the volatile/immutable boundary; if the halt
    ///      point's `prev_hash` matches the immutable tip → return the
    ///      immutable tip.
    ///   5. Otherwise → `None`.
    ///
    /// This is the Rust equivalent of the cursor revalidation Haskell's
    /// `Ouroboros.Consensus.Storage.ChainDB.Follower` performs after a
    /// chain switch: rewind to the most recent ancestor still on chain
    /// (anchor of the new fragment, which is always the immutable tip or
    /// a more recent block).
    pub fn find_chain_ancestor(
        &self,
        start_hash: &BlockHeaderHash,
    ) -> Option<(SlotNo, BlockHeaderHash, BlockNo)> {
        // 1. start_hash on volatile selected chain → return it.
        if self.volatile.is_on_selected_chain(start_hash) {
            let block = self.volatile.get_block(start_hash)?;
            return Some((SlotNo(block.slot), *start_hash, BlockNo(block.block_no)));
        }

        // 2. start_hash IS the immutable tip → return it.
        if let Some((slot, hash, block_no)) = self.immutable_tip {
            if &hash == start_hash {
                return Some((slot, hash, block_no));
            }
        }

        // 3. Walk volatile prev_hash chain back to selected_chain.
        if let Some((slot, hash, block_no)) = self.volatile.find_selected_chain_ancestor(start_hash)
        {
            return Some((SlotNo(slot), hash, BlockNo(block_no)));
        }

        // 4. Walk halted; check if the root's prev_hash matches the immutable tip.
        let chain = self.volatile.walk_chain_back(start_hash);
        if let Some(root) = chain.first() {
            if let Some(root_block) = self.volatile.get_block(root) {
                if let Some((slot, hash, block_no)) = self.immutable_tip {
                    if hash == root_block.prev_hash {
                        return Some((slot, hash, block_no));
                    }
                }
            }
        }

        // 5. Unreachable.
        None
    }

    /// Get block CBOR by block number.
    pub fn get_block_by_number(
        &self,
        block_no: BlockNo,
    ) -> Result<Option<(SlotNo, BlockHeaderHash, Vec<u8>)>, ChainDBError> {
        // Check volatile first
        if let Some((slot, hash, cbor)) = self.volatile.get_block_by_number(block_no.0) {
            return Ok(Some((SlotNo(slot), hash, cbor.to_vec())));
        }
        // ImmutableDB doesn't have a block_no index, so we can't look up by number there.
        // This is only used for LSM replay which won't be needed with the new architecture.
        Ok(None)
    }

    /// Get blocks in a slot range `[from, to]` inclusive, in slot order.
    pub fn get_blocks_in_slot_range(
        &self,
        from_slot: SlotNo,
        to_slot: SlotNo,
    ) -> Result<Vec<Vec<u8>>, ChainDBError> {
        let mut blocks = Vec::new();

        // Get from ImmutableDB first (historical blocks)
        blocks.extend(
            self.immutable
                .get_blocks_in_slot_range(from_slot.0, to_slot.0)?,
        );

        // Get from VolatileDB
        for (_hash, cbor) in self
            .volatile
            .get_blocks_in_slot_range(from_slot.0, to_slot.0)
        {
            blocks.push(cbor.to_vec());
        }

        Ok(blocks)
    }

    /// Get the first block strictly after `after_slot`.
    pub fn get_next_block_after_slot(
        &self,
        after_slot: SlotNo,
    ) -> Result<Option<(SlotNo, BlockHeaderHash, Vec<u8>)>, ChainDBError> {
        let imm_result = self
            .immutable
            .get_next_block_after_slot(after_slot.0)?
            .map(|(s, h, cbor)| (SlotNo(s), h, cbor));

        let vol_result = self
            .volatile
            .get_next_block_after_slot(after_slot.0)
            .map(|(s, h, cbor)| (SlotNo(s), h, cbor.to_vec()));

        // Return whichever has the lower (earlier) slot
        match (imm_result, vol_result) {
            (Some((is, ih, ic)), Some((vs, vh, vc))) => {
                if is <= vs {
                    Ok(Some((is, ih, ic)))
                } else {
                    Ok(Some((vs, vh, vc)))
                }
            }
            (Some(r), None) | (None, Some(r)) => Ok(Some(r)),
            (None, None) => Ok(None),
        }
    }

    /// Get the chain-order successor of the block identified by `(slot, hash)`.
    ///
    /// Point-aware counterpart of [`get_next_block_after_slot`]: a Byron EBB
    /// shares its absolute slot with the first main block of the epoch, so a
    /// slot-only cursor cannot step from the EBB to the same-slot main block.
    /// Mirrors cardano-node, whose ChainSync followers and BlockFetch ranges
    /// are keyed by `Point` (slot + hash), with same-slot EBB/main pairs
    /// disambiguated by header hash.
    ///
    /// Resolution order:
    /// 1. cursor on the volatile selected chain → its selected-chain
    ///    successor (`None` = cursor is the tip);
    /// 2. cursor in the immutable chain → next entry in chunk order; when
    ///    the cursor IS the immutable tip, the oldest volatile
    ///    selected-chain block at-or-after `slot` (the seam). Any other cursor
    ///    without a successor is an error, never a jump to the VolatileDB:
    ///    cardano-node's follower also switches to the in-memory chain only
    ///    when `pt == pointAtImmutableDBTip` (ouroboros-consensus 5.5.0.0
    ///    `ChainDB/Impl/Follower.hs` L374-405, `rollForwardImmutableDB`);
    /// 3. cursor at the origin (`Point::denotes_origin`: slot 0, all-zero hash) →
    ///    the first block of the chain, whatever its slot. The origin is before
    ///    slot 0, not in it: cardano-node streams from it with
    ///    `StreamFromExclusive GenesisPoint`, which starts at the first block;
    /// 4. unknown cursor (fork block / stale hash) → the pre-existing
    ///    slot-based merge.
    pub fn get_next_block_after_point(
        &self,
        slot: SlotNo,
        hash: &BlockHeaderHash,
    ) -> Result<Option<(SlotNo, BlockHeaderHash, Vec<u8>)>, ChainDBError> {
        if Point::Specific(slot, *hash).denotes_origin() {
            return self.first_block();
        }

        if self.volatile.get_block(hash).is_some() {
            if self.volatile.is_on_selected_chain(hash) {
                return Ok(self
                    .volatile
                    .get_next_block_after_point(hash)
                    .map(|(s, h, cbor)| (SlotNo(s), h, cbor.to_vec())));
            }
            // Fork-block cursor — fall back to the slot-based merge.
            return self.get_next_block_after_slot(slot);
        }

        if self.immutable.has_block(hash) {
            if let Some((s, h, cbor)) = self.immutable.get_next_block_after_point(slot.0, hash)? {
                return Ok(Some((SlotNo(s), h, cbor)));
            }
            if self.immutable.tip_hash() != *hash {
                return Err(ChainDBError::NotTheImmutableTip {
                    slot: slot.0,
                    hash: hash.to_hex(),
                    tip: self.immutable.tip_hash().to_hex(),
                });
            }
            // Cursor is the immutable tip — the successor (if any) is the
            // oldest volatile selected-chain block at-or-after `slot`.  A
            // same-slot sibling that PRECEDES the cursor cannot appear here:
            // the EBB is flushed before its same-slot main block, so by the
            // time the cursor is in immutable, no earlier same-slot block
            // remains in the volatile window.
            return Ok(self
                .volatile
                .get_block_at_or_after_slot(slot.0)
                .map(|(s, h, cbor)| (SlotNo(s), h, cbor.to_vec())));
        }

        self.get_next_block_after_slot(slot)
    }

    /// The first block of the chain: of the ImmutableDB, or of the selected chain
    /// if nothing is immutable yet.
    fn first_block(&self) -> Result<Option<(SlotNo, BlockHeaderHash, Vec<u8>)>, ChainDBError> {
        if let Some((s, h, cbor)) = self.immutable.get_block_at_or_after_slot(0)? {
            return Ok(Some((SlotNo(s), h, cbor)));
        }
        Ok(self
            .volatile
            .first_selected_block()
            .map(|(s, h, cbor)| (SlotNo(s), h, cbor.to_vec())))
    }

    /// Get the first block at or after a given slot (inclusive `>=`).
    ///
    /// Checks both ImmutableDB and VolatileDB, returning the block with the
    /// lowest slot that is `>= slot`.
    pub fn get_block_at_or_after_slot(
        &self,
        slot: SlotNo,
    ) -> Result<Option<(SlotNo, BlockHeaderHash, Vec<u8>)>, ChainDBError> {
        let imm_result = self
            .immutable
            .get_block_at_or_after_slot(slot.0)?
            .map(|(s, h, cbor)| (SlotNo(s), h, cbor));

        let vol_result = self
            .volatile
            .get_block_at_or_after_slot(slot.0)
            .map(|(s, h, cbor)| (SlotNo(s), h, cbor.to_vec()));

        match (imm_result, vol_result) {
            (Some((is, ih, ic)), Some((vs, vh, vc))) => {
                if is <= vs {
                    Ok(Some((is, ih, ic)))
                } else {
                    Ok(Some((vs, vh, vc)))
                }
            }
            (Some(r), None) | (None, Some(r)) => Ok(Some(r)),
            (None, None) => Ok(None),
        }
    }

    // -- Chain history ------------------------------------------------------

    /// Walk backwards from the volatile tip through `prev_hash` links,
    /// returning up to `max_count` [`Point`]s representing the recent chain
    /// history.
    ///
    /// This is used for ChainSync intersection negotiation so the peer has
    /// enough historical points to find a common ancestor — even when the
    /// local tip is a freshly-forged block the peer hasn't seen yet.
    ///
    /// The returned list starts with the volatile tip (most recent) and
    /// walks backwards.  Immutable historical points (sampled from older
    /// chunk secondary indexes) are appended so that even if the immutable
    /// tip was an orphaned forged block flushed on shutdown, older canonical
    /// blocks are still offered to the peer.
    pub fn get_chain_points(&self, max_count: usize) -> Vec<Point> {
        let mut points = Vec::new();

        // Walk backwards through volatile blocks via prev_hash links.
        if let Some((_slot, tip_hash, _block_no)) = self.volatile.get_tip() {
            let mut current_hash = tip_hash;
            while points.len() < max_count {
                if let Some(block) = self.volatile.get_block(&current_hash) {
                    points.push(Point::Specific(SlotNo(block.slot), current_hash));
                    if block.prev_hash == Hash32::ZERO {
                        break; // genesis or legacy WAL entry
                    }
                    current_hash = block.prev_hash;
                } else {
                    break; // reached immutable boundary or missing block
                }
            }
        }

        // Include the in-memory immutable tip (covers the active/unflushed
        // chunk whose secondary index hasn't been written to disk yet).
        if let Some((slot, hash, _block_no)) = self.immutable_tip {
            if !points.iter().any(|p| p.hash() == Some(&hash)) {
                points.push(Point::Specific(slot, hash));
            }
        }

        // Also sample older finalized chunks' last entries in reverse
        // order. This matters when the immutable tip itself is an orphaned
        // block: a database written by an early version whose shutdown flush
        // moved the WHOLE VolatileDB, forged losers included (the shutdown
        // flush is k-deep now), or one that does not share our chain's recent
        // history. Older canonical blocks from earlier chunks give the peer a
        // valid ancestor.
        let remaining = max_count.saturating_sub(points.len());
        if remaining > 0 {
            for (slot, hash) in self.immutable.get_historical_points(remaining) {
                if !points.iter().any(|p| p.hash() == Some(&hash)) {
                    points.push(Point::Specific(SlotNo(slot), hash));
                }
            }
        }

        points
    }

    /// The points of the current selection that a ChainSync intersection may
    /// land on: newest first, from the selected tip (offset 0) down to offset
    /// `l = min(k, fragment length)`, where the fragment is the volatile
    /// selected chain anchored at the ImmutableDB tip (or Origin). The last
    /// element is therefore the oldest rollback point — the anchor when the
    /// fragment has at most `k` blocks, otherwise the block `k` back.
    ///
    /// This is the list `ps` of Haskell's `selectPointsSpec`
    /// (`(blockPoint <$> toNewestFirst c) <> [anchorPoint c]`) cut at `l`, the
    /// largest offset `mkOffsets` can produce. Feed it to
    /// [`select_intersection_points`] to get the `MsgFindIntersect` offer.
    ///
    /// Reads at most `k + 1` volatile block metadata entries; no block is
    /// loaded or decoded.
    pub fn intersection_window(&self, k: u64) -> Vec<Point> {
        let max = usize::try_from(k).unwrap_or(usize::MAX).saturating_add(1);
        let (blocks, reached_anchor) = self.volatile.selected_chain_newest_first(max);
        let mut window: Vec<Point> = blocks
            .iter()
            .map(|(hash, slot, _prev)| Point::Specific(SlotNo(*slot), *hash))
            .collect();
        if reached_anchor {
            window.push(self.fragment_anchor(blocks.last().map(|(_, _, prev)| *prev)));
        }
        // `l = min(k, length)`: with more than `k` blocks the walk stopped at
        // `k + 1` blocks, so the window is exactly offsets `0..=k`.
        let l = usize::try_from(k).unwrap_or(usize::MAX);
        window.truncate(l.saturating_add(1));
        window
    }

    /// The last point of [`Self::intersection_window`], without the others: the block
    /// before our last `k`, where Haskell's current chain is anchored
    /// (`getCurrentChain`, `takeVolatileSuffix`). It reads one block's metadata.
    pub fn oldest_rollback_point(&self, k: u64) -> Point {
        let blocks = self.volatile.selected_chain_len();
        match usize::try_from(k) {
            Ok(k) if blocks > k => match self.volatile.selected_chain_nth_back(k) {
                Some((hash, slot, _)) => Point::Specific(SlotNo(slot), hash),
                None => self.fragment_anchor(None),
            },
            _ => {
                let oldest = blocks.checked_sub(1);
                let oldest = oldest.and_then(|i| self.volatile.selected_chain_nth_back(i));
                self.fragment_anchor(oldest.map(|(_, _, prev)| prev))
            }
        }
    }

    /// Anchor of the volatile selected fragment: the point below its oldest
    /// block (`oldest_prev`), or the ImmutableDB tip when the fragment is
    /// empty (Haskell's current chain is anchored at the immutable tip).
    fn fragment_anchor(&self, oldest_prev: Option<Hash32>) -> Point {
        let immutable_or_origin = || {
            self.immutable_tip
                .map(|(slot, hash, _)| Point::Specific(slot, hash))
                .unwrap_or(Point::Origin)
        };
        let Some(prev) = oldest_prev else {
            return immutable_or_origin();
        };
        if prev == Hash32::ZERO {
            return Point::Origin;
        }
        if let Some((slot, hash, _)) = self.immutable_tip {
            if hash == prev {
                return Point::Specific(slot, hash);
            }
        }
        match self.immutable.slot_of(&prev) {
            Ok(Some(slot)) => Point::Specific(SlotNo(slot), prev),
            // The predecessor is in neither store: the oldest known rollback
            // point is the immutable tip. The same if its index cannot be read:
            // the ImmutableDB has noted that failure, which stops the node.
            Ok(None) | Err(_) => immutable_or_origin(),
        }
    }

    // -- The visible chain ----------------------------------------------------

    /// Move the visible chain to `tip`, which the ledger has validated: the one way it goes
    /// forward (`switchTo`, ouroboros-consensus 12.0.1 `ChainDB/Impl/ChainSel.hs`).
    pub fn show_chain_to(&mut self, tip: &Point) -> Shown {
        let immutable_tip = self.immutable_tip.map(|(_, hash, _)| hash);
        let Some(hash) = tip.hash() else {
            return match self.visible_tip() {
                Point::Origin => Shown::NothingToDo,
                Point::Specific(..) => Shown::NotBetter,
            };
        };
        match self.volatile.show_chain_to(hash, immutable_tip.as_ref()) {
            // Below the immutable tip: a step back.
            Shown::NotStored | Shown::DoesNotConnect if self.immutable.has_block(hash) => {
                Shown::NotBetter
            }
            shown => shown,
        }
    }

    /// For tests without a ledger: show the selected chain, as if it had been validated.
    #[doc(hidden)]
    pub fn shown(&mut self) -> &mut Self {
        self.show_chain_to(&self.get_tip().point);
        self
    }

    /// Take the blocks `refused`, which stay stored, and those after them off the visible chain.
    /// Returns the first one if any was on it.
    ///
    /// The storage does not know which blocks are invalid: whoever refuses one names it here.
    pub fn hide_blocks(&mut self, refused: &[Hash32]) -> Option<Hash32> {
        self.volatile
            .hide_blocks(&refused.iter().copied().collect())
    }

    /// The last block of the visible chain.
    pub fn visible_tip(&self) -> Point {
        self.visible_tip_info().point
    }

    /// The last block of the visible chain, with its number (`getCurrentTip`, ouroboros-consensus
    /// 12.0.1 `ChainDB/Impl/Query.hs`).
    pub fn visible_tip_info(&self) -> Tip {
        let last = self.volatile.visible_blocks().next_back();
        let block = last.and_then(|hash| Some((hash, self.volatile.get_block(hash)?)));
        block.map_or_else(
            || self.get_immutable_tip(),
            |(hash, block)| Tip {
                point: Point::Specific(SlotNo(block.slot), *hash),
                block_number: BlockNo(block.block_no),
            },
        )
    }

    /// Slot, hash and number of the last visible block if it is not on the selected chain:
    /// the node was on it before a switch that failed, and may have to go back.
    pub(crate) fn visible_tip_off_selection(&self) -> Option<(SlotNo, BlockHeaderHash, BlockNo)> {
        let tip = self.volatile.visible_tip_off_selection()?;
        let (slot, number) = self.get_volatile_block_meta(&tip)?;
        Some((slot, tip, number))
    }

    /// The first volatile block of the visible chain that is in `hashes`.
    pub fn first_visible_of(&self, hashes: &HashSet<Hash32>) -> Option<Hash32> {
        self.volatile.first_visible_of(hashes)
    }

    /// The visible blocks after the immutable tip, oldest first.
    pub fn visible_volatile_blocks(&self) -> Vec<Hash32> {
        self.volatile.visible_blocks().copied().collect()
    }

    // -- Rollback -----------------------------------------------------------

    /// Take a rollback snapshot. No-op in the new architecture — rollback
    /// is handled by the VolatileDB directly.
    pub fn take_rollback_snapshot(&mut self) {
        // No-op: VolatileDB handles rollback without snapshots
    }

    /// Non-destructive rollback: truncate the selected chain to a given point.
    /// Blocks from the old chain remain in volatile, where they can win again.
    pub fn rollback_to_point(
        &mut self,
        point: &Point,
    ) -> Result<Vec<BlockHeaderHash>, ChainDBError> {
        self.stop.check()?;
        warn!(point = ?point, "ChainDB: rollback (non-destructive)");

        let target_slot = point.slot().map(|s| s.0).unwrap_or(0);
        let target_hash = point.hash().copied();

        if let Some((_, tip_hash, _)) = self.volatile.get_tip() {
            if let Some(th) = target_hash {
                if tip_hash == th {
                    return Ok(vec![]);
                }
            }
        }

        let removed = self
            .volatile
            .rollback_to_point(target_slot, target_hash.as_ref());

        debug!(
            blocks_removed = removed.len(),
            total_volatile = self.volatile.len(),
            "ChainDB: rollback complete (fork blocks retained)"
        );

        Ok(removed)
    }

    /// Return all competing fork tips from the VolatileDB.
    ///
    /// A fork tip is a leaf block (no successors) that is NOT on the currently
    /// selected chain. Chain selection queries these candidates to decide whether
    /// to switch to a longer (or otherwise preferred) fork.
    ///
    /// This is the ChainDB wrapper around `VolatileDB::get_all_fork_tips()`,
    /// which implements the Haskell `maximalCandidates` equivalent.
    ///
    /// Returns `(hash, block_no, slot)` tuples for each competing tip.
    pub fn get_all_fork_tips(&self) -> Vec<(BlockHeaderHash, BlockNo, SlotNo)> {
        self.volatile.get_all_fork_tips()
    }

    /// Switch the selected chain to a new tip.
    ///
    /// Passes the current ImmutableDB tip to VolatileDB so that forks whose
    /// ancestry terminates at the immutable tip can be identified as reachable
    /// via the `AF.Empty anchor` case in Haskell's `isReachable`.
    /// `ledger_can_reach_origin` (#1057) is forwarded as
    /// `VolatileDB::switch_chain`'s `allow_genesis_anchor`: a fork rooted at genesis
    /// is reachable only when the ledger can actually execute the resulting plan,
    /// i.e. when a rollback to Origin is legal (LedgerSeq anchored at Origin, window
    /// coherent). Storage cannot see the ledger, so the caller supplies it.
    ///
    /// `None` as well when nothing may be changed any more (see [`StopCause`]).
    pub fn switch_to_fork(
        &mut self,
        new_tip_hash: &BlockHeaderHash,
        ledger_can_reach_origin: bool,
    ) -> Option<crate::volatile_db::SwitchPlan> {
        self.stop.check().ok()?;
        let immutable_anchor = self
            .immutable_tip
            .map(|(slot, hash, _block_no)| (hash, slot.0));
        self.volatile.switch_chain(
            new_tip_hash,
            immutable_anchor,
            self.security_param_k as u64,
            ledger_can_reach_origin,
        )
    }

    /// Whether the volatile chain ending at `tip_hash` contains a known-invalid
    /// block (see `VolatileDB::candidate_contains_invalid`). Chain selection
    /// uses this to refuse adopting a candidate whose ancestry is poisoned.
    pub fn candidate_contains_invalid(
        &self,
        tip_hash: &BlockHeaderHash,
        invalid: &std::collections::HashSet<BlockHeaderHash>,
    ) -> bool {
        self.volatile.candidate_contains_invalid(tip_hash, invalid)
    }

    /// See [`VolatileDB::valid_prefix_tip`].
    pub fn valid_prefix_tip(
        &self,
        tip_hash: &BlockHeaderHash,
        invalid: &std::collections::HashSet<BlockHeaderHash>,
    ) -> Option<BlockHeaderHash> {
        self.volatile.valid_prefix_tip(tip_hash, invalid)
    }

    /// Whether a garbage collection of the VolatileDB is due.
    pub fn gc_volatile_is_due(&self) -> bool {
        self.volatile.gc_is_due()
    }

    /// Delete the volatile blocks of every fork that the ImmutableDB passed more
    /// than a minute ago (`VolatileDB::collect_garbage`). Returns their number.
    pub fn gc_volatile(&mut self) -> usize {
        if self.stop.check().is_err() {
            return 0;
        }
        if let Some(leios) = &self.leios {
            // A power cut can take final blocks that are not synced, and the next start deletes
            // the final endorser blocks after the last one that is left. The volatile ones are
            // needed again then. So they stay until the blocks are durable.
            if !leios.has_old()
                || self
                    .volatile
                    .sync_flushed("the removal of old endorser blocks")
            {
                // What is left is taken the next time.
                if let Err(e) = leios.collect(MAX_ENDORSER_BLOCKS_DELETED) {
                    warn!("Old endorser blocks could not be deleted: {e}");
                }
            }
        }
        self.volatile.collect_garbage()
    }

    /// Schedule a collection up to `slot`, as a copy to the ImmutableDB does.
    #[doc(hidden)]
    pub fn schedule_gc_for_test(&mut self, slot: SlotNo) {
        self.volatile.schedule_gc(slot.0);
    }

    /// See `VolatileDB::expire_gc_schedule_for_test`.
    #[doc(hidden)]
    pub fn expire_gc_schedule_for_test(&mut self) {
        self.volatile.expire_gc_schedule_for_test();
    }

    // -- Flush / Lifecycle --------------------------------------------------

    /// Remove a single block from the VolatileDB by hash.
    ///
    /// Used by [`crate::background::GcScheduler`] to remove blocks after
    /// their GC delay has elapsed. Hash-exact removal avoids accidentally
    /// deleting EBBs that share a slot with the next epoch's first block.
    pub fn remove_volatile_block(&mut self, hash: &Hash32) {
        self.volatile.remove_block(hash);
    }

    /// Remove blocks from the VolatileDB DURABLY: the WAL is rewritten, so a
    /// reopen does not bring them back. [`Self::remove_volatile_block`] is
    /// memory-only (it suits GC of blocks the WAL will drop on its own).
    ///
    /// Errors when the WAL could not be rewritten: the blocks may come back at the
    /// next open. Memory and the WAL are untouched when the WAL rewrite is
    /// refused because the flushed blocks cannot be made durable in the
    /// ImmutableDB first. A caller that must keep the blocks from being selected
    /// anyway uses [`Self::remove_volatile_block`].
    pub fn remove_volatile_blocks_durable(
        &mut self,
        hashes: &[Hash32],
    ) -> Result<(), ChainDBError> {
        self.stop.check()?;
        self.volatile.remove_blocks_by_hashes(hashes)?;
        Ok(())
    }

    /// Those of `hashes` in the VolatileDB, and every stored block after them.
    pub fn volatile_with_descendants(&self, hashes: &[Hash32]) -> Vec<Hash32> {
        self.volatile.with_stored_descendants(hashes)
    }

    /// Flush finalized blocks from VolatileDB to ImmutableDB.
    ///
    /// Blocks with block_no <= (tip_block_no - k) are considered finalized.
    /// Call this after each batch of blocks is processed.
    ///
    /// Only the block on the selected chain is copied, and only that block is
    /// removed from the VolatileDB (by hash, not by slot). Fork blocks at the
    /// same block_no are never touched.
    pub fn flush_to_immutable(&mut self) -> Result<u64, ChainDBError> {
        self.flush_to_immutable_batch_retain(self.security_param_k as u64, u64::MAX)
    }

    /// The next blocks of the selected chain to copy to the ImmutableDB, oldest
    /// first: at most `max`, and none of the last `retain`.
    ///
    /// Only visible blocks are copied, because a block of the ImmutableDB is final and was
    /// validated: cardano-node copies from `cdbChain` (`copyToImmutableDB`, ouroboros-consensus
    /// 12.0.1 `ChainDB/Impl/Background.hs`). So `retain` counts from the end of the visible
    /// chain, or of the selected one while that is the shorter one. While the two are apart,
    /// only what they share is copied.
    ///
    /// Each one names the one before it as its previous block, and the first
    /// one names the ImmutableDB's tip (over an empty ImmutableDB: genesis). If
    /// the chain does not go on like that, nothing is copied, because the
    /// blocks in between would be missing from the ImmutableDB for good. The
    /// start is found by hash and not by number: a Byron EBB has the number of
    /// the block before it.
    fn next_to_copy(&self, retain: u64, max: u64) -> Result<Vec<BlockToMove>, ChainDBError> {
        let mut last = self.immutable_tip.map(|(_, hash, _)| hash);
        let mut next = Vec::new();
        // How many blocks follow the ImmutableDB's tip, and whether all of them are visible.
        // The others are looked at as well: a hole in the selected chain is always reported.
        let (mut following, mut shared) = (0, true);
        // Block numbers start at 0: with 3 to retain and the tip at number 3, block 0 is due.
        let up_to = |tip: Option<u64>| tip.and_then(|number| number.checked_sub(retain));
        let selected = up_to(self.volatile.get_tip().map(|(_, _, number)| number));
        let Some(selected) = selected else {
            return Ok(next);
        };
        let mut visible = self.volatile.visible_blocks();
        let visible_tip = visible.clone().next_back();
        let visible_tip = visible_tip.and_then(|hash| self.volatile.get_block(hash));
        let visible_up_to = up_to(visible_tip.map(|block| block.block_no));
        for (hash, block) in self.volatile.selected_blocks() {
            if following >= max {
                break;
            }
            let Some(block) = block else {
                return Err(ChainDBError::NotTheNextBlock(format!(
                    "its block {hash} is not in the VolatileDB"
                )));
            };
            if block.block_no > selected {
                break;
            }
            let follows = match &last {
                Some(last) => block.prev_hash == *last,
                None => self.volatile.is_genesis_parent(hash, &block.prev_hash),
            };
            if follows {
                shared &= visible.next() == Some(hash) && Some(block.block_no) <= visible_up_to;
                if shared {
                    next.push((block.slot, *hash, block.block_no, block.cbor.clone()));
                }
                following += 1;
                last = Some(*hash);
                continue;
            }
            // Blocks that are in both stores come first. Verified by reading
            // (#928): an index entry whose bytes are damaged is an error.
            if following == 0 && self.immutable.has_verified_block(hash)? {
                continue;
            }
            return Err(ChainDBError::NotTheNextBlock(format!(
                "block {hash} (number {}, slot {}) follows {}, but the last block before it is {}",
                block.block_no,
                block.slot,
                block.prev_hash,
                last.map_or_else(|| "genesis".to_string(), |last| last.to_string()),
            )));
        }
        Ok(next)
    }

    /// Make the endorser blocks final that `blocks` certify, before these blocks are: a final
    /// block always has its endorser block, whenever the node dies (`copyToImmutableDB`,
    /// ouroboros-consensus 12.0.1 `ChainDB/Impl/Background.hs`).
    fn promote_endorser_blocks(&self, blocks: &[BlockToMove]) -> Result<(), EbStoreError> {
        let Some(leios) = &self.leios else {
            return Ok(());
        };
        let mut certified = Vec::new();
        let mut before: Option<InHeader> = None;
        for (slot, hash, _, cbor) in blocks {
            let block = InHeader::of(cbor)?;
            if block.certifies {
                let announced = match (before, self.immutable_tip) {
                    (Some(before), _) => before.announces,
                    (None, Some((_, tip, _))) => {
                        let read = |e: ChainDBError| EbStoreError::Read(e.to_string());
                        self.announced_by(&tip).map_err(read)?
                    }
                    (None, None) => None,
                };
                certified.push(announced.ok_or_else(|| {
                    EbStoreError::Read(format!(
                        "block {hash} at slot {slot} certifies an endorser block that the \
                         block before it does not announce"
                    ))
                })?);
            }
            before = Some(block);
        }
        if certified.is_empty() {
            return Ok(());
        }
        leios.promote(&certified)
    }

    /// Append selected-chain blocks `(slot, hash, block_no, cbor)`, oldest first,
    /// to the ImmutableDB and drop them from the VolatileDB.
    ///
    /// If an append fails, the blocks before it have still moved: a block is in
    /// one store or the other. Left in both, it would keep the VolatileDB's
    /// selected chain from starting at the ImmutableDB tip, and once the rest of
    /// the chain had moved, a follower would step from it over the blocks in
    /// between.
    fn move_to_immutable(&mut self, blocks: &[BlockToMove]) -> Result<u64, ChainDBError> {
        self.stop.check()?;
        if let Err(e) = self.promote_endorser_blocks(blocks) {
            // The blocks after it could not be copied either. cardano-node dies here too.
            self.stop.set(StopCause::Refused(format!(
                "The next blocks cannot be copied to the ImmutableDB without the endorser \
                 blocks that they certify: {e}"
            )));
            return Err(e.into());
        }
        let mut moved = Vec::with_capacity(blocks.len());
        let mut result = Ok(());
        for (slot, hash, block_no, cbor) in blocks {
            result = self.immutable.append_block(
                *slot,
                *block_no,
                hash,
                cbor,
                is_byron_ebb_envelope(cbor),
            );
            if let Err(e) = &result {
                self.keep_immutable_failure("appended to", e);
                break;
            }
            moved.push(*hash);
            self.immutable_tip = Some((SlotNo(*slot), *hash, BlockNo(*block_no)));
        }
        if !moved.is_empty() {
            if let Some(leios) = &self.leios {
                leios.set_final(SlotNo(blocks[moved.len() - 1].0));
            }
            self.volatile.schedule_gc(blocks[moved.len() - 1].0);
            let last = moved.len() - 1;
            self.volatile.anchor_at(SlotNo(blocks[last].0), moved[last]);
            // Remove only the moved canonical blocks, by hash and not by slot:
            // fork blocks at the same slots must survive until they are
            // garbage-collected.
            //
            // Deferred WAL reclamation (see `remove_flushed_blocks`): the moved
            // blocks are ancestors of the new immutable tip, so leaving their
            // stale WAL entries to be reclaimed by slack-gated compaction is
            // byte-safe — crash recovery prunes them via
            // `prune_unreachable_from` at open time.
            self.volatile.remove_flushed_blocks(&moved);
        }
        let moved = moved.len() as u64;
        match result {
            Ok(()) => Ok(moved),
            Err(e) if moved == 0 => Err(e.into()),
            Err(e) => Err(ChainDBError::PartlyFlushed {
                moved,
                source: Box::new(e.into()),
            }),
        }
    }

    /// A block the ImmutableDB does not take stops the node, whatever the reason:
    /// no later one can be copied either. cardano-node's `copyToImmutableDB` runs
    /// in a linked thread (`ChainDB/Impl/Background.hs`), and `Node/RethrowPolicy.hs`
    /// shuts down for `ImmutableDB.ApiMisuse` as for an `FsError`.
    fn keep_immutable_failure(&self, operation: &'static str, error: &ImmutableDBError) {
        let (kind, os_error) = match error {
            ImmutableDBError::UnreadableChunk(failure) => {
                self.stop.set(StopCause::Unreadable(failure.clone()));
                return;
            }
            ImmutableDBError::NoPlace { .. } | ImmutableDBError::NotNewerThanTip { .. } => {
                self.stop.set(StopCause::Refused(error.to_string()));
                return;
            }
            ImmutableDBError::Io(e) => (e.kind(), e.raw_os_error()),
            _ => (std::io::ErrorKind::Other, None),
        };
        self.stop.set(StopCause::WriteFailed(WriteFailure {
            database: WriteFailure::IMMUTABLE_DB,
            operation,
            path: self.immutable.dir().to_path_buf(),
            reason: error.to_string(),
            kind,
            os_error,
        }));
    }

    /// Flush up to `max_blocks` finalized blocks from VolatileDB to ImmutableDB.
    ///
    /// Returns the number of blocks actually flushed. The caller should loop
    /// until this returns 0 to flush all pending blocks. This batch variant
    /// allows the caller to release the ChainDB write lock between batches,
    /// preventing read starvation for concurrent tasks (e.g. ChainSync server).
    pub fn flush_to_immutable_batch(&mut self, max_blocks: u64) -> Result<u64, ChainDBError> {
        let k = self.security_param_k as u64;
        self.flush_to_immutable_batch_retain(k, max_blocks)
    }

    /// Like [`flush_to_immutable_batch`] but retains `retain_blocks` of the most
    /// recent volatile blocks instead of the protocol security parameter `k`.
    ///
    /// `retain_blocks` MUST be `>= k` so the in-memory volatile window always
    /// covers the full k-block Ouroboros rollback window; values larger than `k`
    /// simply keep extra already-finalised blocks resident.
    pub fn flush_to_immutable_batch_retain(
        &mut self,
        retain_blocks: u64,
        max_blocks: u64,
    ) -> Result<u64, ChainDBError> {
        let to_finalize = self.next_to_copy(retain_blocks, max_blocks)?;
        if to_finalize.is_empty() {
            return Ok(0);
        }

        let count = self.move_to_immutable(&to_finalize)?;

        debug!(
            flushed = count,
            immutable_tip_slot = self.immutable_tip.map(|(s, _, _)| s.0).unwrap_or(0),
            volatile_remaining = self.volatile.len(),
            "ChainDB: flushed batch to immutable"
        );

        Ok(count)
    }

    /// Compact the volatile WAL after flushing blocks to immutable storage.
    ///
    /// Rewrites the volatile WAL to contain only the blocks that remain in
    /// the VolatileDB. The flush path does not rewrite it (it leaves the stale
    /// entries to slack-gated compaction on append), so this reclaims the space
    /// on demand. The ImmutableDB is synced first, so the dropped entries are
    /// durable there.
    ///
    /// This is a no-op when the VolatileDB has no WAL configured.
    pub fn compact_volatile_wal(&mut self) {
        if self.stop.check().is_err() {
            return;
        }
        self.volatile.compact_wal();
    }

    /// Get historical points from older ImmutableDB chunks (canonical blocks).
    ///
    /// Used for fork recovery: when the immutable_tip is contaminated (orphan
    /// fork block), these deeper points from older chunks provide valid
    /// ancestors for ChainSync intersection negotiation.
    pub fn get_immutable_historical_points(&self, max_count: usize) -> Vec<(u64, Hash32)> {
        self.immutable.get_historical_points(max_count)
    }

    /// Persist ImmutableDB to disk (flush active chunk's secondary index) and stamp
    /// the clean marker. Call this on shutdown.
    ///
    /// After a [`StopCause`] that requires recovery nothing is written and there is
    /// no marker, so the next start checks what is on disk, as after a crash. After
    /// one that does not (a full disk, missing permissions) the blocks stored before
    /// it are made durable and vouched for, as in cardano-node. The marker is the
    /// last thing written, so it never vouches for a file whose own write failed.
    pub fn persist(&mut self) -> Result<(), ChainDBError> {
        if self.stop.requires_recovery() {
            // The marker is gone, unless the first try failed.
            self.stop.require_recovery();
            self.stop.check()?;
        }
        debug!("ChainDB: persisting immutable state");
        if let Err(e) = self.immutable.flush() {
            self.keep_immutable_failure("flushed", &e);
            // Nothing says how far it came, and trying again would not either.
            // Stricter than cardano-node, which keeps its marker after every full disk
            // (`Node/Recovery.hs`): the price is one full check at the next start.
            self.stop.require_recovery();
            return Err(e.into());
        }
        debug!("ChainDB: persist complete");
        Ok(())
    }

    /// Trigger compaction. No-op in the new architecture.
    pub fn compact(&mut self) {
        // No-op: ImmutableDB chunk files don't need compaction
    }

    /// Current tip slot.
    pub fn tip_slot(&self) -> SlotNo {
        let vol_slot = self.volatile.get_tip().map(|(s, _, _)| s).unwrap_or(0);
        let imm_slot = self.immutable_tip.map(|(s, _, _)| s.0).unwrap_or(0);
        SlotNo(vol_slot.max(imm_slot))
    }

    /// The slots of one chunk of the ImmutableDB.
    pub fn immutable_chunk_slots(&self) -> u64 {
        self.immutable
            .chunk_slots()
            .unwrap_or_else(|| immutable_chunk_size(self.security_param_k))
    }

    /// Whether this ChainDB has immutable chunk files.
    pub fn has_immutable(&self) -> bool {
        self.immutable.total_blocks() > 0
    }

    /// Why nothing is written to this ChainDB any more, once that is so. The node
    /// must stop. Read without the ChainDB's lock.
    pub fn storage_failure(&self) -> tokio::sync::watch::Receiver<Option<StopCause>> {
        self.immutable.storage_failure()
    }

    /// See [`ImmutableDB::note_unreadable_chunk`].
    pub fn note_unreadable_chunk(
        &self,
        chunk: u64,
        reason: String,
        os_error: Option<i32>,
    ) -> StorageFailure {
        self.immutable
            .note_unreadable_chunk(chunk, reason, os_error)
    }

    /// Get the ImmutableDB directory path.
    pub fn immutable_dir(&self) -> Option<&Path> {
        Some(self.immutable.dir())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn make_hash(n: u8) -> BlockHeaderHash {
        Hash32::from_bytes([n; 32])
    }

    fn build_chain(db: &mut ChainDB, count: u8) {
        for i in 1..=count {
            db.add_block(
                make_hash(i),
                SlotNo(i as u64),
                BlockNo(i as u64),
                make_hash(i - 1),
                format!("block{}", i).into_bytes(),
            )
            .unwrap();
        }
    }

    /// A database for a test that adds more than k blocks and does not ask what survives a power
    /// loss: with a disk sync for each block it takes minutes while others use the disk.
    fn open_for_a_long_chain(dir: &Path) -> ChainDB {
        let mut db = ChainDB::open(dir).unwrap();
        db.set_volatile_wal_sync_per_write(false);
        db
    }

    #[test]
    fn concurrent_open_of_same_db_dir_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let _db1 = ChainDB::open(dir.path()).unwrap();
        // A second open of the same directory while the first is alive must
        // fail fast instead of handing out a second interleaving writer
        // (issue #929).
        let err = match ChainDB::open(dir.path()) {
            Ok(_) => panic!("second open of a locked DB must fail"),
            Err(e) => e,
        };
        let msg = err.to_string();
        assert!(
            msg.contains("locked") && msg.contains(&std::process::id().to_string()),
            "error must name the lock and the holder pid: {msg}"
        );
    }

    #[test]
    fn db_lock_released_on_drop_allows_reopen() {
        let dir = tempfile::tempdir().unwrap();
        {
            let _db = ChainDB::open(dir.path()).unwrap();
        }
        let _db2 = ChainDB::open(dir.path()).expect("reopen after drop must succeed");
    }

    #[test]
    fn test_add_and_get_block() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        let hash = make_hash(1);
        let prev = make_hash(0);

        db.add_block(hash, SlotNo(100), BlockNo(50), prev, b"block data".to_vec())
            .unwrap();

        let result = db.get_block(&hash).unwrap();
        assert_eq!(result.as_deref(), Some(b"block data".as_slice()));
    }

    #[test]
    fn test_tip_tracking() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        assert_eq!(db.get_tip(), Tip::origin());

        db.add_block(
            make_hash(1),
            SlotNo(100),
            BlockNo(50),
            Hash32::ZERO,
            b"data".to_vec(),
        )
        .unwrap();

        let tip = db.get_tip();
        assert_eq!(tip.block_number, BlockNo(50));
        assert_eq!(tip.point.slot(), Some(SlotNo(100)));
    }

    #[test]
    fn test_has_block() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        build_chain(&mut db, 2);

        assert!(db.has_block(&make_hash(1)));
        assert!(db.has_block(&make_hash(2)));
        assert!(!db.has_block(&make_hash(99)));
    }

    #[test]
    fn test_rollback_to_specific_point() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        // Build chain: 0 <- 1 <- 2 <- 3 <- 4 <- 5
        build_chain(&mut db, 5);
        assert_eq!(db.get_tip().block_number, BlockNo(5));

        // Rollback to block 3
        let removed = db
            .rollback_to_point(&Point::Specific(SlotNo(3), make_hash(3)))
            .unwrap();

        assert_eq!(removed.len(), 2); // blocks 5 and 4
        assert!(removed.contains(&make_hash(4)));
        assert!(removed.contains(&make_hash(5)));

        // Non-destructive: blocks 4 and 5 still in store
        assert!(db.has_block(&make_hash(4)));
        assert!(db.has_block(&make_hash(5)));

        // Blocks 1-3 should still exist
        assert!(db.has_block(&make_hash(1)));
        assert!(db.has_block(&make_hash(2)));
        assert!(db.has_block(&make_hash(3)));

        // Tip should be block 3
        assert_eq!(db.get_tip().block_number, BlockNo(3));
    }

    #[test]
    fn test_rollback_to_current_tip() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        build_chain(&mut db, 3);

        let removed = db
            .rollback_to_point(&Point::Specific(SlotNo(3), make_hash(3)))
            .unwrap();
        assert!(removed.is_empty());
        assert_eq!(db.get_tip().block_number, BlockNo(3));
    }

    #[test]
    fn test_rollback_to_origin() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        build_chain(&mut db, 3);

        let removed = db.rollback_to_point(&Point::Origin).unwrap();
        assert_eq!(removed.len(), 3);
    }

    #[test]
    fn test_add_blocks_batch() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        let batch = vec![
            (
                make_hash(1),
                SlotNo(10),
                BlockNo(1),
                make_hash(0),
                b"b1".to_vec(),
            ),
            (
                make_hash(2),
                SlotNo(20),
                BlockNo(2),
                make_hash(1),
                b"b2".to_vec(),
            ),
            (
                make_hash(3),
                SlotNo(30),
                BlockNo(3),
                make_hash(2),
                b"b3".to_vec(),
            ),
        ];

        db.add_blocks_batch(batch).unwrap();

        assert!(db.has_block(&make_hash(1)));
        assert!(db.has_block(&make_hash(2)));
        assert!(db.has_block(&make_hash(3)));
        assert_eq!(db.get_tip().block_number, BlockNo(3));
    }

    #[test]
    fn test_add_blocks_batch_skips_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        db.add_block(
            make_hash(1),
            SlotNo(10),
            BlockNo(1),
            make_hash(0),
            b"b1".to_vec(),
        )
        .unwrap();

        // Batch includes the duplicate and a new block
        let batch = vec![
            (
                make_hash(1),
                SlotNo(10),
                BlockNo(1),
                make_hash(0),
                b"b1_dup".to_vec(),
            ),
            (
                make_hash(2),
                SlotNo(20),
                BlockNo(2),
                make_hash(1),
                b"b2".to_vec(),
            ),
        ];

        db.add_blocks_batch(batch).unwrap();

        // Original data unchanged
        assert_eq!(
            db.get_block(&make_hash(1)).unwrap().as_deref(),
            Some(b"b1".as_slice())
        );
        assert!(db.has_block(&make_hash(2)));
    }

    #[test]
    fn test_get_blocks_in_slot_range() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        build_chain(&mut db, 5);

        let blocks = db.get_blocks_in_slot_range(SlotNo(2), SlotNo(4)).unwrap();
        assert_eq!(blocks.len(), 3);
    }

    /// The count along a chain does not care which chain is selected, nor which of
    /// its blocks are immutable. It says when the store begins too late.
    #[test]
    fn blocks_are_counted_back_along_a_chain() {
        let k = DEFAULT_SECURITY_PARAM_K as u64;
        let hash = |i: u64, fork: u8| {
            let mut bytes = [0u8; 32];
            bytes[0..8].copy_from_slice(&i.to_be_bytes());
            bytes[31] = fork;
            Hash32::from_bytes(bytes)
        };
        let count = |db: &ChainDB, tip, from| {
            let c = db.count_blocks_back_from(&tip, from).unwrap()?;
            Some((c.blocks, c.complete))
        };
        for immutable in [0, 10] {
            let dir = tempfile::tempdir().unwrap();
            let mut db = open_for_a_long_chain(dir.path());
            // Blocks 1..=k + 10 at slots 10, 20, ...; the first names a block we do
            // not have. A fork leaves at block k + 5 and has 3 blocks of its own.
            let first: Vec<_> = (1..=immutable).map(|i| (i, hash(i, 0))).collect();
            let batch: Vec<_> = first
                .iter()
                .map(|(i, h)| (SlotNo(i * 10), h, BlockNo(*i), b"block".as_slice(), false))
                .collect();
            db.put_blocks_batch(&batch).unwrap();
            let mut add = |i: u64, fork: u8, slot: u64, parent: Hash32| {
                let body = format!("block{i}/{fork}").into_bytes();
                db.add_block(hash(i, fork), SlotNo(slot), BlockNo(i), parent, body)
                    .unwrap();
            };
            for i in (immutable + 1)..=(k + 10) {
                let parent = if i == 1 { hash(0, 9) } else { hash(i - 1, 0) };
                add(i, 0, i * 10, parent);
            }
            for i in (k + 6)..=(k + 8) {
                let parent = hash(i - 1, u8::from(i > k + 6));
                add(i, 1, i * 10 + 5, parent);
            }
            let tip = hash(k + 10, 0);
            // From slot 50: blocks 5..=k + 10. A deadline on a block counts it.
            assert_eq!(count(&db, tip, 50), Some((k + 6, true)), "{immutable}");
            assert_eq!(count(&db, tip, 51), Some((k + 5, true)), "{immutable}");
            // Inside the volatile part, and after the tip.
            assert_eq!(count(&db, tip, (k + 1) * 10), Some((10, true)));
            assert_eq!(count(&db, tip, (k + 11) * 10), Some((0, true)));
            // The chain of the fork: its 3 blocks, and k + 1 before them.
            assert_eq!(count(&db, hash(k + 8, 1), 50), Some((k + 4, true)));
            // The store has nothing before the slot: a lower bound.
            assert_eq!(count(&db, tip, 10), Some((k + 10, false)), "{immutable}");
            assert_eq!(count(&db, hash(1, 7), 50), None);
            // A block that is in the immutable part itself, or not.
            assert_eq!(count(&db, hash(8, 0), 50), Some((4, true)), "{immutable}");
        }
    }

    /// The count spans the immutable/volatile split: from a slot inside the immutable part it
    /// adds both halves, from one inside the volatile window only the volatile blocks.
    #[test]
    fn test_count_selected_blocks_in_slot_range_spans_the_flush_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = open_for_a_long_chain(dir.path());
        let k = DEFAULT_SECURITY_PARAM_K as u64;
        for i in 1..=(k + 10) {
            let mut hash_bytes = [0u8; 32];
            hash_bytes[0..8].copy_from_slice(&i.to_be_bytes());
            let mut prev_bytes = [0u8; 32];
            prev_bytes[0..8].copy_from_slice(&(i - 1).to_be_bytes());
            db.add_block(
                Hash32::from_bytes(hash_bytes),
                SlotNo(i * 10),
                BlockNo(i),
                Hash32::from_bytes(prev_bytes),
                format!("block{i}").into_bytes(),
            )
            .unwrap();
        }
        assert_eq!(db.shown().flush_to_immutable().unwrap(), 10);

        let end = (k + 10) * 10;
        // Everything, then from inside the immutable part (block 5 onwards: 5..=k+10).
        assert_eq!(
            db.count_selected_blocks_in_slot_range(0, end).unwrap(),
            (k + 10) as usize
        );
        assert_eq!(
            db.count_selected_blocks_in_slot_range(50, end).unwrap(),
            (k + 6) as usize
        );
        // From the first volatile block (slot 110) and from inside the volatile window.
        assert_eq!(
            db.count_selected_blocks_in_slot_range(110, end).unwrap(),
            k as usize
        );
        assert_eq!(
            db.count_selected_blocks_in_slot_range(end - 90, end)
                .unwrap(),
            10
        );
        // An upper bound below the tip drops the newer blocks.
        assert_eq!(db.count_selected_blocks_in_slot_range(50, 200).unwrap(), 16);
        assert_eq!(
            db.count_selected_blocks_in_slot_range(end + 1, end + 100)
                .unwrap(),
            0
        );
    }

    #[test]
    fn test_get_next_block_after_slot() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        build_chain(&mut db, 3);

        let result = db.get_next_block_after_slot(SlotNo(0)).unwrap();
        assert!(result.is_some());
        let (slot, _, _) = result.unwrap();
        assert_eq!(slot, SlotNo(1));

        let result = db.get_next_block_after_slot(SlotNo(1)).unwrap();
        assert_eq!(result.unwrap().0, SlotNo(2));

        let result = db.get_next_block_after_slot(SlotNo(3)).unwrap();
        assert!(result.is_none());
    }

    /// The successor of the origin is the first block of the chain, also when it is in
    /// slot 0: a main block, or a Byron EBB and then the main block in the EBB's slot.
    /// The same from the VolatileDB, across the seam and from the ImmutableDB.
    #[test]
    fn the_origin_is_followed_by_the_first_block_whatever_its_slot() {
        let ebb = |hash| (hash, 0, 0, vec![0x82, 0x00, 0x83]);
        let main = |hash, slot, no| (hash, slot, no, format!("block{hash}").into_bytes());
        for (what, blocks) in [
            ("in slot 0", vec![main(1, 0, 0), main(2, 1, 1)]),
            (
                "an EBB and a main block in slot 0",
                vec![ebb(1), main(2, 0, 1), main(3, 1, 2)],
            ),
            ("in a later slot", vec![main(1, 7, 0), main(2, 9, 1)]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let config = ImmutableConfig::default();
            let mut db = ChainDB::open_with_config(dir.path(), &config, 10).unwrap();
            for (hash, slot, no, cbor) in &blocks {
                let (hash, prev) = (make_hash(*hash), make_hash(hash - 1));
                db.add_block(hash, SlotNo(*slot), BlockNo(*no), prev, cbor.clone())
                    .unwrap();
            }
            let expected: Vec<_> = blocks
                .iter()
                .map(|b| (SlotNo(b.1), make_hash(b.0)))
                .collect();

            for immutable in 0..=blocks.len() {
                if immutable > 0 {
                    let copied = db.shown().flush_to_immutable_batch_retain(0, 1).unwrap();
                    assert_eq!(copied, 1, "{what}");
                }
                let mut cursor = (SlotNo(0), Hash32::ZERO);
                let mut walked = Vec::new();
                while let Some((slot, hash, _)) =
                    db.get_next_block_after_point(cursor.0, &cursor.1).unwrap()
                {
                    cursor = (slot, hash);
                    walked.push(cursor);
                }
                assert_eq!(walked, expected, "{what}, {immutable} immutable");
            }
        }
    }

    /// The order is the chain's, not that in which the blocks came: a main block stored
    /// before the EBB in its slot is still the second.
    #[test]
    fn the_first_block_is_the_ebb_though_the_main_block_was_stored_first() {
        let dir = tempfile::tempdir().unwrap();
        let config = ImmutableConfig::default();
        let (ebb, main) = (make_hash(1), make_hash(2));
        {
            let mut db = ChainDB::open_with_config(dir.path(), &config, 10).unwrap();
            db.add_block(main, SlotNo(0), BlockNo(1), ebb, b"main".to_vec())
                .unwrap();
            db.add_block(ebb, SlotNo(0), BlockNo(0), Hash32::ZERO, b"ebb".to_vec())
                .unwrap();
            db.persist().unwrap();
        }
        let db = ChainDB::open_with_config(dir.path(), &config, 10).unwrap();
        assert_eq!(db.get_tip_info().map(|t| t.1), Some(main), "control");

        let first = db.get_next_block_after_point(SlotNo(0), &Hash32::ZERO);
        assert_eq!(first.unwrap().map(|b| b.1), Some(ebb));
        let second = db.get_next_block_after_point(SlotNo(0), &ebb);
        assert_eq!(second.unwrap().map(|b| b.1), Some(main));
    }

    #[test]
    fn test_volatile_to_immutable_flush() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = open_for_a_long_chain(dir.path());

        // Add k+10 blocks (enough to finalize 10)
        let total = (DEFAULT_SECURITY_PARAM_K + 10) as u8;
        // We can't use u8 for >255, so use a loop with u64
        for i in 1..=(DEFAULT_SECURITY_PARAM_K as u64 + 10) {
            let mut hash_bytes = [0u8; 32];
            hash_bytes[0..8].copy_from_slice(&i.to_be_bytes());
            let hash = Hash32::from_bytes(hash_bytes);
            let mut prev_bytes = [0u8; 32];
            prev_bytes[0..8].copy_from_slice(&(i - 1).to_be_bytes());
            let prev = Hash32::from_bytes(prev_bytes);

            db.add_block(
                hash,
                SlotNo(i * 10),
                BlockNo(i),
                prev,
                format!("block{i}").into_bytes(),
            )
            .unwrap();
        }

        let _ = total; // suppress unused warning

        // Flush finalized blocks
        let flushed = db.shown().flush_to_immutable().unwrap();
        assert_eq!(flushed, 10);

        // Verify immutable blocks are still readable
        let mut hash_bytes = [0u8; 32];
        hash_bytes[0..8].copy_from_slice(&1u64.to_be_bytes());
        let first_hash = Hash32::from_bytes(hash_bytes);
        assert!(db.has_block(&first_hash));

        // Volatile should have k blocks remaining
        assert_eq!(db.volatile.len(), DEFAULT_SECURITY_PARAM_K);
    }

    /// #908 (server side): a ChainSync client's `MsgFindIntersect` must resolve
    /// against the WHOLE canonical chain, not just the volatile window plus the
    /// single immutable tip.
    ///
    /// `find_chain_ancestor` — which `handle_find_intersect` used to call —
    /// answers `None` for every immutable block below the immutable tip, so the
    /// server replied `MsgIntersectNotFound` to exactly the deep anchors dugite's
    /// own client offered then (`get_immutable_historical_points`). A peer could only
    /// intersect on our live tip block; anything else churned it into a
    /// reconnect loop. `canonical_point_slot` resolves them.
    #[test]
    fn canonical_point_slot_resolves_deep_immutable_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = open_for_a_long_chain(dir.path());

        let h = |i: u64| {
            let mut b = [0u8; 32];
            b[0..8].copy_from_slice(&i.to_be_bytes());
            Hash32::from_bytes(b)
        };

        let total = DEFAULT_SECURITY_PARAM_K as u64 + 10;
        for i in 1..=total {
            db.add_block(
                h(i),
                SlotNo(i * 10),
                BlockNo(i),
                h(i - 1),
                format!("block{i}").into_bytes(),
            )
            .unwrap();
        }
        assert_eq!(db.shown().flush_to_immutable().unwrap(), 10);

        // Blocks 1..=10 are now immutable; 10 is the immutable tip.
        let immutable_tip_block_no = 10u64;

        // The immutable TIP resolved before this fix too.
        assert_eq!(
            db.canonical_point_slot(&h(immutable_tip_block_no)).unwrap(),
            Some(SlotNo(immutable_tip_block_no * 10)),
        );

        // THE BUG: every immutable block BELOW the tip resolved to None.
        for i in 1..immutable_tip_block_no {
            assert_eq!(
                db.find_chain_ancestor(&h(i)),
                None,
                "precondition: find_chain_ancestor cannot resolve deep immutable \
                 blocks — that is why it was the wrong lookup for intersections"
            );
            assert_eq!(
                db.canonical_point_slot(&h(i)).unwrap(),
                Some(SlotNo(i * 10)),
                "a deep immutable block IS canonical and must yield its slot"
            );
        }

        // Volatile-window blocks resolve as before.
        assert_eq!(
            db.canonical_point_slot(&h(total)).unwrap(),
            Some(SlotNo(total * 10))
        );
        assert_eq!(
            db.canonical_point_slot(&h(immutable_tip_block_no + 1))
                .unwrap(),
            Some(SlotNo((immutable_tip_block_no + 1) * 10)),
        );

        // An unknown hash is still not canonical — the slot-poisoning guard in
        // `handle_find_intersect` keeps its teeth.
        assert_eq!(db.canonical_point_slot(&make_hash(0xEE)).unwrap(), None);
    }

    /// Verify that a custom security parameter k is respected by flush_to_immutable.
    ///
    /// Uses a small k=10 so that adding 20 blocks should flush exactly 10.
    #[test]
    fn test_custom_security_param_k() {
        let dir = tempfile::tempdir().unwrap();
        let custom_k: usize = 10;
        let mut db = ChainDB::open_with_config(
            dir.path(),
            &crate::config::ImmutableConfig::default(),
            custom_k,
        )
        .unwrap();

        assert_eq!(db.security_param_k(), custom_k);

        // Add 20 blocks (k + 10)
        for i in 1..=20u64 {
            let mut hash_bytes = [0u8; 32];
            hash_bytes[0..8].copy_from_slice(&i.to_be_bytes());
            let hash = Hash32::from_bytes(hash_bytes);
            let mut prev_bytes = [0u8; 32];
            prev_bytes[0..8].copy_from_slice(&(i - 1).to_be_bytes());
            let prev = Hash32::from_bytes(prev_bytes);
            db.add_block(hash, SlotNo(i * 10), BlockNo(i), prev, vec![0x80])
                .unwrap();
        }

        // Flush — should finalize 10 blocks (20 - k)
        let flushed = db.shown().flush_to_immutable().unwrap();
        assert_eq!(flushed, 10);

        // Volatile should retain exactly k blocks
        assert_eq!(db.volatile.len(), custom_k);
    }

    /// A Byron EBB shares its `block_no` with the predecessor main block
    /// (EBBs do not increment the chain difficulty).  When a flush batch ends
    /// exactly at the predecessor, the next batch must NOT skip the EBB with the
    /// number of the last flushed block.  This is the exact mechanism that
    /// dropped the mainnet EBBs for epochs 112/135/145 (1-in-50 chance per
    /// boundary with FLUSH_BATCH_SIZE=50).
    #[test]
    fn test_flush_batch_boundary_does_not_drop_same_block_no_ebb() {
        let dir = tempfile::tempdir().unwrap();
        let mut db =
            ChainDB::open_with_config(dir.path(), &crate::config::ImmutableConfig::default(), 2)
                .unwrap();

        // Chain: main blocks 1..=5 (block_no == slot), then the EBB at the
        // epoch boundary sharing block_no 5 with its predecessor and slot 6
        // with its successor, then main blocks 6..=11.
        for i in 1..=5u64 {
            db.add_block(
                make_hash(i as u8),
                SlotNo(i),
                BlockNo(i),
                make_hash(i as u8 - 1),
                format!("block{i}").into_bytes(),
            )
            .unwrap();
        }
        let ebb_hash = make_hash(0x66);
        // Realistic EBB envelope prefix: [0, ebb] = 0x82 0x00 ...
        db.add_block(
            ebb_hash,
            SlotNo(6),
            BlockNo(5),
            make_hash(5),
            vec![0x82, 0x00, 0x83],
        )
        .unwrap();
        db.add_block(
            make_hash(6),
            SlotNo(6),
            BlockNo(6),
            ebb_hash,
            b"block6".to_vec(),
        )
        .unwrap();
        for i in 7..=11u64 {
            db.add_block(
                make_hash(i as u8),
                SlotNo(i),
                BlockNo(i),
                make_hash(i as u8 - 1),
                format!("block{i}").into_bytes(),
            )
            .unwrap();
        }

        // First batch of 5 collects exactly block_no 1..=5 (hashes 1..5) and
        // ends at the EBB's predecessor.
        let flushed = db.shown().flush_to_immutable_batch(5).unwrap();
        assert_eq!(flushed, 5);
        assert!(db.immutable.has_block(&make_hash(5)));

        // Second batch starts at block_no 6 — the EBB (block_no 5) must
        // still be flushed, in chain order (before the slot-6 main block).
        let flushed = db.shown().flush_to_immutable_batch(5).unwrap();
        assert!(flushed >= 2, "second flush batch flushed {flushed} blocks");
        assert!(
            db.immutable.has_block(&ebb_hash),
            "EBB sharing block_no with flushed predecessor was dropped by flush"
        );
        assert!(db.immutable.has_block(&make_hash(6)));
    }

    /// The genesis EBB has block_no 0 (chain difficulty 0). A walk that started
    /// at block number 1 on a fresh DB skipped it deterministically —
    /// mainnet chunk 00000 starts at the first main block with the genesis
    /// EBB missing.
    #[test]
    fn test_flush_includes_genesis_ebb_at_block_no_zero() {
        let dir = tempfile::tempdir().unwrap();
        // The EBB's parent is the Byron genesis hash.
        let mut db = ChainDB::open_with_genesis_parents(
            dir.path(),
            &crate::config::ImmutableConfig::default(),
            2,
            immutable_chunk_size(2),
            &[make_hash(0xAA)],
            shelley_body_check,
        )
        .unwrap();

        // Genesis EBB: block_no 0 at slot 0, then main blocks 1..=8
        // (the first main block shares slot 0 with the EBB on mainnet).
        let ebb_hash = make_hash(0xEE);
        db.add_block(
            ebb_hash,
            SlotNo(0),
            BlockNo(0),
            make_hash(0xAA),
            vec![0x82, 0x00, 0x83],
        )
        .unwrap();
        db.add_block(
            make_hash(1),
            SlotNo(0),
            BlockNo(1),
            ebb_hash,
            b"block1".to_vec(),
        )
        .unwrap();
        for i in 2..=8u64 {
            db.add_block(
                make_hash(i as u8),
                SlotNo(i - 1),
                BlockNo(i),
                make_hash(i as u8 - 1),
                format!("block{i}").into_bytes(),
            )
            .unwrap();
        }

        let flushed = db.shown().flush_to_immutable().unwrap();
        assert!(flushed >= 2, "flush flushed {flushed} blocks");
        assert!(
            db.immutable.has_block(&ebb_hash),
            "genesis EBB at block_no 0 was dropped by flush"
        );
        assert!(db.immutable.has_block(&make_hash(1)));
        // Chain order: the EBB must be the first block in the immutable
        // chunk — at-or-after slot 0 returns it before the slot-0 main block.
        let (slot, hash, _) = db
            .immutable
            .get_block_at_or_after_slot(0)
            .unwrap()
            .expect("immutable must contain the genesis EBB");
        assert_eq!(slot, 0);
        assert_eq!(
            hash, ebb_hash,
            "genesis EBB must precede the slot-0 main block"
        );
    }

    /// The DB marker is cardano-node's exact bytes, and a foreign one is
    /// refused rather than relabelled.
    #[test]
    fn db_marker_matches_cardano_nodes_and_refuses_a_foreign_network() {
        let dir = tempfile::tempdir().unwrap();

        write_db_marker(dir.path(), 764_824_073).unwrap();
        let written = std::fs::read(dir.path().join("protocolMagicId")).unwrap();
        // `DbMarker` writes the decimal magic with NO trailing newline; a real
        // cardano-node mainnet database holds exactly these 9 bytes.
        assert_eq!(written, b"764824073");

        // Idempotent for the same network.
        write_db_marker(dir.path(), 764_824_073).unwrap();

        // Relabelling one chain's database as another's is refused.
        let err = write_db_marker(dir.path(), 1).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("764824073") && msg.contains('1'),
            "the error must name both networks, got: {msg}"
        );
        assert_eq!(
            std::fs::read(dir.path().join("protocolMagicId")).unwrap(),
            b"764824073",
            "the existing marker must be left alone"
        );
    }

    /// The marker appears whole or not at all, so a stop while it is written, or a
    /// failure, does not leave an empty one, which would refuse every later start.
    #[test]
    fn a_marker_is_not_there_until_it_is_whole() {
        let dir = tempfile::tempdir().unwrap();
        let unfinished = dir.path().join("protocolMagicId.tmp");
        // What a stop left behind does not count as a marker, and is written over.
        std::fs::write(&unfinished, "76482").unwrap();
        assert!(!check_db_marker(dir.path(), 1).unwrap());
        write_db_marker(dir.path(), 1).unwrap();
        assert!(!unfinished.exists());
        assert_eq!(std::fs::read(dir.path().join(DB_MARKER)).unwrap(), b"1");

        // The write fails before the rename: there is no marker.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("protocolMagicId.tmp")).unwrap();
        write_db_marker(dir.path(), 1).unwrap_err();
        assert!(!dir.path().join(DB_MARKER).exists());
    }

    /// Reading the marker writes nothing. One that cannot be read, or holds no
    /// network magic, is not taken for a missing one, and is not written over.
    #[test]
    fn a_marker_that_says_nothing_is_refused_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join(DB_MARKER);
        assert!(!check_db_marker(dir.path(), 1).unwrap());
        assert!(!marker.exists(), "a check must not write the marker");

        for held in [&b""[..], b"mainnet", b"-1", b"4294967296", b"\xff\xfe"] {
            std::fs::write(&marker, held).unwrap();
            read_db_marker(dir.path()).unwrap_err();
            let error = check_db_marker(dir.path(), 77).unwrap_err().to_string();
            assert!(
                error.contains(&marker.display().to_string()) && error.contains("77"),
                "names the file and what is expected: {error}"
            );
            write_db_marker(dir.path(), 77).unwrap_err();
            assert_eq!(std::fs::read(&marker).unwrap(), held);
        }
        // Whitespace around the number is allowed, as in Haskell's `readMaybe`.
        std::fs::write(&marker, "77\n").unwrap();
        assert!(check_db_marker(dir.path(), 77).unwrap());

        // A directory in place of the file: the read fails for every user.
        std::fs::remove_file(&marker).unwrap();
        std::fs::create_dir(&marker).unwrap();
        check_db_marker(dir.path(), 1).unwrap_err();
        write_db_marker(dir.path(), 1).unwrap_err();
        assert!(marker.is_dir());
    }

    /// Point-aware successor lookup across the volatile/immutable seam:
    /// when the immutable tip is an EBB, its same-slot main-block successor
    /// still lives in the VolatileDB and must be returned.
    ///
    /// The EBB sits at slot 20 rather than at an arbitrary slot: with k = 2 the
    /// chunk size is `10 * k` = 20, so slot 20 is the first slot of epoch 1 and
    /// the boundary block for that epoch. An EBB placed anywhere else is not
    /// representable — the on-disk `blockOrEBB` union stores its EPOCH, so the
    /// slot is recovered as `epoch * chunk_size` and an off-boundary EBB cannot
    /// survive the round trip in cardano-node either (#1081).
    #[test]
    fn test_get_next_block_after_point_across_immutable_volatile_seam() {
        let dir = tempfile::tempdir().unwrap();
        let mut db =
            ChainDB::open_with_config(dir.path(), &crate::config::ImmutableConfig::default(), 2)
                .unwrap();

        for i in 1..=5u64 {
            db.add_block(
                make_hash(i as u8),
                SlotNo(i),
                BlockNo(i),
                make_hash(i as u8 - 1),
                format!("block{i}").into_bytes(),
            )
            .unwrap();
        }
        let ebb_hash = make_hash(0x66);
        db.add_block(
            ebb_hash,
            SlotNo(20),
            BlockNo(5),
            make_hash(5),
            vec![0x82, 0x00, 0x83],
        )
        .unwrap();
        db.add_block(
            make_hash(6),
            SlotNo(20),
            BlockNo(6),
            ebb_hash,
            b"block6".to_vec(),
        )
        .unwrap();
        for i in 7..=11u64 {
            db.add_block(
                make_hash(i as u8),
                SlotNo(i + 14),
                BlockNo(i),
                make_hash(i as u8 - 1),
                format!("block{i}").into_bytes(),
            )
            .unwrap();
        }

        // Flush 1..=5, then exactly the EBB, leaving the slot-20 main block
        // in the VolatileDB: the immutable tip is now the EBB at slot 20.
        assert_eq!(db.shown().flush_to_immutable_batch(5).unwrap(), 5);
        assert_eq!(db.shown().flush_to_immutable_batch(1).unwrap(), 1);
        assert!(db.immutable.has_block(&ebb_hash));
        assert!(!db.immutable.has_block(&make_hash(6)));

        // Immutable-interior step: pred -> EBB. The EBB opens chunk 1, so this
        // also steps across a chunk boundary.
        let (s, hash, _) = db
            .get_next_block_after_point(SlotNo(5), &make_hash(5))
            .unwrap()
            .expect("EBB after block 5");
        assert_eq!((s, hash), (SlotNo(20), ebb_hash));

        // Seam step: EBB (immutable tip) -> same-slot main block (volatile).
        let (s, hash, cbor) = db
            .get_next_block_after_point(SlotNo(20), &ebb_hash)
            .unwrap()
            .expect("same-slot main block after EBB across the seam");
        assert_eq!((s, hash), (SlotNo(20), make_hash(6)));
        assert_eq!(cbor, b"block6");

        // Volatile-interior step: main block -> next volatile block.
        let (s, hash, _) = db
            .get_next_block_after_point(SlotNo(20), &make_hash(6))
            .unwrap()
            .expect("block 7 after slot-20 main block");
        assert_eq!((s, hash), (SlotNo(21), make_hash(7)));

        // Unknown cursor falls back to the slot-based merge.
        let (s, _, _) = db
            .get_next_block_after_point(SlotNo(20), &make_hash(0x99))
            .unwrap()
            .expect("slot-based fallback");
        assert_eq!(s, SlotNo(21));
    }

    #[test]
    fn no_flush_moves_a_block_that_is_not_k_deep() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        // Add 20 blocks (well under k, so flush_to_immutable wouldn't move them)
        for i in 1..=20u64 {
            let mut hash_bytes = [0u8; 32];
            hash_bytes[0..8].copy_from_slice(&i.to_be_bytes());
            let hash = Hash32::from_bytes(hash_bytes);
            let mut prev_bytes = [0u8; 32];
            prev_bytes[0..8].copy_from_slice(&(i - 1).to_be_bytes());
            let prev = Hash32::from_bytes(prev_bytes);
            db.add_block(
                hash,
                SlotNo(i * 10),
                BlockNo(i),
                prev,
                format!("block{i}").into_bytes(),
            )
            .unwrap();
        }

        // Normal flush should move nothing (tip < k)
        assert_eq!(db.shown().flush_to_immutable().unwrap(), 0);
        assert_eq!(db.volatile.len(), 20);

        // A batch, as the running node and its shutdown copy them, moves nothing either.
        let flushed = db.shown().flush_to_immutable_batch(50).unwrap();
        assert_eq!(flushed, 0);
        assert_eq!(db.volatile.len(), 20);

        // All blocks should still be readable (from volatile, not immutable)
        for i in 1..=20u64 {
            let mut hash_bytes = [0u8; 32];
            hash_bytes[0..8].copy_from_slice(&i.to_be_bytes());
            let hash = Hash32::from_bytes(hash_bytes);
            assert!(db.has_block(&hash));
        }

        // Tip should reflect the last block
        assert_eq!(db.tip_slot(), SlotNo(200));

        // Persist and re-open — blocks should survive. Drop the first handle
        // before reopening: the #929 directory lock refuses concurrent opens.
        db.persist().unwrap();
        drop(db);
        let db2 = ChainDB::open(dir.path()).unwrap();
        assert_eq!(db2.tip_slot(), SlotNo(200));
        let mut hash_bytes = [0u8; 32];
        hash_bytes[0..8].copy_from_slice(&1u64.to_be_bytes());
        assert!(db2.has_block(&Hash32::from_bytes(hash_bytes)));
    }

    #[test]
    fn test_rollback_only_affects_volatile() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = open_for_a_long_chain(dir.path());

        // Add blocks and flush some to immutable
        for i in 1..=(DEFAULT_SECURITY_PARAM_K as u64 + 5) {
            let mut hash_bytes = [0u8; 32];
            hash_bytes[0..8].copy_from_slice(&i.to_be_bytes());
            let hash = Hash32::from_bytes(hash_bytes);
            let mut prev_bytes = [0u8; 32];
            prev_bytes[0..8].copy_from_slice(&(i - 1).to_be_bytes());
            let prev = Hash32::from_bytes(prev_bytes);

            db.add_block(
                hash,
                SlotNo(i * 10),
                BlockNo(i),
                prev,
                format!("block{i}").into_bytes(),
            )
            .unwrap();
        }

        db.shown().flush_to_immutable().unwrap();

        // Immutable blocks should survive rollback
        let imm_block_no = 3u64;
        let mut hash_bytes = [0u8; 32];
        hash_bytes[0..8].copy_from_slice(&imm_block_no.to_be_bytes());
        let imm_hash = Hash32::from_bytes(hash_bytes);

        // Rollback all volatile blocks
        db.rollback_to_point(&Point::Origin).unwrap();

        // Immutable blocks should still be accessible
        assert!(db.immutable.has_block(&imm_hash));
    }

    /// The last indexed block and the ImmutableDB tip are the same block in
    /// every database this code can make, so the test has to part them. The
    /// answer must then be an error, not the oldest volatile block.
    #[test]
    fn the_last_indexed_block_leads_to_the_volatile_chain_only_if_it_is_the_tip() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), 5).unwrap();
        build_chain(&mut db, 12);
        assert!(db.shown().flush_to_immutable().unwrap() > 0);
        let (slot, hash, _) = db.immutable_tip.unwrap();
        let next = db.get_next_block_after_point(slot, &hash).unwrap();
        assert!(next.is_some_and(|n| n.0 > slot), "control: the seam");
        db.immutable.set_tip_hash_for_test(make_hash(99));
        let err = db.get_next_block_after_point(slot, &hash).unwrap_err();
        assert!(
            matches!(err, ChainDBError::NotTheImmutableTip { .. }),
            "{err}"
        );
        assert!(err.storage_failure().is_none());
    }

    #[test]
    fn test_get_block_searches_both_stores() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        // Put a block directly into immutable via bulk import
        let imm_hash = make_hash(1);
        db.put_blocks_batch(&[(SlotNo(10), &imm_hash, BlockNo(1), b"immutable_block", false)])
            .unwrap();

        // Put a block in volatile
        let vol_hash = make_hash(2);
        db.add_block(
            vol_hash,
            SlotNo(20),
            BlockNo(2),
            imm_hash,
            b"volatile_block".to_vec(),
        )
        .unwrap();

        // Both should be found
        assert_eq!(
            db.get_block(&imm_hash).unwrap().as_deref(),
            Some(b"immutable_block".as_slice())
        );
        assert_eq!(
            db.get_block(&vol_hash).unwrap().as_deref(),
            Some(b"volatile_block".as_slice())
        );
    }

    #[test]
    fn test_restart_recovery() {
        let dir = tempfile::tempdir().unwrap();

        // Add blocks, flush to immutable, persist
        {
            let mut db = ChainDB::open(dir.path()).unwrap();
            let hash = make_hash(1);
            db.put_blocks_batch(&[(SlotNo(100), &hash, BlockNo(1), b"block1", false)])
                .unwrap();
            db.persist().unwrap();
        }

        // Re-open: immutable blocks should be preserved, volatile is empty
        let db = ChainDB::open(dir.path()).unwrap();
        assert!(db.has_block(&make_hash(1)));
        assert_eq!(db.volatile.len(), 0);
        assert_eq!(db.tip_slot(), SlotNo(100));
    }

    #[test]
    fn test_slot_collision_returns_correct_block() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        let hash_a = make_hash(1);
        let hash_b = make_hash(2);
        let same_slot = SlotNo(100);

        db.add_block(
            hash_a,
            same_slot,
            BlockNo(50),
            Hash32::ZERO,
            b"block_A".to_vec(),
        )
        .unwrap();
        db.add_block(
            hash_b,
            same_slot,
            BlockNo(51),
            Hash32::ZERO,
            b"block_B".to_vec(),
        )
        .unwrap();

        let a_data = db.get_block(&hash_a).unwrap().unwrap();
        assert_eq!(a_data, b"block_A");

        let b_data = db.get_block(&hash_b).unwrap().unwrap();
        assert_eq!(b_data, b"block_B");
    }

    #[test]
    fn test_put_blocks_batch() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        let hash1 = make_hash(1);
        let hash2 = make_hash(2);

        let blocks = vec![
            (
                SlotNo(100),
                &hash1,
                BlockNo(10),
                b"block1".as_slice(),
                false,
            ),
            (
                SlotNo(200),
                &hash2,
                BlockNo(20),
                b"block2".as_slice(),
                false,
            ),
        ];

        db.put_blocks_batch(&blocks).unwrap();

        assert!(db.has_block(&hash1));
        assert!(db.has_block(&hash2));
        assert_eq!(db.tip_slot(), SlotNo(200));
    }

    #[test]
    fn test_persist_and_recover() {
        let dir = tempfile::tempdir().unwrap();
        let hash = make_hash(42);

        {
            let mut db = ChainDB::open(dir.path()).unwrap();
            db.put_blocks_batch(&[(SlotNo(500), &hash, BlockNo(100), b"block", false)])
                .unwrap();
            db.persist().unwrap();
        }

        // Re-open and verify
        let db = ChainDB::open(dir.path()).unwrap();
        assert_eq!(db.tip_slot(), SlotNo(500));
        let (slot, h, block_no) = db.get_tip_info().unwrap();
        assert_eq!(slot, SlotNo(500));
        assert_eq!(h, hash);
        assert_eq!(block_no, BlockNo(100));
    }

    #[test]
    fn test_open_with_mmap_config() {
        let dir = tempfile::tempdir().unwrap();
        let config = ImmutableConfig {
            index_type: crate::config::BlockIndexType::Mmap,
            mmap_load_factor: 0.7,
            mmap_initial_capacity: 0,
        };
        let mut db =
            ChainDB::open_with_config(dir.path(), &config, DEFAULT_SECURITY_PARAM_K).unwrap();

        let hash = make_hash(1);
        let prev = make_hash(0);
        db.add_block(hash, SlotNo(100), BlockNo(50), prev, b"data".to_vec())
            .unwrap();

        assert!(db.has_block(&hash));
        assert_eq!(
            db.get_block(&hash).unwrap().as_deref(),
            Some(b"data".as_slice())
        );
    }

    #[test]
    fn test_open_with_config_persist_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let config = ImmutableConfig {
            index_type: crate::config::BlockIndexType::Mmap,
            mmap_load_factor: 0.7,
            mmap_initial_capacity: 0,
        };
        let hash = make_hash(1);

        {
            let mut db =
                ChainDB::open_with_config(dir.path(), &config, DEFAULT_SECURITY_PARAM_K).unwrap();
            db.put_blocks_batch(&[(SlotNo(100), &hash, BlockNo(1), b"block1", false)])
                .unwrap();
            db.persist().unwrap();
        }

        // Reopen with mmap config — should find the block
        let db = ChainDB::open_with_config(dir.path(), &config, DEFAULT_SECURITY_PARAM_K).unwrap();
        assert!(db.has_block(&hash));
        assert_eq!(db.tip_slot(), SlotNo(100));
    }

    #[test]
    fn test_default_config_backward_compatible() {
        // open() and open_with_config(default) should behave identically
        let dir = tempfile::tempdir().unwrap();

        let mut db = ChainDB::open(dir.path()).unwrap();
        db.add_block(
            make_hash(1),
            SlotNo(10),
            BlockNo(1),
            make_hash(0),
            b"b1".to_vec(),
        )
        .unwrap();

        assert!(db.has_block(&make_hash(1)));
        assert_eq!(db.tip_slot(), SlotNo(10));
    }

    // -----------------------------------------------------------------------
    // Additional ChainDB integration tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_get_tip_returns_highest_across_stores() {
        // ImmutableDB has a block at slot 100, VolatileDB has one at slot 200.
        // get_tip should return slot 200.
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        // Put a block directly into immutable
        let imm_hash = make_hash(1);
        db.put_blocks_batch(&[(SlotNo(100), &imm_hash, BlockNo(1), b"imm_block", false)])
            .unwrap();

        // Put a block in volatile with higher slot
        let vol_hash = make_hash(2);
        db.add_block(
            vol_hash,
            SlotNo(200),
            BlockNo(2),
            imm_hash,
            b"vol_block".to_vec(),
        )
        .unwrap();

        let tip = db.get_tip();
        assert_eq!(tip.point.slot(), Some(SlotNo(200)));
        assert_eq!(tip.block_number, BlockNo(2));
    }

    #[test]
    fn test_get_tip_immutable_higher_than_volatile() {
        // If immutable tip is higher than volatile tip, immutable wins
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        let imm_hash = make_hash(1);
        db.put_blocks_batch(&[(SlotNo(500), &imm_hash, BlockNo(50), b"imm_block", false)])
            .unwrap();

        let vol_hash = make_hash(2);
        db.add_block(
            vol_hash,
            SlotNo(100),
            BlockNo(10),
            Hash32::ZERO,
            b"vol_block".to_vec(),
        )
        .unwrap();

        let tip = db.get_tip();
        assert_eq!(tip.point.slot(), Some(SlotNo(500)));
        assert_eq!(tip.block_number, BlockNo(50));
    }

    #[test]
    fn test_has_block_checks_both_stores() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        let imm_hash = make_hash(10);
        db.put_blocks_batch(&[(SlotNo(100), &imm_hash, BlockNo(1), b"imm", false)])
            .unwrap();

        let vol_hash = make_hash(20);
        db.add_block(vol_hash, SlotNo(200), BlockNo(2), imm_hash, b"vol".to_vec())
            .unwrap();

        assert!(db.has_block(&imm_hash));
        assert!(db.has_block(&vol_hash));
        assert!(!db.has_block(&make_hash(99)));
    }

    #[test]
    fn test_volatile_block_count() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        assert_eq!(db.volatile_block_count(), 0);

        build_chain(&mut db, 5);
        assert_eq!(db.volatile_block_count(), 5);

        // Non-destructive rollback: blocks remain in store
        db.rollback_to_point(&Point::Specific(SlotNo(3), make_hash(3)))
            .unwrap();
        assert_eq!(db.volatile_block_count(), 5);
    }

    #[test]
    fn test_flush_then_rollback_consistency() {
        // After flushing to immutable, rollback only removes volatile blocks.
        // Immutable blocks should remain accessible.
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        // Put 5 blocks into immutable via bulk import
        for i in 1..=5u64 {
            let mut hash_bytes = [0u8; 32];
            hash_bytes[0..8].copy_from_slice(&i.to_be_bytes());
            let hash = Hash32::from_bytes(hash_bytes);
            db.put_blocks_batch(&[(SlotNo(i * 10), &hash, BlockNo(i), b"imm", false)])
                .unwrap();
        }

        // Add volatile blocks on top
        for i in 6..=10u8 {
            db.add_block(
                make_hash(i),
                SlotNo(i as u64 * 10),
                BlockNo(i as u64),
                make_hash(i - 1),
                format!("vol_{i}").into_bytes(),
            )
            .unwrap();
        }

        assert_eq!(db.volatile_block_count(), 5);

        // Non-destructive rollback: blocks remain in volatile
        db.rollback_to_point(&Point::Origin).unwrap();
        assert_eq!(db.volatile_block_count(), 5);

        // Immutable blocks should still be there
        for i in 1..=5u64 {
            let mut hash_bytes = [0u8; 32];
            hash_bytes[0..8].copy_from_slice(&i.to_be_bytes());
            let hash = Hash32::from_bytes(hash_bytes);
            assert!(db.has_block(&hash));
        }

        // Tip should be from immutable
        assert_eq!(db.tip_slot(), SlotNo(50));
    }

    #[test]
    fn test_get_block_by_number_in_volatile() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        build_chain(&mut db, 3);

        let result = db.get_block_by_number(BlockNo(2)).unwrap();
        assert!(result.is_some());
        let (slot, hash, cbor) = result.unwrap();
        assert_eq!(slot, SlotNo(2));
        assert_eq!(hash, make_hash(2));
        assert_eq!(cbor, b"block2");

        // Non-existent block number
        assert!(db.get_block_by_number(BlockNo(99)).unwrap().is_none());
    }

    #[test]
    fn test_empty_chaindb_origin_tip() {
        let dir = tempfile::tempdir().unwrap();
        let db = ChainDB::open(dir.path()).unwrap();

        assert_eq!(db.get_tip(), Tip::origin());
        assert_eq!(db.tip_slot(), SlotNo(0));
        assert!(!db.has_immutable());
        assert_eq!(db.volatile_block_count(), 0);
    }

    #[test]
    fn test_persist_and_reopen_immutable_tip() {
        let dir = tempfile::tempdir().unwrap();

        {
            let mut db = ChainDB::open(dir.path()).unwrap();
            let h1 = make_hash(1);
            let h2 = make_hash(2);
            db.put_blocks_batch(&[
                (SlotNo(100), &h1, BlockNo(1), b"b1", false),
                (SlotNo(200), &h2, BlockNo(2), b"b2", false),
            ])
            .unwrap();
            db.persist().unwrap();
        }

        // Reopen and verify tip info
        let db = ChainDB::open(dir.path()).unwrap();
        let (slot, hash, block_no) = db.get_tip_info().unwrap();
        assert_eq!(slot, SlotNo(200));
        assert_eq!(hash, make_hash(2));
        assert_eq!(block_no, BlockNo(2));
        assert!(db.has_immutable());
    }

    // -- mkOffsets / intersection window tests -----------------------------

    /// Haskell's definition, transcribed literally and independently of
    /// `mk_offsets`: `[0] ++ takeWhile (< l) [fib n | n <- [2 ..]] ++ [l]`,
    /// with the textbook `fib 0 = 0, fib 1 = 1`.
    fn haskell_mk_offsets(k: u64, max_offset: u64) -> Vec<u64> {
        fn fib(n: u64) -> u64 {
            (0..n).fold((0u64, 1u64), |(a, b), _| (b, a + b)).0
        }
        let l = k.min(max_offset);
        let mut out = vec![0];
        out.extend((2..).map(fib).take_while(|f| *f < l));
        out.push(l);
        out
    }

    #[test]
    fn mk_offsets_matches_the_haskell_examples() {
        // Client.hs L2034-2040 doc examples.
        assert_eq!(
            mk_offsets(2160, u64::MAX),
            vec![0, 1, 2, 3, 5, 8, 13, 21, 34, 55, 89, 144, 233, 377, 610, 987, 1597, 2160]
        );
        assert_eq!(mk_offsets(5, u64::MAX), vec![0, 1, 2, 3, 5]);
        assert_eq!(mk_offsets(40, 100), vec![0, 1, 2, 3, 5, 8, 13, 21, 34, 40]);
        // Fragment shorter than k: the anchor (offset = length) closes the list.
        assert_eq!(mk_offsets(40, 20), vec![0, 1, 2, 3, 5, 8, 13, 20]);
        // Empty fragment: the anchor twice, as Haskell sends it.
        assert_eq!(mk_offsets(40, 0), vec![0, 0]);
        for k in [1u64, 2, 3, 4, 5, 6, 40, 432, 2160] {
            for max in [0u64, 1, 2, 3, 7, 20, 39, 40, 41, 500, 5000] {
                assert_eq!(
                    mk_offsets(k, max),
                    haskell_mk_offsets(k, max),
                    "k={k} max={max}"
                );
            }
        }
    }

    #[test]
    fn intersection_window_covers_k_blocks_of_a_long_volatile_chain() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();
        build_chain(&mut db, 100);
        let window = db.intersection_window(40);
        assert_eq!(window.len(), 41, "offsets 0..=k");
        assert_eq!(db.oldest_rollback_point(40), window[40]);
        for (i, p) in window.iter().enumerate() {
            let n = 100 - i as u8;
            assert_eq!(*p, Point::Specific(SlotNo(n as u64), make_hash(n)));
        }
        let offered = select_intersection_points(&window, 40);
        let expected: Vec<Point> = haskell_mk_offsets(40, 100)
            .into_iter()
            .map(|o| {
                let n = 100 - o as u8;
                Point::Specific(SlotNo(n as u64), make_hash(n))
            })
            .collect();
        assert_eq!(offered, expected);
    }

    #[test]
    fn intersection_window_ends_at_the_genesis_anchor_of_a_short_chain() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();
        build_chain(&mut db, 20);
        let window = db.intersection_window(40);
        assert_eq!(window.len(), 21);
        assert_eq!(window[20], Point::Origin, "offset = length is the anchor");
        assert_eq!(db.oldest_rollback_point(40), Point::Origin);
        // Exactly k blocks: offset k is still the anchor.
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();
        build_chain(&mut db, 40);
        let window = db.intersection_window(40);
        assert_eq!(window.len(), 41);
        assert_eq!(window[40], Point::Origin);
        assert_eq!(db.oldest_rollback_point(40), Point::Origin);
        assert_eq!(
            db.oldest_rollback_point(39),
            Point::Specific(SlotNo(1), make_hash(1))
        );
    }

    #[test]
    fn intersection_window_is_anchored_at_the_immutable_tip() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();
        let imm = make_hash(1);
        db.put_blocks_batch(&[(SlotNo(1), &imm, BlockNo(1), b"imm", false)])
            .unwrap();
        // Empty fragment: only the anchor, offered twice ([0, 0]).
        let window = db.intersection_window(40);
        assert_eq!(window, vec![Point::Specific(SlotNo(1), imm)]);
        assert_eq!(db.oldest_rollback_point(40), window[0]);
        assert_eq!(
            select_intersection_points(&window, 40),
            vec![Point::Specific(SlotNo(1), imm); 2]
        );
        for i in 2..=6u8 {
            db.add_block(
                make_hash(i),
                SlotNo(i as u64),
                BlockNo(i as u64),
                make_hash(i - 1),
                vec![i],
            )
            .unwrap();
        }
        let window = db.intersection_window(40);
        assert_eq!(window.len(), 6);
        assert_eq!(window[0], Point::Specific(SlotNo(6), make_hash(6)));
        assert_eq!(window[5], Point::Specific(SlotNo(1), imm));
        assert_eq!(db.oldest_rollback_point(40), window[5]);
    }

    // -- get_chain_points tests --------------------------------------------

    #[test]
    fn test_get_chain_points_empty_db() {
        let dir = tempfile::tempdir().unwrap();
        let db = ChainDB::open(dir.path()).unwrap();

        let points = db.get_chain_points(10);
        assert!(points.is_empty(), "empty DB should return no chain points");
    }

    #[test]
    fn test_get_chain_points_walks_volatile_chain() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        // Build a 5-block chain: h(0) <- h(1) <- h(2) <- h(3) <- h(4) <- h(5)
        build_chain(&mut db, 5);

        let points = db.get_chain_points(10);

        // Should walk backwards from tip: h(5), h(4), h(3), h(2), h(1)
        // h(0) is just a prev_hash reference, not stored as a block
        assert_eq!(points.len(), 5);
        assert_eq!(points[0], Point::Specific(SlotNo(5), make_hash(5)));
        assert_eq!(points[1], Point::Specific(SlotNo(4), make_hash(4)));
        assert_eq!(points[2], Point::Specific(SlotNo(3), make_hash(3)));
        assert_eq!(points[3], Point::Specific(SlotNo(2), make_hash(2)));
        assert_eq!(points[4], Point::Specific(SlotNo(1), make_hash(1)));
    }

    #[test]
    fn test_get_chain_points_respects_max_count() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        build_chain(&mut db, 5);

        let points = db.get_chain_points(3);
        assert_eq!(points.len(), 3);
        assert_eq!(points[0], Point::Specific(SlotNo(5), make_hash(5)));
        assert_eq!(points[1], Point::Specific(SlotNo(4), make_hash(4)));
        assert_eq!(points[2], Point::Specific(SlotNo(3), make_hash(3)));
    }

    #[test]
    fn test_get_chain_points_includes_immutable_tip() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        // Put a block in immutable
        let imm_hash = make_hash(1);
        db.put_blocks_batch(&[(SlotNo(100), &imm_hash, BlockNo(1), b"imm", false)])
            .unwrap();

        // Put a volatile block on top (prev_hash = imm_hash, but imm block
        // isn't in volatile, so the chain walk stops at the volatile block)
        let vol_hash = make_hash(2);
        db.add_block(vol_hash, SlotNo(200), BlockNo(2), imm_hash, b"vol".to_vec())
            .unwrap();

        let points = db.get_chain_points(10);

        // Should have volatile tip + immutable tip (chain walk couldn't
        // reach immutable via prev_hash because it's not in volatile)
        assert_eq!(points.len(), 2);
        assert_eq!(points[0], Point::Specific(SlotNo(200), vol_hash));
        assert_eq!(points[1], Point::Specific(SlotNo(100), imm_hash));
    }

    #[test]
    fn test_get_chain_points_forged_block_scenario() {
        // Simulates the exact scenario: chain tip is a forged block that
        // the peer won't know about, but the parent block IS on the
        // canonical chain and should be included in known_points.
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        // Canonical chain: blocks 1..3
        build_chain(&mut db, 3);

        // Forged block 4 at slot 100 (built on top of block 3)
        let forged_hash = make_hash(99);
        db.add_block(
            forged_hash,
            SlotNo(100),
            BlockNo(4),
            make_hash(3), // prev_hash = block 3 (canonical)
            b"forged_block".to_vec(),
        )
        .unwrap();

        let points = db.get_chain_points(10);

        // The forged block is the tip, but walking back gives us block 3
        // (canonical, known to peer), then 2, then 1.
        assert_eq!(points.len(), 4);
        assert_eq!(points[0], Point::Specific(SlotNo(100), forged_hash));
        assert_eq!(points[1], Point::Specific(SlotNo(3), make_hash(3)));
        assert_eq!(points[2], Point::Specific(SlotNo(2), make_hash(2)));
        assert_eq!(points[3], Point::Specific(SlotNo(1), make_hash(1)));
    }

    /// Verify that `flush_to_immutable` only flushes the canonical-chain block
    /// when two competing blocks exist at the same block_no (fork scenario).
    ///
    /// Scenario
    /// --------
    /// Build a linear canonical chain of k+3 blocks.  At block_no = k+1
    /// (which is outside the rollback window and will be finalized) also add
    /// a fork block with the same block_no but a different hash and a
    /// different parent.  After flushing:
    ///   - Only the canonical block at block_no k+1 must appear in ImmutableDB.
    ///   - The fork block must still be present in VolatileDB (not silently
    ///     removed because it shared the same slot).
    #[test]
    fn test_flush_to_immutable_canonical_chain_only_ignores_fork_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = open_for_a_long_chain(dir.path());

        // Helper: deterministic hash from an integer seed.
        let h = |seed: u64| -> Hash32 {
            let mut bytes = [0u8; 32];
            bytes[0..8].copy_from_slice(&seed.to_be_bytes());
            Hash32::from_bytes(bytes)
        };

        let k = DEFAULT_SECURITY_PARAM_K as u64;

        // Build canonical chain: blocks 1 .. k+3
        // Each block i has slot = i and is linked to block i-1.
        for i in 1..=(k + 3) {
            db.add_block(
                h(i),
                SlotNo(i),
                BlockNo(i),
                h(i - 1),
                format!("canonical_{i}").into_bytes(),
            )
            .unwrap();
        }

        // Add a fork block at block_no = 1 (deepest finalizable position).
        // It has a different hash (seed = 10_000) and a different parent
        // (origin), so it is NOT on the selected chain.
        let fork_hash = h(10_000);
        let fork_block_no = 1u64;
        let fork_slot = 1u64; // same slot as canonical block 1
        db.add_block(
            fork_hash,
            SlotNo(fork_slot),
            BlockNo(fork_block_no),
            h(99_999), // unknown parent — off the selected chain
            b"fork_block".to_vec(),
        )
        .unwrap();

        // The volatile store now contains k+3 canonical blocks plus 1 fork.
        assert_eq!(db.volatile.len(), k as usize + 4);

        // Flush: blocks 1..3 are deep enough (tip block_no = k+3, k+3-k = 3).
        let flushed = db.shown().flush_to_immutable().unwrap();
        assert_eq!(flushed, 3, "expected exactly 3 canonical blocks flushed");

        // Canonical blocks 1-3 must be in ImmutableDB.
        for i in 1..=3u64 {
            assert!(
                db.immutable.has_block(&h(i)),
                "canonical block {i} must be in ImmutableDB"
            );
        }

        // The fork block at the same slot as block 1 must still be in
        // VolatileDB — it was NOT on the canonical chain so it must not have
        // been silently removed by the flush.
        assert!(
            db.volatile.has_block(&fork_hash),
            "fork block must survive in VolatileDB after canonical flush"
        );

        // The canonical block 1 must have been removed from VolatileDB
        // (it was flushed to ImmutableDB).
        assert!(
            !db.volatile.has_block(&h(1)),
            "canonical block 1 must be removed from VolatileDB after flush"
        );

        // Volatile should contain exactly k canonical blocks (4..k+3) + 1 fork.
        assert_eq!(
            db.volatile.len(),
            k as usize + 1,
            "volatile should hold k canonical blocks plus the fork block"
        );
    }

    #[test]
    fn test_rollback_beyond_volatile_returns_to_immutable() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        // Put blocks 1-3 directly into immutable using consistent make_hash hashes
        for i in 1u8..=3 {
            let hash = make_hash(i);
            let cbor = format!("imm_{}", i).into_bytes();
            db.put_blocks_batch(&[(
                SlotNo(i as u64 * 100),
                &hash,
                BlockNo(i as u64),
                &cbor,
                false,
            )])
            .unwrap();
        }

        // Add volatile blocks on top, chaining from make_hash(3)
        for i in 4u8..=6 {
            db.add_block(
                make_hash(i),
                SlotNo(i as u64 * 100),
                BlockNo(i as u64),
                make_hash(i - 1),
                format!("vol_{}", i).into_bytes(),
            )
            .unwrap();
        }

        assert_eq!(db.tip_slot(), SlotNo(600));

        // Rollback past all volatile blocks to origin
        db.rollback_to_point(&Point::Origin).unwrap();

        // Tip should come from immutable (block 3 at slot 300), since volatile is cleared
        assert_eq!(db.tip_slot(), SlotNo(300));

        // The volatile selected chain should be empty — all volatile blocks were
        // unselected by the rollback to Origin.
        assert_eq!(db.volatile_selected_chain_count(), 0);

        // Immutable blocks should still be accessible via has_block
        assert!(db.has_block(&make_hash(3)));
        assert!(db.has_block(&make_hash(2)));
    }

    #[test]
    fn test_rollback_partial_volatile_to_immutable_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        // Build chain: 1 <- 2 <- 3 <- 4 <- 5
        for i in 1..=5u8 {
            db.add_block(
                make_hash(i),
                SlotNo(i as u64 * 10),
                BlockNo(i as u64),
                make_hash(i - 1),
                format!("block{}", i).into_bytes(),
            )
            .unwrap();
        }

        // Rollback to block 3 (halfway)
        let removed = db
            .rollback_to_point(&Point::Specific(SlotNo(30), make_hash(3)))
            .unwrap();

        // Blocks 4 and 5 should be removed
        assert_eq!(removed.len(), 2);
        assert!(removed.contains(&make_hash(4)));
        assert!(removed.contains(&make_hash(5)));

        // Tip should be block 3
        assert_eq!(db.tip_slot(), SlotNo(30));

        // All blocks should still be accessible
        assert!(db.has_block(&make_hash(1)));
        assert!(db.has_block(&make_hash(2)));
        assert!(db.has_block(&make_hash(3)));
    }

    #[test]
    fn test_rollback_nonexistent_point_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        build_chain(&mut db, 3);

        // Try to rollback to a point that doesn't exist
        let nonexistent = Point::Specific(SlotNo(999), make_hash(99));
        let removed = db.rollback_to_point(&nonexistent).unwrap();

        // Should be a no-op
        assert!(removed.is_empty());
        assert_eq!(db.tip_slot(), SlotNo(3));
    }

    /// A block in both stores whose immutable copy is damaged: the flush says so.
    /// It used to append the block again, which is refused as not newer than the
    /// tip, on every flush, with nothing to say that the stored copy is damaged.
    #[test]
    fn a_flush_over_a_damaged_immutable_copy_is_a_storage_failure() {
        let dir = tempfile::tempdir().unwrap();
        let mut db =
            ChainDB::open_with_chunk_size(dir.path(), &ImmutableConfig::default(), 2, 3).unwrap();
        build_chain(&mut db, 9);
        // Slots 1-2 and 3-5 are finished chunks, 6-7 the open one.
        for i in 1..=7u8 {
            let cbor = format!("block{i}").into_bytes();
            let n = u64::from(i);
            db.put_blocks_batch(&[(SlotNo(n), &make_hash(i), BlockNo(n), &cbor, false)])
                .unwrap();
        }
        assert_eq!(
            db.shown().flush_to_immutable().unwrap(),
            0,
            "control: all there"
        );
        assert!(db.storage_failure().borrow().is_none());

        let path = dir.path().join("immutable/00001.chunk");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[8] ^= 1; // in block 4
        std::fs::write(&path, bytes).unwrap();
        let err = db
            .shown()
            .flush_to_immutable()
            .expect_err("block 4 is damaged");
        let failure = err.storage_failure().expect("a storage failure").clone();
        assert_eq!(failure.chunk, 1);
        assert_eq!(
            *db.storage_failure().borrow(),
            Some(StopCause::Unreadable(failure))
        );
        assert_eq!(db.volatile.len(), 9, "the volatile copies stay");
    }

    #[test]
    fn test_rollback_with_flush_scenario() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        // Write blocks 1-5 directly to immutable via put_blocks_batch, simulating
        // a post-flush state. put_blocks_batch bypasses the k-depth guard that
        // flush_to_immutable enforces, so this works even with small block counts.
        for i in 1u8..=5 {
            let hash = make_hash(i);
            let cbor = format!("block{}", i).into_bytes();
            db.put_blocks_batch(&[(
                SlotNo(i as u64 * 10),
                &hash,
                BlockNo(i as u64),
                &cbor,
                false,
            )])
            .unwrap();
        }

        // Add more volatile blocks on top of the immutable chain
        for i in 6u8..=8 {
            db.add_block(
                make_hash(i),
                SlotNo(i as u64 * 10),
                BlockNo(i as u64),
                make_hash(i - 1),
                format!("block{}", i).into_bytes(),
            )
            .unwrap();
        }

        assert_eq!(db.tip_slot(), SlotNo(80));

        // Rollback to block 6 (the first volatile block — within the volatile window)
        let removed = db
            .rollback_to_point(&Point::Specific(SlotNo(60), make_hash(6)))
            .unwrap();

        // Blocks 7 and 8 should be removed from the selected chain
        assert!(removed.contains(&make_hash(7)));
        assert!(removed.contains(&make_hash(8)));
        assert!(!removed.contains(&make_hash(6)));

        // Tip should now be block 6 (slot 60)
        assert_eq!(db.tip_slot(), SlotNo(60));

        // Immutable blocks 1-5 must still be present and accessible
        assert!(db.immutable.has_block(&make_hash(1)));
        assert!(db.immutable.has_block(&make_hash(2)));
        assert!(db.immutable.has_block(&make_hash(3)));
        assert!(db.immutable.has_block(&make_hash(4)));
        assert!(db.immutable.has_block(&make_hash(5)));
    }

    #[test]
    fn test_rollback_point_at_different_block_no_same_slot() {
        // This test verifies that rollback correctly removes successor blocks from
        // the selected chain when rolling back to a specific point. We build a
        // simple linear chain A → B → C and roll back to A.
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        let hash_a = make_hash(1);
        let hash_b = make_hash(2);
        let hash_c = make_hash(3);

        // Build linear chain: hash_a (slot 100, block 10) → hash_b (200, 11) → hash_c (300, 12)
        db.add_block(
            hash_a,
            SlotNo(100),
            BlockNo(10),
            make_hash(0),
            b"block_a".to_vec(),
        )
        .unwrap();
        db.add_block(
            hash_b,
            SlotNo(200),
            BlockNo(11),
            hash_a,
            b"block_b".to_vec(),
        )
        .unwrap();
        db.add_block(
            hash_c,
            SlotNo(300),
            BlockNo(12),
            hash_b,
            b"block_c".to_vec(),
        )
        .unwrap();

        // Roll back to hash_a specifically
        let removed = db
            .rollback_to_point(&Point::Specific(SlotNo(100), hash_a))
            .unwrap();

        // Blocks B and C must appear in the removed set; A must not
        assert!(removed.contains(&hash_b), "hash_b should be removed");
        assert!(removed.contains(&hash_c), "hash_c should be removed");
        assert!(!removed.contains(&hash_a), "hash_a should not be removed");

        // Block A should still be accessible and be the new tip
        assert!(db.has_block(&hash_a));
        assert_eq!(db.tip_slot(), SlotNo(100));
    }

    #[test]
    fn test_sequential_rollbacks() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();

        // Build chain: 1 <- 2 <- 3 <- 4 <- 5 <- 6
        for i in 1..=6u8 {
            db.add_block(
                make_hash(i),
                SlotNo(i as u64 * 10),
                BlockNo(i as u64),
                make_hash(i - 1),
                format!("block{}", i).into_bytes(),
            )
            .unwrap();
        }

        // First rollback to block 4
        db.rollback_to_point(&Point::Specific(SlotNo(40), make_hash(4)))
            .unwrap();
        assert_eq!(db.tip_slot(), SlotNo(40));

        // Second rollback to block 2
        db.rollback_to_point(&Point::Specific(SlotNo(20), make_hash(2)))
            .unwrap();
        assert_eq!(db.tip_slot(), SlotNo(20));

        // All blocks still accessible
        for i in 1..=6u8 {
            assert!(db.has_block(&make_hash(i)));
        }
    }

    // -- Open-time prune: garbage vs disconnected ---------------------------

    /// Collects the message of every WARN event emitted while installed.
    #[derive(Clone, Default)]
    struct WarnCapture(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for WarnCapture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if *event.metadata().level() != tracing::Level::WARN {
                return;
            }
            struct Msg(String);
            impl tracing::field::Visit for Msg {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    use std::fmt::Write as _;
                    let _ = write!(self.0, "{}={:?} ", field.name(), value);
                }
            }
            let mut msg = Msg(String::new());
            event.record(&mut msg);
            self.0.lock().unwrap().push(msg.0);
        }
    }

    /// [`reopen_capturing_warns`] for the lines that mention unreachable blocks.
    fn reopen_capturing_unreachable_warns(dir: &Path, k: usize) -> (ChainDB, Vec<String>) {
        reopen_capturing_warns(dir, k, "unreachable")
    }

    /// Reopen a ChainDB under a WARN-capturing subscriber; returns the DB and
    /// the WARN lines that contain `about`.
    fn reopen_capturing_warns(dir: &Path, k: usize, about: &str) -> (ChainDB, Vec<String>) {
        use tracing_subscriber::layer::SubscriberExt;
        let capture = WarnCapture::default();
        let subscriber = tracing_subscriber::registry().with(capture.clone());
        crate::test_log::keep_callsites_live();
        let db = tracing::subscriber::with_default(subscriber, || {
            ChainDB::open_with_config(dir, &ImmutableConfig::default(), k).unwrap()
        });
        let warns = capture
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.contains(about))
            .cloned()
            .collect();
        (db, warns)
    }

    /// A clean shutdown flushes the k-deep prefix of the volatile chain to
    /// the ImmutableDB but defers WAL reclamation, so the restart replays
    /// those flushed blocks into the VolatileDB and the open-time prune
    /// removes them again. They are already immutable: no block is lost and
    /// nothing will be re-fetched, so the restart must NOT warn that pruned
    /// blocks are unreachable. Every block must still be served.
    #[test]
    fn clean_restart_after_shutdown_flush_does_not_warn_unreachable() {
        let dir = tempfile::tempdir().unwrap();
        let k = 3;
        {
            let mut db =
                ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), k).unwrap();
            build_chain(&mut db, 10);
            // A batch of the node's shutdown.
            let flushed = db.shown().flush_to_immutable_batch(50).unwrap();
            assert_eq!(flushed, 7, "blocks 1..=7 are k-deep and flushed");
            db.persist().unwrap();
        }

        let (db, warns) = reopen_capturing_unreachable_warns(dir.path(), k);
        assert!(
            warns.is_empty(),
            "a clean restart must not report flushed blocks as unreachable: {warns:?}"
        );
        assert_eq!(
            db.open_prune(),
            UnreachablePrune {
                at_or_below_anchor: 7,
                above_anchor: 0
            },
            "the replayed flushed blocks are dropped as already immutable"
        );

        // Every block is still served: 1..=7 from the ImmutableDB, 8..=10
        // from the VolatileDB, and the tip is unchanged.
        assert_eq!(db.volatile_block_count(), 3);
        for i in 1..=10u8 {
            assert_eq!(
                db.get_block(&make_hash(i)).unwrap(),
                Some(format!("block{i}").into_bytes()),
                "block {i} must still be served after restart"
            );
        }
        assert_eq!(
            db.get_tip_info(),
            Some((SlotNo(10), make_hash(10), BlockNo(10)))
        );
    }

    /// Restart selection ranges over what is REACHABLE from the immutable tip
    /// (Haskell `ChainSel.initialChainSelection`). The WAL replay selects among
    /// everything stored, before the immutable tip is known; a stored tip whose
    /// ancestry does not reach it must not have decided the selection. It stays
    /// stored. Real, decodable blocks: the unreachable tip has the
    /// LOWER VRF output at the same height, so the Praos order would pick it were
    /// it a candidate; the reachable tip must be selected.
    #[test]
    fn restart_selects_only_among_blocks_reachable_from_the_immutable_tip() {
        use crate::praos_fixtures::variant;
        let dir = tempfile::tempdir().unwrap();
        let k = 3;
        let reachable = variant(make_hash(9), 1, 0xF0, 0);
        let unreachable = variant(make_hash(0x77), 2, 0x05, 0);
        assert!(unreachable.vrf < reachable.vrf);
        {
            let mut db =
                ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), k).unwrap();
            build_chain(&mut db, 9);
            db.add_block(
                reachable.hash,
                SlotNo(10),
                BlockNo(10),
                make_hash(9),
                reachable.cbor.clone(),
            )
            .unwrap();
            // Its parent was never stored: a crash-left gap, at the same height.
            db.add_block(
                unreachable.hash,
                SlotNo(10),
                BlockNo(10),
                make_hash(0x77),
                unreachable.cbor.clone(),
            )
            .unwrap();
            db.shown().flush_to_immutable_batch(50).unwrap();
            db.persist().unwrap();
        }
        let (db, _warns) = reopen_capturing_unreachable_warns(dir.path(), k);
        assert_eq!(
            db.open_prune().above_anchor,
            1,
            "the unreachable tip is counted"
        );
        assert_eq!(
            db.get_tip_info(),
            Some((SlotNo(10), reachable.hash, BlockNo(10))),
            "the selection is the reachable tip, not the unreachable lower-VRF one"
        );
        assert!(db.has_block(&unreachable.hash), "nothing above is deleted");
    }

    /// The first five blocks of preprod's ImmutableDB chunk 00000 (the epoch-0
    /// EBB and four main blocks), as `(hash, cbor)`. See
    /// `tests/fixtures/preprod_chunk0/README.md`.
    fn preprod_chunk0() -> Vec<(Hash32, Vec<u8>)> {
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/preprod_chunk0/blocks.txt"
        ))
        .expect("preprod chunk 0 fixture");
        text.lines()
            .map(|l| {
                let (h, c) = l.split_once(' ').expect("hash and cbor");
                let cbor: Vec<u8> = (0..c.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&c[i..i + 2], 16).expect("hex"))
                    .collect();
                (Hash32::from_hex(h).expect("hash"), cbor)
            })
            .collect()
    }

    /// Store `blocks` (decoded through the real decoder for their parent, slot
    /// and height) in a fresh ChainDB, with `k` large enough that none is
    /// flushed, and close it.
    fn store_decoded(dir: &Path, k: usize, blocks: &[(Hash32, Vec<u8>)]) -> Vec<(Hash32, Hash32)> {
        let mut db = ChainDB::open_with_config(dir, &ImmutableConfig::default(), k).unwrap();
        let mut out = Vec::new();
        for (hash, cbor) in blocks {
            let b = dugite_serialization::decode_block_minimal(cbor).expect("real block decodes");
            assert_eq!(b.header.header_hash, *hash, "the decoder derives the hash");
            db.add_block(
                *hash,
                b.header.slot,
                b.header.block_number,
                b.header.prev_hash,
                cbor.clone(),
            )
            .unwrap();
            out.push((*hash, b.header.prev_hash));
        }
        db.persist().unwrap();
        out
    }

    /// Preprod's Byron genesis hash, the parent of its epoch-0 EBB.
    const PREPROD_BYRON_GENESIS_HASH: &str =
        "d4b8de7a11d929a323373cbab6c1a9bdc931beffff11db111cf9d57356ee1937";

    /// A real Byron chain start. The first stored block is the epoch-0 EBB, whose
    /// parent is the BYRON GENESIS HASH (Haskell: `GenesisHash`,
    /// `byronHeaderPrevHash`), not `Hash32::ZERO`; the first main block's parent
    /// is the EBB. With an empty ImmutableDB the chain roots at the configured
    /// genesis parent, is selected whole, and nothing is deleted.
    #[test]
    fn a_real_byron_chain_start_is_selected_from_an_empty_immutable_db() {
        let dir = tempfile::tempdir().unwrap();
        let blocks = preprod_chunk0();
        let links = store_decoded(dir.path(), 10, &blocks);
        let genesis = Hash32::from_hex(PREPROD_BYRON_GENESIS_HASH).unwrap();
        assert_eq!(
            links[0].1, genesis,
            "the EBB's parent is the Byron genesis hash"
        );
        assert_eq!(
            links[1].1, links[0].0,
            "the first main block's parent is the EBB"
        );

        let db = ChainDB::open_with_genesis_parents(
            dir.path(),
            &ImmutableConfig::default(),
            10,
            immutable_chunk_size(10),
            &[genesis],
            shelley_body_check,
        )
        .unwrap();
        let (tip_hash, _) = *links.last().unwrap();
        assert_eq!(db.get_tip_info().map(|t| t.1), Some(tip_hash));
        for (h, _) in &links {
            assert!(db.has_block(h), "nothing is deleted");
        }
        assert_eq!(
            db.open_prune().above_anchor + db.open_prune().at_or_below_anchor,
            0
        );
    }

    /// The same chain with no genesis parent configured: it cannot be rooted, so
    /// nothing is selected, but nothing is deleted either (Haskell's initial
    /// chain selection only selects).
    #[test]
    fn a_byron_chain_without_a_configured_genesis_parent_is_kept_but_not_selected() {
        let dir = tempfile::tempdir().unwrap();
        let blocks = preprod_chunk0();
        let links = store_decoded(dir.path(), 10, &blocks);
        let db = ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), 10).unwrap();
        assert_eq!(db.get_tip_info(), None);
        for (h, _) in &links {
            assert!(db.has_block(h), "nothing is deleted");
        }
    }

    /// An EMPTY ImmutableDB: Haskell's anchor is genesis
    /// (`initialChainSelection`, `ChainSel.hs` L158-166, L206), so only the
    /// successors of the genesis point start a candidate. A higher subtree whose
    /// ancestry never reaches genesis (a crash-left gap) must not be selected
    /// over a shorter genesis-rooted chain, and it is not deleted.
    #[test]
    fn restart_with_an_empty_immutable_db_selects_only_genesis_rooted_chains() {
        let dir = tempfile::tempdir().unwrap();
        let k = 10;
        let (o1, o2) = (make_hash(0x71), make_hash(0x72));
        {
            let mut db =
                ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), k).unwrap();
            build_chain(&mut db, 5); // block 1's parent is the genesis parent
                                     // Higher subtree, its root's parent never stored.
            db.add_block(o1, SlotNo(20), BlockNo(20), make_hash(0x70), b"o1".to_vec())
                .unwrap();
            db.add_block(o2, SlotNo(21), BlockNo(21), o1, b"o2".to_vec())
                .unwrap();
            db.persist().unwrap();
        }
        let (db, _warns) = reopen_capturing_unreachable_warns(dir.path(), k);
        assert_eq!(
            db.get_tip_info(),
            Some((SlotNo(5), make_hash(5), BlockNo(5))),
            "the genesis-rooted chain is selected, not the higher orphan subtree"
        );
        assert!(
            db.has_block(&o1) && db.has_block(&o2),
            "initial chain selection only selects: the orphan subtree stays stored"
        );
        assert_eq!(db.open_prune().above_anchor, 0, "no prune ran");
    }

    /// Control: a persisted volatile block ABOVE the immutable tip whose parent
    /// is missing really is disconnected. It is reported with the WARN, alongside
    /// the silent drop of the already-immutable replayed blocks, and it is neither
    /// selected nor deleted (Haskell `initialChainSelection` only selects), at this
    /// start and the next.
    #[test]
    fn restart_warns_of_a_disconnected_volatile_block_and_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let k = 3;
        let orphan = make_hash(50);
        {
            let mut db =
                ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), k).unwrap();
            build_chain(&mut db, 10);
            // Parent make_hash(49) was never stored: a crash-left gap.
            db.add_block(
                orphan,
                SlotNo(50),
                BlockNo(50),
                make_hash(49),
                b"orphan".to_vec(),
            )
            .unwrap();
            db.shown().flush_to_immutable_batch(50).unwrap();
            db.persist().unwrap();
        }

        for replayed in [7, 0] {
            let (db, warns) = reopen_capturing_unreachable_warns(dir.path(), k);
            assert_eq!(warns.len(), 1, "exactly one unreachable WARN: {warns:?}");
            assert!(
                warns[0].contains("blocks=1 "),
                "the WARN counts only the disconnected block: {warns:?}"
            );
            assert_eq!(
                db.open_prune(),
                UnreachablePrune {
                    at_or_below_anchor: replayed,
                    above_anchor: 1
                }
            );
            assert!(db.has_block(&orphan), "the disconnected block is kept");
            for i in 1..=10u8 {
                assert!(db.has_block(&make_hash(i)), "block {i} must survive");
            }
            let tip = db.get_tip_info().map(|(_, hash, _)| hash);
            assert_eq!(tip, Some(make_hash(10)), "and not selected");
        }
    }

    /// Blocks above the immutable tip whose fork branched off before it are what a
    /// GC leaves of a fork: the next open keeps them without a WARN, because
    /// nothing is missing. A block after a real gap still gets the WARN.
    #[test]
    fn restart_does_not_warn_about_the_rest_of_a_collected_fork() {
        for (gap, warned) in [(false, 0), (true, 1)] {
            let dir = tempfile::tempdir().unwrap();
            // Real blocks that follow each other: the open checks the last chunk, and
            // would cut anything else before the prune.
            let mut chain = vec![make_hash(90)];
            let block_7;
            let mut rest = Vec::new();
            {
                // The first block of an empty database is selected only after genesis.
                let mut db = ChainDB::open_with_genesis_parents(
                    dir.path(),
                    &ImmutableConfig::default(),
                    3,
                    immutable_chunk_size(3),
                    &chain,
                    shelley_body_check,
                )
                .unwrap();
                let mut add = |slot: u32, block_no: u32, prev| {
                    let b = crate::praos_fixtures::numbered_at(block_no, slot, prev);
                    let (slot, number) = (SlotNo(b.slot), BlockNo(b.block_no));
                    db.add_block(b.hash, slot, number, prev, b.cbor).unwrap();
                    b.hash
                };
                for n in 1..=10 {
                    chain.push(add(n, n, chain[n as usize - 1]));
                }
                // Block 7 will be the immutable tip. This fork's block 7 is gone,
                // its blocks 8 and 9 are still stored.
                rest.push(add(12, 8, make_hash(57)));
                rest.push(add(13, 9, rest[0]));
                if gap {
                    // The first number that is no longer a child of block 7.
                    rest.push(add(14, 9, make_hash(68)));
                }
                assert_eq!(db.shown().flush_to_immutable_batch(50).unwrap(), 7);
                block_7 = Point::Specific(SlotNo(7), chain[7]);
                assert_eq!(db.get_immutable_tip().point, block_7, "control");
                db.persist().unwrap();
            }
            let (db, warns) = reopen_capturing_unreachable_warns(dir.path(), 3);
            assert_eq!(db.get_immutable_tip().point, block_7, "nothing was cut");
            assert_eq!(db.open_prune().above_anchor, 2 + warned);
            assert!(rest.iter().all(|h| db.has_block(h)), "all are kept");
            assert_eq!(warns.len(), warned, "{warns:?}");
            assert!(warns.iter().all(|w| w.contains("blocks=1 ")), "{warns:?}");
            assert_eq!(db.get_tip_info().unwrap().1, chain[10]);
        }
    }

    /// Three epochs that start with an EBB; the last one has only the tip.
    const WITH_EBBS: [(u64, u64, bool); 5] = [
        (2, 0, true),
        (2, 1, false),
        (1, 1, true),
        (1, 2, false),
        (0, 2, true),
    ];

    /// A database as an import or an earlier version left it: `before` in the
    /// ImmutableDB as (chunks before the tip's, number, is an EBB), then the real
    /// block number 3 as the tip, and `meta` as the number in `tip.meta`. An EBB
    /// opens its chunk, a block is one slot later. The tip names the last of
    /// `before` as its parent. Blocks 4 to 10 arrive, two stay volatile, and 4 to 8
    /// must be copied.
    fn assert_the_copy_goes_on_after_the_tip(before: &[(u64, u64, bool)], meta: Option<u64>) {
        let dir = tempfile::tempdir().unwrap();
        let config = ImmutableConfig::default();
        let parent = make_hash(199 + before.len() as u8);
        let tip = crate::praos_fixtures::numbered_after(3, parent);
        {
            let mut db = ChainDB::open_with_config(dir.path(), &config, 2).unwrap();
            let chunk_size = immutable_chunk_size(2);
            for (i, &(back, number, ebb)) in (0u8..).zip(before) {
                let chunk_start = (tip.slot / chunk_size - back) * chunk_size;
                let (slot, hash) = (chunk_start + u64::from(!ebb), make_hash(200 + i));
                let cbor = [0x82, u8::from(!ebb), i];
                db.put_blocks_batch(&[(SlotNo(slot), &hash, BlockNo(number), &cbor, ebb)])
                    .unwrap();
            }
            let last = (
                SlotNo(tip.slot),
                &tip.hash,
                BlockNo(3),
                &tip.cbor[..],
                false,
            );
            db.put_blocks_batch(&[last]).unwrap();
            db.persist().unwrap();
        }
        let immutable = dir.path().join("immutable");
        std::fs::remove_file(immutable.join("tip.meta")).unwrap();
        if let Some(number) = meta {
            ImmutableDB::write_tip_meta(&immutable, tip.slot, &tip.hash, number).unwrap();
        }

        let mut db = ChainDB::open_with_config(dir.path(), &config, 2).unwrap();
        let at_tip = Point::Specific(SlotNo(tip.slot), tip.hash);
        let opened = db.get_immutable_tip();
        assert_eq!(opened.point, at_tip, "set-up: the tip");
        assert!(db.is_older_than_immutable_tip(BlockNo(3), false));
        assert!(!db.is_older_than_immutable_tip(BlockNo(4), false));
        let mut prev = tip.hash;
        for n in 4..=10u8 {
            let slot = SlotNo(tip.slot + u64::from(n));
            db.add_block(make_hash(n), slot, BlockNo(n.into()), prev, vec![0x55, n])
                .unwrap();
            prev = make_hash(n);
        }
        let selected = db.volatile_selected_chain_count();
        assert_eq!(selected, 7, "set-up: blocks 4 to 10 are selected");
        while db.shown().flush_to_immutable_batch_retain(2, 2).unwrap() > 0 {}
        let copied: Vec<u8> = (4..=10)
            .filter(|&n| db.immutable.has_block(&make_hash(n)))
            .collect();
        assert_eq!(copied, [4, 5, 6, 7, 8]);
        assert_eq!(opened.block_number, BlockNo(3), "the tip block's number");
    }

    /// cardano-node and Mithril write no `tip.meta`. The number of stored
    /// blocks stood in for the tip's number then. With Byron EBBs, which have no
    /// number of their own, it is too high, and the copy started above the tip.
    #[test]
    fn after_an_import_with_ebbs_the_copy_goes_on_right_after_the_tip() {
        assert_the_copy_goes_on_after_the_tip(&WITH_EBBS, None);
    }

    /// Without EBBs the number of stored blocks is one too high, for the first
    /// block has number 0.
    #[test]
    fn after_an_import_without_ebbs_the_copy_goes_on_right_after_the_tip() {
        assert_the_copy_goes_on_after_the_tip(&[(3, 0, false), (2, 1, false), (1, 2, false)], None);
    }

    /// A number in `tip.meta` that is not the tip block's own, too high or too low.
    #[test]
    fn a_wrong_number_in_tip_meta_leaves_no_block_out() {
        assert_the_copy_goes_on_after_the_tip(&WITH_EBBS, Some(6));
        assert_the_copy_goes_on_after_the_tip(&WITH_EBBS, Some(0));
    }

    /// The wrong number is reported once, with both numbers, and corrected.
    #[test]
    fn a_wrong_number_in_tip_meta_is_reported_and_corrected() {
        let dir = tempfile::tempdir().unwrap();
        let tip = crate::praos_fixtures::numbered(3);
        let mut db = ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), 2).unwrap();
        let slot = SlotNo(tip.slot);
        db.put_blocks_batch(&[(slot, &tip.hash, BlockNo(3), &tip.cbor[..], false)])
            .unwrap();
        db.persist().unwrap();
        drop(db);
        let (_, warns) = reopen_capturing_warns(dir.path(), 2, "tip.meta");
        assert!(warns.is_empty(), "control, the right number: {warns:?}");

        let immutable = dir.path().join("immutable");
        ImmutableDB::write_tip_meta(&immutable, tip.slot, &tip.hash, 6).unwrap();
        for reports in [1, 0] {
            let (db, warns) = reopen_capturing_warns(dir.path(), 2, "tip.meta");
            assert_eq!(db.get_immutable_tip().block_number, BlockNo(3));
            assert_eq!(warns.len(), reports, "{warns:?}");
            for part in ["meta_block_no=6 ", "tip_block_no=3 "] {
                assert!(warns.iter().all(|w| w.contains(part)), "{warns:?}");
            }
        }
    }

    /// While the tip's number is only an estimate, no block is too old: the
    /// estimate can be too high, and the next blocks of the chain would be
    /// ignored. The first block copied after it ends that.
    #[test]
    fn no_block_is_too_old_while_the_number_of_the_tip_is_an_estimate() {
        let dir = tempfile::tempdir().unwrap();
        let open = || ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), 2);
        let mut db = open().unwrap();
        for n in 1..=3u8 {
            let slot = SlotNo(n.into());
            db.put_blocks_batch(&[(slot, &make_hash(n), BlockNo(0), &[0x55, n], false)])
                .unwrap();
        }
        db.persist().unwrap();
        drop(db);
        std::fs::remove_file(dir.path().join("immutable").join("tip.meta")).unwrap();

        let mut db = open().unwrap();
        assert_eq!(db.get_immutable_tip().block_number, BlockNo(3), "estimate");
        assert!(!db.is_older_than_immutable_tip(BlockNo(1), false));
        db.put_blocks_batch(&[(SlotNo(4), &make_hash(4), BlockNo(1), &[0x55, 4], false)])
            .unwrap();
        assert!(db.is_older_than_immutable_tip(BlockNo(1), false));
    }

    /// A gap inside the last chunk, as an earlier version left it, with a clean stop
    /// after it: the opening ends the chain before the gap. The blocks after the old
    /// tip do not follow the new one, so none is copied and there is no second gap.
    #[test]
    fn a_database_with_a_gap_gets_no_second_one() {
        let dir = tempfile::tempdir().unwrap();
        let open = || ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), 2);
        let tip = crate::praos_fixtures::numbered_after(3, make_hash(99));
        let before = make_hash(200);
        let slot = SlotNo(tip.slot / immutable_chunk_size(2) * immutable_chunk_size(2) + 1);
        let mut db = open().unwrap();
        db.put_blocks_batch(&[
            (slot, &before, BlockNo(1), &[0x82, 0x01, 0x00], false),
            (SlotNo(tip.slot), &tip.hash, BlockNo(3), &tip.cbor, false),
        ])
        .unwrap();
        db.persist().unwrap();
        drop(db);

        let mut db = open().unwrap();
        let end = Point::Specific(slot, before);
        assert_eq!(db.get_immutable_tip().point, end, "cut at the gap");
        let mut prev = tip.hash;
        for n in 4..=10u8 {
            let slot = SlotNo(tip.slot + u64::from(n));
            db.add_block(make_hash(n), slot, BlockNo(n.into()), prev, vec![0x55, n])
                .unwrap();
            prev = make_hash(n);
        }
        while db.shown().flush_to_immutable_batch_retain(2, 2).unwrap() > 0 {}
        assert_eq!(db.get_immutable_tip().point, end, "nothing was copied");
        for n in 4..=10 {
            assert!(!db.immutable.has_block(&make_hash(n)), "block {n}");
        }
    }

    fn blocks_in(db: &ChainDB) -> (Tip, usize) {
        (db.get_immutable_tip(), db.volatile.len())
    }

    /// The first block to copy must name the ImmutableDB's tip, or genesis when
    /// it is empty. Otherwise nothing is copied, whichever way it is asked for.
    #[test]
    fn a_chain_that_does_not_follow_the_immutable_tip_is_not_copied() {
        for (stored, first_parent, copied) in [
            (true, make_hash(1), Some(5)),
            (true, make_hash(99), None),
            (true, Hash32::ZERO, None),
            (false, Hash32::ZERO, Some(5)),
            (false, make_hash(77), Some(5)),
            (false, make_hash(99), None),
        ] {
            for way in 0..3 {
                let dir = tempfile::tempdir().unwrap();
                let mut db = ChainDB::open_with_genesis_parents(
                    dir.path(),
                    &ImmutableConfig::default(),
                    2,
                    immutable_chunk_size(2),
                    &[make_hash(77)],
                    shelley_body_check,
                )
                .unwrap();
                if stored {
                    db.put_blocks_batch(&[(SlotNo(1), &make_hash(1), BlockNo(1), b"one", false)])
                        .unwrap();
                }
                let mut prev = first_parent;
                for n in 2..=8u8 {
                    let (slot, number) = (SlotNo(n.into()), BlockNo(n.into()));
                    // Past `ChainDB::add_block`, which selects no such chain.
                    db.volatile
                        .add_block(make_hash(n), slot.0, number.0, prev, vec![0x55, n]);
                    prev = make_hash(n);
                }
                let before = blocks_in(&db);
                let result = match way {
                    0 => db.shown().flush_to_immutable(),
                    1 => db.shown().flush_to_immutable_batch(50),
                    _ => db.shown().flush_to_immutable_batch_retain(2, 50),
                };
                match copied {
                    Some(n) => assert_eq!(result.unwrap(), n),
                    None => {
                        let err = result.unwrap_err();
                        assert!(matches!(err, ChainDBError::NotTheNextBlock(_)), "{err}");
                        assert_eq!(blocks_in(&db), before, "nothing has moved");
                    }
                }
            }
        }
    }

    /// Whichever way a block is stored, with no volatile block it is selected
    /// only on top of the ImmutableDB.
    #[test]
    fn every_way_to_store_a_block_asks_for_its_parent() {
        let block = crate::praos_fixtures::numbered(3);
        let decoded = dugite_serialization::decode_block_minimal(&block.cbor).unwrap();
        let view = dugite_consensus::SelectView::of_block(&decoded);
        for (parent, selected) in [(make_hash(1), 1), (make_hash(99), 0)] {
            for way in 0..3 {
                let dir = tempfile::tempdir().unwrap();
                let mut db = ChainDB::open(dir.path()).unwrap();
                db.put_blocks_batch(&[(SlotNo(1), &make_hash(1), BlockNo(2), b"one", false)])
                    .unwrap();
                let (hash, slot, no) = (block.hash, SlotNo(block.slot), BlockNo(3));
                let (cbor, view) = (block.cbor.clone(), view.clone());
                match way {
                    0 => db
                        .add_block(hash, slot, no, parent, cbor)
                        .map(drop)
                        .unwrap(),
                    1 => db
                        .add_block_with_view(hash, slot, no, parent, cbor, view)
                        .map(drop)
                        .unwrap(),
                    _ => db
                        .add_blocks_batch(vec![(hash, slot, no, parent, cbor)])
                        .unwrap(),
                }
                assert!(db.has_block(&hash));
                assert_eq!(db.volatile_selected_chain_count(), selected, "way {way}");
            }
        }
    }

    /// A hole inside the chain: the blocks below it are not copied either, and
    /// a block that is on the chain but not stored is not passed over.
    #[test]
    fn a_hole_in_the_selected_chain_copies_nothing() {
        for lost in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut db =
                ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), 2).unwrap();
            build_chain(&mut db, 9);
            db.shown();
            if lost {
                // The last one to copy: no later block could show the hole.
                db.volatile.lose_block_for_test(&make_hash(7));
            } else {
                db.remove_volatile_block(&make_hash(4));
            }
            let before = blocks_in(&db);
            let err = db.flush_to_immutable().unwrap_err();
            assert!(matches!(err, ChainDBError::NotTheNextBlock(_)), "{err}");
            assert_eq!(blocks_in(&db), before, "nothing has moved");
            // Up to the hole the chain is sound. (A removed block hides those after it.)
            let below = if lost { 6 } else { 3 };
            let copied = db.flush_to_immutable_batch_retain(2, below).unwrap();
            assert_eq!(copied, if lost { 6 } else { 1 });
        }
    }

    fn wal_len(root: &std::path::Path) -> u64 {
        std::fs::metadata(root.join("volatile").join("volatile-wal.bin"))
            .map(|m| m.len())
            .unwrap_or(0)
    }

    fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let dest = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_dir(&entry.path(), &dest);
            } else {
                std::fs::copy(entry.path(), dest).unwrap();
            }
        }
    }

    fn crash_hash(n: u64) -> BlockHeaderHash {
        let mut bytes = [0u8; 32];
        bytes[0..8].copy_from_slice(&n.to_be_bytes());
        BlockHeaderHash::from_bytes(bytes)
    }

    fn flushed_chain_db(path: &std::path::Path) -> ChainDB {
        let mut db = ChainDB::open_with_config(path, &ImmutableConfig::default(), 3).unwrap();
        for i in 1..=10u64 {
            db.add_block(
                crash_hash(i),
                SlotNo(i * 10),
                BlockNo(i),
                crash_hash(i - 1),
                format!("block-{i}").into_bytes(),
            )
            .unwrap();
        }
        assert_eq!(db.shown().flush_to_immutable().unwrap(), 7);
        db
    }

    /// A task that panics while it changes the ChainDB: whoever waits for the lock
    /// gets it with the mark set, and nothing is changed in it any more.
    #[tokio::test]
    async fn a_half_changed_chain_db_is_not_flushed() {
        for panics in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut db =
                ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), 3).unwrap();
            for i in 1..=10u64 {
                let cbor = format!("block-{i}").into_bytes();
                let (hash, prev) = (crash_hash(i), crash_hash(i - 1));
                db.add_block(hash, SlotNo(i * 10), BlockNo(i), prev, cbor)
                    .unwrap();
            }
            let marker = db.immutable_dir().unwrap().join("clean");
            let db = std::sync::Arc::new(SharedChainDb::new(db));

            let (locked, is_locked) = tokio::sync::oneshot::channel();
            let (go, may_go) = tokio::sync::oneshot::channel::<()>();
            let changing = db.clone();
            let task = tokio::spawn(async move {
                let _db = changing.write().await;
                locked.send(()).unwrap();
                may_go.await.unwrap();
                assert!(!panics, "test: while it changes the ChainDB");
            });
            is_locked.await.unwrap();
            // Queued behind the task before it ends.
            let flush = async {
                let mut db = db.write().await;
                let batch = db.shown().flush_to_immutable_batch_retain(8, 50);
                (batch, db.shown().flush_to_immutable_batch(50), db.persist())
            };
            let ((batch, k_deep, persisted), _) = tokio::join!(biased; flush, async {
                go.send(()).unwrap();
            });
            assert_eq!(task.await.is_err(), panics);

            if panics {
                assert!(
                    matches!(batch, Err(ChainDBError::Stopped(StopCause::Panicked))),
                    "{batch:?}"
                );
                assert!(
                    matches!(k_deep, Err(ChainDBError::Stopped(StopCause::Panicked))),
                    "{k_deep:?}"
                );
                assert!(
                    matches!(persisted, Err(ChainDBError::Stopped(StopCause::Panicked))),
                    "{persisted:?}"
                );
            } else {
                assert_eq!((batch.unwrap(), k_deep.unwrap()), (2, 5));
                persisted.unwrap();
            }
            assert_eq!(marker.exists(), !panics);
        }
    }

    /// The open-time prune durably rewrites the WAL, dropping the stale
    /// entries of blocks flushed before the stop. The tail chunk they sit in may
    /// be in the page cache only after a crash, so the open syncs it BEFORE the
    /// prune rewrites (a directory copy cannot model fsync: the order of events
    /// is the proof).
    #[test]
    fn open_syncs_the_tail_chunk_before_the_prune_rewrites_the_wal() {
        let dir = tempfile::tempdir().unwrap();
        let db = flushed_chain_db(dir.path());
        drop(db);
        crate::immutable_db::test_events::take();
        let reopened =
            ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), 3).unwrap();
        let events = crate::immutable_db::test_events::take();
        drop(reopened);
        let sync = events.iter().position(|e| *e == "tail_sync");
        let rewrite = events.iter().position(|e| *e == "wal_rewrite");
        assert!(
            rewrite.is_some(),
            "the prune must rewrite the WAL: {events:?}"
        );
        assert!(
            sync.is_some() && sync < rewrite,
            "the tail must be synced before the prune: {events:?}"
        );
    }

    /// A real handle whose sync fails: every WAL rewrite refuses, through the
    /// ChainDB API, and nothing is mutated or stored after it. When the sync works
    /// again, the next start makes the same calls.
    #[test]
    fn failing_immutable_sync_refuses_every_wal_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = flushed_chain_db(dir.path());
        db.immutable
            .durability_handle()
            .fail_sync
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let before = std::fs::read(dir.path().join("volatile").join("volatile-wal.bin")).unwrap();
        let blocks = db.volatile_block_count();

        db.compact_volatile_wal();
        assert!(db
            .remove_volatile_blocks_durable(&[crash_hash(10)])
            .is_err());
        db.clear_volatile();
        db.set_volatile_wal_compaction_slack(0);
        db.add_block(
            crash_hash(11),
            SlotNo(110),
            BlockNo(11),
            crash_hash(10),
            b"block-11".to_vec(),
        )
        .unwrap_err();

        let after = std::fs::read(dir.path().join("volatile").join("volatile-wal.bin")).unwrap();
        assert_eq!(after, before, "the log is not touched");
        assert_eq!(db.volatile_block_count(), blocks, "memory untouched");

        db.immutable
            .durability_handle()
            .fail_sync
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(db
            .remove_volatile_blocks_durable(&[crash_hash(10)])
            .is_err());
        drop(db);
        let mut db = ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), 3).unwrap();
        assert_eq!(db.get_tip_info().unwrap().1, crash_hash(10));
        db.remove_volatile_blocks_durable(&[crash_hash(10)])
            .unwrap();
        let healed = std::fs::read(dir.path().join("volatile").join("volatile-wal.bin")).unwrap();
        assert!(healed.len() < after.len(), "the rewrite goes through");
    }

    /// The first block of a chain has number 0. With the tip at number k it is more than k
    /// deep, k blocks follow it, and it is copied. Not before.
    #[test]
    fn block_zero_is_copied_when_k_blocks_follow_it() {
        const K: u64 = 3;
        let dir = tempfile::tempdir().unwrap();
        let mut db =
            ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), K as usize).unwrap();
        let mut prev = Hash32::ZERO;
        for number in 0..=K {
            assert_eq!(
                db.shown().flush_to_immutable().unwrap(),
                0,
                "before block {number}"
            );
            let hash = crash_hash(number + 1);
            let cbor = format!("block-{hash}").into_bytes();
            db.add_block(hash, SlotNo(number * 10 + 1), BlockNo(number), prev, cbor)
                .unwrap();
            prev = hash;
        }
        assert_eq!(db.shown().flush_to_immutable().unwrap(), 1);
        let tip = db.get_immutable_tip_point();
        assert_eq!(tip, Some(Point::Specific(SlotNo(1), crash_hash(1))));
        assert_eq!(db.volatile_selected_chain_count(), K as usize);
        assert_eq!(db.shown().flush_to_immutable().unwrap(), 0, "no more");
    }

    /// A block that was never selected, here one with an unknown parent, stays
    /// while nothing has been copied: only a copy schedules a garbage collection,
    /// as in cardano-node. The one after the first copy deletes it.
    #[test]
    fn a_block_that_was_never_selected_goes_after_the_first_copy() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), 2).unwrap();
        let add = |db: &mut ChainDB, n: u64, hash: Hash32, prev| {
            let cbor = format!("block-{hash}").into_bytes();
            db.add_block(hash, SlotNo(n * 10), BlockNo(n), prev, cbor)
                .unwrap();
        };
        let lost = crash_hash(102);
        add(&mut db, 1, crash_hash(1), Hash32::ZERO);
        add(&mut db, 2, lost, crash_hash(101));
        add(&mut db, 2, crash_hash(2), crash_hash(1));
        assert_eq!(
            db.shown().flush_to_immutable().unwrap(),
            0,
            "control: at most k"
        );
        db.expire_gc_schedule_for_test();
        assert!(!db.gc_volatile_is_due());
        assert_eq!(db.gc_volatile(), 0);
        assert!(db.has_block(&lost));

        for n in 3..=5 {
            add(&mut db, n, crash_hash(n), crash_hash(n - 1));
        }
        assert_eq!(db.shown().flush_to_immutable().unwrap(), 3);
        assert_eq!(db.gc_volatile(), 0, "not before the delay");
        db.expire_gc_schedule_for_test();
        assert_eq!(db.gc_volatile(), 1);
        assert!(!db.has_block(&lost));
        assert_eq!(db.tip_slot(), SlotNo(50));
    }

    /// GC by slot deletes a fork the ImmutableDB has passed, and leaves the WAL
    /// alone: the flushed blocks are durable nowhere else yet. The open after a
    /// crash loses no block of our chain. A compaction makes the flushed blocks
    /// durable first, and then the fork stays deleted.
    #[test]
    fn gc_volatile_deletes_old_forks_and_loses_no_flushed_block() {
        for compact in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let image = tempfile::tempdir().unwrap();
            let mut db =
                ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), 3).unwrap();
            let mut add = |hash, slot, block_no, prev| {
                let cbor = format!("block-{block_no}-{slot}").into_bytes();
                db.add_block(hash, SlotNo(slot), BlockNo(block_no), prev, cbor)
                    .unwrap();
            };
            for i in 1..=10u64 {
                add(crash_hash(i), i * 10, i, crash_hash(i - 1));
            }
            // Forks before, at and after the coming immutable tip (block 7).
            let (old, same, young) = (crash_hash(105), crash_hash(107), crash_hash(108));
            add(old, 45, 5, crash_hash(4));
            add(same, 70, 7, crash_hash(6));
            add(young, 75, 8, crash_hash(7));
            assert_eq!(db.shown().flush_to_immutable().unwrap(), 7);
            assert!(!db.gc_volatile_is_due());
            assert_eq!(db.gc_volatile(), 0, "not before the delay");
            assert!(db.has_block(&old));

            db.expire_gc_schedule_for_test();
            assert!(db.gc_volatile_is_due());
            let before = wal_len(dir.path());
            assert_eq!(db.gc_volatile(), 1);
            assert_eq!(wal_len(dir.path()), before, "the WAL is not rewritten");
            assert!(!db.has_block(&old));
            assert!(db.has_block(&same) && db.has_block(&young));
            if compact {
                db.compact_volatile_wal();
                assert!(wal_len(dir.path()) < before);
            }

            copy_dir(dir.path(), &image.path().join("db"));
            drop(db);
            let reopened =
                ChainDB::open_with_config(&image.path().join("db"), &ImmutableConfig::default(), 3)
                    .unwrap();
            for i in 1..=10u64 {
                assert!(
                    reopened.get_block(&crash_hash(i)).unwrap().is_some(),
                    "block {i} lost across the crash"
                );
            }
            assert!(reopened.has_block(&young));
            // Without the compaction the ImmutableDB lost its unsynced blocks,
            // so the fork is above its tip again, and kept until the next GC.
            assert!(!(compact && reopened.has_block(&old)));
        }
    }

    /// `clear_volatile` truncates the WAL: the flushed blocks must be durable
    /// in the ImmutableDB first, and the truncation must happen.
    #[test]
    fn clear_volatile_syncs_flushed_blocks_before_truncating_the_wal() {
        let dir = tempfile::tempdir().unwrap();
        let image = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), 3).unwrap();
        for i in 1..=10u64 {
            db.add_block(
                crash_hash(i),
                SlotNo(i * 10),
                BlockNo(i),
                crash_hash(i - 1),
                format!("block-{i}").into_bytes(),
            )
            .unwrap();
        }
        assert_eq!(db.shown().flush_to_immutable().unwrap(), 7);
        assert!(wal_len(dir.path()) > 0);
        db.clear_volatile();
        assert_eq!(wal_len(dir.path()), 0, "the WAL must have been truncated");
        copy_dir(dir.path(), &image.path().join("db"));
        drop(db);
        let reopened =
            ChainDB::open_with_config(&image.path().join("db"), &ImmutableConfig::default(), 3)
                .unwrap();
        // The volatile blocks (8..=10) were cleared by request; the flushed
        // ones must survive.
        for i in 1..=7u64 {
            assert!(
                reopened.get_block(&crash_hash(i)).unwrap().is_some(),
                "block {i} lost across the crash"
            );
        }
    }
}
