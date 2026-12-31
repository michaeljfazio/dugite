//! LSM-tree backed UTxO set using `dugite-lsm`.
//!
//! Replaces the in-memory `HashMap<TransactionInput, TransactionOutput>` with an
//! on-disk LSM tree, dramatically reducing memory usage for large UTxO sets
//! (e.g., mainnet with ~20M entries). Matches Haskell cardano-node's UTxO-HD design.
//!
//! Key encoding: TransactionInput → 36 bytes (32-byte tx_hash + 4-byte index BE)
//! Value encoding: TransactionOutput → bincode serialization, including a
//! native reference script's original bytes (`ScriptRef::NativeScript`'s
//! `raw_cbor`).
//!
//! # Schema version
//!
//! The layout is versioned by [`UTXO_STORE_SCHEMA_VERSION`], recorded in
//! a [`SCHEMA_FILE`] marker in the store's root directory. A store created
//! before the marker existed (schema 1: a native reference script was stored
//! without its original bytes) has none.
//! [`UtxoStore::check_schema`] rejects a store whose marker is absent or
//! different, so old values are never read as the new layout: the node wipes
//! such a store and replays (see `Node::utxo_store_schema_is_current` in dugite-node).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
#[cfg(test)]
use tempfile::TempDir;

use dugite_lsm::{Key, LsmConfig, LsmTree, ReadView, Value};
use dugite_primitives::address::Address;
use dugite_primitives::hash::TransactionHash;
use dugite_primitives::transaction::{TransactionInput, TransactionOutput};
use dugite_primitives::value::Lovelace;
use tracing::{debug, info};

use crate::utxo::{UtxoError, UtxoLookup};

/// The first file system or data error a [`UtxoStore`] met. The store is not
/// used again after it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("UTxO store {operation} failed: {error}")]
pub struct UtxoStoreFailure {
    /// What the store was asked for.
    pub operation: &'static str,
    /// The error, as text.
    pub error: String,
    /// No space, or no quota, is left on the disk.
    pub disk_full: bool,
    /// The process, or the system, has no file handle left.
    pub out_of_file_handles: bool,
}

type FailureHook = Arc<dyn Fn(&UtxoStoreFailure) + Send + Sync>;

/// The first failure of a store and who is told about it: one for the store and all its
/// read views, so a read that fails in a view stops the store and the node as well.
#[derive(Default)]
struct Failures {
    first: OnceLock<UtxoStoreFailure>,
    /// Locked while `first` is set and while the hook is, so that a hook is told exactly
    /// once whichever comes first. Not held while the hook runs.
    hook: parking_lot::Mutex<Option<FailureHook>>,
}

impl Failures {
    fn on_failure(&self, hook: FailureHook) {
        let failure = {
            let mut slot = self.hook.lock();
            *slot = Some(hook.clone());
            self.first.get()
        };
        if let Some(failure) = failure {
            hook(failure);
        }
    }

    /// Note that `operation` failed, and return the first failure.
    fn failed(&self, operation: &'static str, e: &dugite_lsm::Error) -> UtxoStoreFailure {
        self.note(UtxoStoreFailure {
            operation,
            error: e.to_string(),
            disk_full: e.is_disk_full(),
            out_of_file_handles: e.is_out_of_file_handles(),
        })
    }

    /// Keep `failure` if it is the first one, tell the hook, and return the
    /// first one.
    fn note(&self, failure: UtxoStoreFailure) -> UtxoStoreFailure {
        let mut first = false;
        let (failure, hook) = {
            let hook = self.hook.lock();
            let failure = self.first.get_or_init(|| {
                first = true;
                failure
            });
            (failure, hook.clone())
        };
        if let (true, Some(hook)) = (first, hook) {
            hook(failure);
        }
        failure.clone()
    }

    fn assert_usable(&self) {
        if let Some(failure) = self.first.get() {
            panic!("FATAL: the UTxO store is not used after a failure: {failure}");
        }
    }

    /// The value of a tree operation, or a panic. See "Failures" at [`UtxoStore`].
    fn or_stop<T>(&self, operation: &'static str, result: Result<T, dugite_lsm::Error>) -> T {
        result.unwrap_or_else(|e| {
            self.failed(operation, &e);
            panic!("FATAL: UtxoStore {operation} failed: {e}");
        })
    }

    /// The entry of the store is unreadable: a panic, as for a failed read.
    fn stop_undecodable(&self, operation: &'static str, error: String) -> ! {
        self.note(UtxoStoreFailure {
            operation,
            error: error.clone(),
            disk_full: false,
            out_of_file_handles: false,
        });
        panic!("FATAL: UtxoStore {operation} failed: {error}");
    }

    /// The output stored for `input`, or a panic.
    fn decode_or_stop(
        &self,
        operation: &'static str,
        input: &TransactionInput,
        value: &Value,
    ) -> TransactionOutput {
        decode_value(value).unwrap_or_else(|e| {
            let (tx, index) = (&input.transaction_id, input.index);
            self.stop_undecodable(
                operation,
                format!("the stored output {tx}#{index} does not decode: {e}"),
            )
        })
    }
}

/// LSM-tree backed UTxO set.
///
/// Stores UTxO entries on disk via `dugite-lsm`, with an in-memory address
/// index for efficient address-based queries (N2C LocalStateQuery).
///
/// # Failures
///
/// A read or write that fails must not be answered as "no such UTxO", nor
/// leave a set that lacks a change. Reads and block changes have no error in
/// their result, so they panic, as the exception of cardano-node's LSM tables
/// unwinds through its ledger; `flush` and `save_snapshot` return the error.
/// A panic ends only the task it happens in. So the first failure is also kept
/// ([`Self::failure`]) and given to the hook set with [`Self::on_failure`],
/// with which the node stops itself, and from then on every operation fails:
/// nothing that is still running can read, change or save the store.
///
/// An entry whose key or value does not decode is such a failure too: it is in
/// the set, and nothing can say what it is. A store in an older value layout
/// does not get that far, as opening it is refused (see [`Self::check_schema`]).
pub struct UtxoStore {
    tree: LsmTree,
    path: PathBuf,
    /// Number of live UTxO entries (tracked in-memory for O(1) len()).
    count: usize,
    /// Secondary index: address → set of TransactionInputs at that address.
    /// Kept in-memory, rebuilt from LSM scan on startup.
    /// Uses HashSet for O(1) insert and remove (Vec::retain was O(n) per remove,
    /// causing quadratic degradation on addresses with many UTxOs).
    address_index: HashMap<Address, HashSet<TransactionInput>>,
    /// When false, address index operations are skipped (for fast replay).
    indexing_enabled: bool,
    /// See [`Self::full_scans`].
    full_scans: AtomicU64,
    /// The first failure, of the store or of one of its views.
    failures: Arc<Failures>,
    /// Owned temporary directory for test-only stores created via `new_temp()`.
    /// Holding this here ensures the directory is cleaned up when the store is
    /// dropped, rather than being leaked via `std::mem::forget`.
    #[cfg(test)]
    _temp_dir: Option<TempDir>,
}

/// The UTxO set as it was when [`UtxoStore::read_view`] was called.
///
/// Blocks applied to the store afterwards do not change it, and it never waits
/// for them, not even for a compaction. Like the store, it panics on a read
/// error, and on an entry that does not decode, rather than answer that an
/// output does not exist. Such a failure is the store's: it is kept, the hook is
/// told, and neither the store nor any view of it is used again.
pub struct UtxoReadView {
    view: ReadView,
    failures: Arc<Failures>,
}

impl std::fmt::Debug for UtxoReadView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UtxoReadView").finish_non_exhaustive()
    }
}

impl UtxoLookup for UtxoReadView {
    fn lookup(&self, input: &TransactionInput) -> Option<TransactionOutput> {
        let value = self.view().get(&encode_key(input));
        self.failures
            .or_stop("lookup get", value)
            .map(|value| self.failures.decode_or_stop("lookup", input, &value))
    }

    fn contains(&self, input: &TransactionInput) -> bool {
        let value = self.view().get(&encode_key(input));
        self.failures.or_stop("contains get", value).is_some()
    }
}

impl UtxoReadView {
    fn view(&self) -> &ReadView {
        self.failures.assert_usable();
        &self.view
    }

    /// Every entry of the view, in ascending order of `(transaction id, index)`: the key
    /// is the id followed by the index in big-endian, so the store's key order is the
    /// order of `TxIn`.
    ///
    /// Read in 256 parts by the first byte of the id, as [`UtxoStore::scan_all`] does, so
    /// that only one part is in memory at a time. Nothing waits for it: blocks are applied
    /// to the store while it runs. The scan ends when `f` answers `false`.
    ///
    /// # Panics
    ///
    /// On a read error and on an entry that does not decode, as the store does: a scan
    /// that left an entry out would answer with a short UTxO set.
    pub fn scan_while<F>(&self, mut f: F)
    where
        F: FnMut(TransactionInput, TransactionOutput) -> bool,
    {
        let mut from = [0x00u8; KEY_SIZE];
        let mut to = [0xFFu8; KEY_SIZE];
        for prefix in 0u8..=255 {
            from[0] = prefix;
            to[0] = prefix;
            let entries = self
                .view()
                .range(&Key::from(&from[..]), &Key::from(&to[..]));
            let entries = self.failures.or_stop("scan range", entries);
            for (key, value) in entries {
                let Some(input) = decode_key(&key) else {
                    self.failures.stop_undecodable(
                        "scan",
                        format!("a stored key has {} bytes", key.as_ref().len()),
                    )
                };
                let output = self.failures.decode_or_stop("scan", &input, &value);
                if !f(input, output) {
                    return;
                }
            }
        }
    }
}

// Key encoding: 32-byte tx_hash + 4-byte index (big-endian)
const KEY_SIZE: usize = 36;

#[inline]
fn encode_key(input: &TransactionInput) -> Key {
    let mut buf = [0u8; KEY_SIZE];
    buf[..32].copy_from_slice(input.transaction_id.as_bytes());
    buf[32..36].copy_from_slice(&input.index.to_be_bytes());
    Key::from(&buf[..])
}

/// Decode a raw LSM key back into a [`TransactionInput`].
///
/// Returns `None` if `key` is shorter than [`KEY_SIZE`]: a well-formed store
/// never holds such a key, and the caller treats it as a failure of the store.
#[inline]
fn decode_key(key: &Key) -> Option<TransactionInput> {
    let bytes = key.as_ref();
    if bytes.len() < KEY_SIZE {
        return None;
    }
    let mut hash_bytes = [0u8; 32];
    hash_bytes.copy_from_slice(&bytes[..32]);
    let index = u32::from_be_bytes([bytes[32], bytes[33], bytes[34], bytes[35]]);
    Some(TransactionInput {
        transaction_id: TransactionHash::from_bytes(hash_bytes),
        index,
    })
}

/// Layout version of this store: of its values, and of the files they are in.
///
/// * 1 (implicit, no marker file): bincode of `TransactionOutput` with
///   `ScriptRef::NativeScript` holding the script tree only.
/// * 2: `ScriptRef::NativeScript` also holds the script's original bytes
///   (#1275), which its hash and its reference-script fee are taken over.
/// * 3: the threshold of a native `n of k` script is an `i64`, not a `u32`
///   (#1163): a v2 value holding such a script would mis-deserialize.
/// * 4: every run has a file with the checksums of its other files, and the
///   manifest and a snapshot's metadata end in one. An older store has none, and
///   adding them would declare damage that is already there to be good.
pub const UTXO_STORE_SCHEMA_VERSION: u32 = 4;

/// Marker file in the store root holding [`UTXO_STORE_SCHEMA_VERSION`].
pub const SCHEMA_FILE: &str = "UTXO_SCHEMA_VERSION";

/// The temporary file [`SCHEMA_FILE`] is written to before it is renamed into
/// place.
const SCHEMA_TMP_FILE: &str = "UTXO_SCHEMA_VERSION.tmp";

#[inline]
fn encode_value(output: &TransactionOutput) -> Value {
    let data = bincode::serialize(output).expect("TransactionOutput serialization should not fail");
    Value::from(&data[..])
}

#[inline]
fn decode_value(value: &Value) -> Result<TransactionOutput, bincode::Error> {
    bincode::deserialize(value.as_ref())
}

/// LSM configuration for the UTxO store.
fn utxo_lsm_config() -> LsmConfig {
    LsmConfig {
        memtable_size: 128 * 1024 * 1024,    // 128 MB write buffer
        block_cache_size: 256 * 1024 * 1024, // 256 MB read cache
        bloom_filter_bits_per_key: 10,
        ..LsmConfig::default()
    }
}

impl UtxoStore {
    /// Private constructor used by `open`, `open_with_config`, and
    /// `open_from_snapshot` to build a `UtxoStore` from an already-opened
    /// `LsmTree`.  Centralises the cfg(test) guard on `_temp_dir` so that
    /// individual struct literals do not need to be duplicated across
    /// compilation configurations.
    fn from_tree(tree: LsmTree, path: PathBuf) -> Self {
        UtxoStore {
            tree,
            path,
            count: 0,
            address_index: HashMap::new(),
            indexing_enabled: true,
            full_scans: AtomicU64::new(0),
            failures: Default::default(),
            #[cfg(test)]
            _temp_dir: None,
        }
    }

    /// Check that the store at `path` holds values in the current layout.
    ///
    /// * No directory, or an empty one: `Ok(())` (a new store is created in
    ///   the current layout).
    /// * A marker naming [`UTXO_STORE_SCHEMA_VERSION`]: `Ok(())`.
    /// * Anything else, including an existing store with no marker (every
    ///   store written before the marker existed): `Err(SchemaMismatch)`.
    ///   Reading such a store would decode every value as the wrong layout.
    pub fn check_schema(path: impl AsRef<Path>) -> Result<(), UtxoStoreError> {
        let path = path.as_ref();
        if Self::is_new_store_dir(path)? {
            return Ok(());
        }
        let found = match std::fs::read_to_string(path.join(SCHEMA_FILE)) {
            Ok(text) => Some(text.trim().to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(UtxoStoreError::Io(e)),
        };
        if found.as_deref() == Some(UTXO_STORE_SCHEMA_VERSION.to_string().as_str()) {
            Ok(())
        } else {
            Err(UtxoStoreError::SchemaMismatch {
                path: path.to_path_buf(),
                found: found.unwrap_or_else(|| "none (schema 1)".to_string()),
                expected: UTXO_STORE_SCHEMA_VERSION,
            })
        }
    }

    /// True when `path` does not exist, is empty, or holds nothing but the
    /// marker's temporary file: [`Self::prepare_dir`] writes that file first,
    /// so a directory holding only it was left by a crash before the rename,
    /// and nothing was ever written to the tree.
    pub fn is_new_store_dir(path: &Path) -> Result<bool, UtxoStoreError> {
        match std::fs::read_dir(path) {
            Ok(entries) => {
                for entry in entries {
                    if entry?.file_name() != SCHEMA_TMP_FILE {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(e) => Err(UtxoStoreError::Io(e)),
        }
    }

    /// Verify the schema of the store at `path` (see [`Self::check_schema`]),
    /// or create the directory with a current marker when it is new.
    fn prepare_dir(path: &Path) -> Result<(), UtxoStoreError> {
        if !Self::is_new_store_dir(path)? {
            return Self::check_schema(path);
        }
        std::fs::create_dir_all(path)?;
        // Written before the tree, so no value can exist without a marker, and
        // made durable first: file contents, then the rename, then the
        // directory entry. A crash leaves the store directory empty, holding
        // only the temporary file (both a new store next time, see
        // `is_new_store_dir`), or holding a complete marker.
        let tmp = path.join(SCHEMA_TMP_FILE);
        {
            use std::io::Write;
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(format!("{UTXO_STORE_SCHEMA_VERSION}\n").as_bytes())?;
            dugite_lsm::fsync::sync_file(&file)?;
        }
        std::fs::rename(&tmp, path.join(SCHEMA_FILE))?;
        dugite_lsm::fsync::sync_dir(path)?;
        // The store directory's own entry, when `create_dir_all` made it.
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            dugite_lsm::fsync::sync_dir(parent)?;
        }
        Ok(())
    }

    /// Fail with a lock error when a live session holds the store at `path`,
    /// without opening, creating or changing anything.
    pub fn check_not_locked(path: impl AsRef<Path>) -> Result<(), UtxoStoreError> {
        Ok(dugite_lsm::check_unlocked(path.as_ref())?)
    }

    /// Hold the store's session lock, if it has one, until the returned guard
    /// is dropped: for a caller that moves or deletes the store and must keep
    /// everyone else out meanwhile. `None` when no lock file exists (nothing
    /// can hold it; none is created). Fails like [`Self::check_not_locked`].
    pub fn hold_lock(path: impl AsRef<Path>) -> Result<Option<UtxoStoreLock>, UtxoStoreError> {
        Ok(dugite_lsm::SessionLock::acquire_existing(path.as_ref())?.map(UtxoStoreLock))
    }

    /// Open or create a UTxO store at the given path.
    ///
    /// Fails with [`UtxoStoreError::SchemaMismatch`] for a store written in an
    /// older value layout.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, UtxoStoreError> {
        let path = path.as_ref().to_path_buf();
        Self::prepare_dir(&path)?;
        let tree = LsmTree::open(&path, utxo_lsm_config())?;
        Ok(Self::from_tree(tree, path))
    }

    /// Open or create a UTxO store with custom LSM configuration.
    ///
    /// `memtable_size_mb`, `block_cache_size_mb`, and `bloom_filter_bits_per_key`
    /// override the defaults from `utxo_lsm_config()`.
    pub fn open_with_config(
        path: impl AsRef<Path>,
        memtable_size_mb: u64,
        block_cache_size_mb: u64,
        bloom_filter_bits_per_key: u32,
    ) -> Result<Self, UtxoStoreError> {
        let path = path.as_ref().to_path_buf();
        Self::prepare_dir(&path)?;
        let config = LsmConfig {
            memtable_size: memtable_size_mb as usize * 1024 * 1024,
            block_cache_size: block_cache_size_mb as usize * 1024 * 1024,
            bloom_filter_bits_per_key: bloom_filter_bits_per_key as usize,
            ..LsmConfig::default()
        };
        let tree = LsmTree::open(&path, config)?;
        Ok(Self::from_tree(tree, path))
    }

    /// Open a UTxO store from a persistent snapshot.
    ///
    /// The snapshot lives inside the store directory, so the store's marker
    /// describes it: a store without a current marker is rejected.
    pub fn open_from_snapshot(
        path: impl AsRef<Path>,
        snapshot_name: &str,
    ) -> Result<Self, UtxoStoreError> {
        let path = path.as_ref().to_path_buf();
        Self::check_schema(&path)?;
        let tree = LsmTree::open_snapshot(&path, snapshot_name)?;
        // count and address_index will be populated by the caller via
        // count_entries() / rebuild_address_index().
        Ok(Self::from_tree(tree, path))
    }

    /// Open a persistent snapshot of the store for READING ONLY.
    ///
    /// Unlike [`Self::open_from_snapshot`] this does not replace the store's
    /// live state with the snapshot's: nothing under `path` is created,
    /// linked, wiped or written, so the store a node will resume from is left
    /// as it was. Every write on the returned store panics (the same policy as
    /// a failed write on a writable one).
    ///
    /// The schema marker is checked as for a writable open. A store directory
    /// that does not exist is refused (`SnapshotNotFound`), where
    /// `open_from_snapshot` would create it.
    pub fn open_from_snapshot_read_only(
        path: impl AsRef<Path>,
        snapshot_name: &str,
    ) -> Result<Self, UtxoStoreError> {
        let path = path.as_ref().to_path_buf();
        Self::check_schema(&path)?;
        let tree = LsmTree::open_snapshot_read_only(&path, snapshot_name)?;
        Ok(Self::from_tree(tree, path))
    }

    /// Create an in-memory UTxO store backed by a temporary directory.
    /// Useful for tests.
    ///
    /// The `TempDir` is stored in the returned `UtxoStore` and is cleaned up
    /// automatically when the store is dropped. Previously this used
    /// `std::mem::forget`, which leaked the directory and its contents on the
    /// host filesystem for the lifetime of the process.
    #[cfg(test)]
    pub fn new_temp() -> Result<Self, UtxoStoreError> {
        let dir = tempfile::tempdir().map_err(UtxoStoreError::Io)?;
        let path = dir.path().to_path_buf();
        Self::prepare_dir(&path)?;
        let tree = LsmTree::open(&path, LsmConfig::default())?;
        Ok(UtxoStore {
            tree,
            path,
            count: 0,
            address_index: HashMap::new(),
            indexing_enabled: true,
            full_scans: AtomicU64::new(0),
            failures: Default::default(),
            _temp_dir: Some(dir),
        })
    }

    /// Call `hook` at the first failure, on the thread that meets it, or now
    /// when there has been one.
    pub fn on_failure(&mut self, hook: impl Fn(&UtxoStoreFailure) + Send + Sync + 'static) {
        self.failures.on_failure(Arc::new(hook));
    }

    /// The first failure, after which the store is not used again.
    pub fn failure(&self) -> Option<&UtxoStoreFailure> {
        self.failures.first.get()
    }

    /// The tree, for an operation that has no error in its result.
    fn tree(&self) -> &LsmTree {
        self.failures.assert_usable();
        &self.tree
    }

    /// See [`Self::tree`].
    fn tree_mut(&mut self) -> &mut LsmTree {
        self.failures.assert_usable();
        &mut self.tree
    }

    /// See [`Failures::or_stop`].
    fn or_stop<T>(&self, operation: &'static str, result: Result<T, dugite_lsm::Error>) -> T {
        self.failures.or_stop(operation, result)
    }

    /// See [`Failures::decode_or_stop`].
    fn decode_or_stop(
        &self,
        operation: &'static str,
        input: &TransactionInput,
        value: &Value,
    ) -> TransactionOutput {
        self.failures.decode_or_stop(operation, input, value)
    }

    /// Number of UTxO entries.
    pub fn len(&self) -> usize {
        self.count
    }

    /// Whether the store is empty.
    ///
    /// Reads the maintained count, which is 0 on a freshly opened store until
    /// [`Self::count_entries`] runs. Use [`Self::holds_entries`] to ask the
    /// tree itself.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Whether the tree holds at least one entry, whatever the maintained
    /// count says.
    pub fn holds_entries(&self) -> bool {
        let from = Key::from(&[0x00u8; KEY_SIZE][..]);
        let to = Key::from(&[0xFFu8; KEY_SIZE][..]);
        // A run that cannot be read must not answer "empty" (the same rule as
        // a failed `get`): the node would replay over it.
        self.or_stop("range scan", self.tree().range(&from, &to))
            .next()
            .is_some()
    }

    /// Number of addresses in the secondary index.
    pub fn address_index_size(&self) -> usize {
        self.address_index.len()
    }

    /// Enable or disable address index maintenance.
    pub fn set_indexing_enabled(&mut self, enabled: bool) {
        self.indexing_enabled = enabled;
    }

    /// Look up a UTxO by input reference.
    ///
    /// # Panics
    ///
    /// Panics on an LSM read error, and on a value that does not decode.
    /// Silently mapping either to `None` here would make an existing UTxO look absent to callers (e.g. a
    /// false `InputNotFound` during validation) — crash-don't-diverge, same
    /// policy as `insert`/`delete`.
    pub fn lookup(&self, input: &TransactionInput) -> Option<TransactionOutput> {
        let key = encode_key(input);
        self.or_stop("lookup get", self.tree().get(&key))
            .map(|value| self.decode_or_stop("lookup", input, &value))
    }

    /// The set as it is now, to read while blocks are applied to the store.
    /// Nothing is copied.
    pub fn read_view(&self) -> UtxoReadView {
        UtxoReadView {
            view: self.or_stop("read view", self.tree().read_view()),
            failures: self.failures.clone(),
        }
    }

    /// The inputs the address index has for `address`, copied; no output is read. Empty
    /// when indexing is off. For a reader that takes these and a [`Self::read_view`]
    /// under one lock and reads the outputs from the view after releasing it.
    pub fn inputs_at_address(&self, address: &Address) -> Vec<TransactionInput> {
        self.address_index
            .get(address)
            .map(|inputs| inputs.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// List every `(input, output)` pair whose output address matches `addr`.
    ///
    /// Backed by the secondary `address_index` HashMap when indexing is
    /// enabled; returns an empty Vec otherwise. The address index is
    /// rebuilt from a fresh snapshot via `rebuild_address_index()`.
    ///
    /// Issue #672 — `QueryService.SearchUtxos` follow-up.
    pub fn outputs_for_address(
        &self,
        addr: &Address,
    ) -> Vec<(TransactionInput, TransactionOutput)> {
        let Some(inputs) = self.address_index.get(addr) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(inputs.len());
        for input in inputs {
            if let Some(output) = self.lookup(input) {
                out.push((input.clone(), output));
            }
        }
        out
    }

    /// Insert a new UTxO entry.
    ///
    /// # Panics
    ///
    /// Panics if the LSM tree insert fails. A missing UTxO entry causes
    /// unrecoverable ledger state divergence — it is better to crash and
    /// restart than to silently lose UTxO data.
    pub fn insert(&mut self, input: TransactionInput, output: TransactionOutput) {
        let key = encode_key(&input);
        let value = encode_value(&output);
        let written = self.tree_mut().insert(&key, &value);
        self.or_stop("insert", written);
        if self.indexing_enabled {
            self.address_index
                .entry(output.address.clone())
                .or_default()
                .insert(input);
        }
        self.count += 1;
    }

    /// Remove a UTxO (mark as spent). Returns the removed output if found.
    ///
    /// Performs a single LSM `get` followed by a `delete` when the key exists.
    /// When indexing is disabled (replay mode) the returned `Option` is always
    /// `None` — callers that need the removed output must use `remove()` only
    /// when indexing is enabled (at-tip mode).  Callers that do not need the
    /// value (e.g., `rollback_transaction` output cleanup, Byron spent inputs)
    /// may call `remove_fast` to skip even the get.
    ///
    /// # Panics
    ///
    /// Panics if the initial LSM `get` returns an error. Treating a read
    /// error the same as "not found" would skip the tombstone write below
    /// and silently resurrect a spent UTxO on the next lookup —
    /// crash-don't-diverge.
    pub fn remove(&mut self, input: &TransactionInput) -> Option<TransactionOutput> {
        let key = encode_key(input);

        // Single LSM get — the only lookup required.
        let value = self.or_stop("remove get", self.tree().get(&key))?;
        let output = self.decode_or_stop("remove", input, &value);

        // Key exists; write tombstone.
        let deleted = self.tree_mut().delete(&key);
        self.or_stop("delete", deleted);
        self.count = self.count.saturating_sub(1);

        // Update address index (only when enabled).
        if self.indexing_enabled {
            if let Some(inputs) = self.address_index.get_mut(&output.address) {
                inputs.remove(input); // O(1) HashSet remove
                if inputs.is_empty() {
                    self.address_index.remove(&output.address);
                }
            }
        }

        Some(output)
    }

    /// Remove a UTxO without reading its value first.
    ///
    /// This is a fast-path for callers that already know the key exists (e.g.
    /// after a `contains()` check) and do not need the removed output value.
    /// It skips the `get` entirely and writes a tombstone directly, then
    /// decrements the counter.  The address index is NOT updated — only call
    /// this when `indexing_enabled` is `false`.
    ///
    /// # Safety invariant
    ///
    /// The caller must guarantee the key exists in the store.  If the key does
    /// not exist the count will underflow (saturating to 0), but no data
    /// corruption occurs because a tombstone for a missing key is a no-op in
    /// LSM semantics.
    fn remove_fast(&mut self, input: &TransactionInput) {
        debug_assert!(
            !self.indexing_enabled,
            "remove_fast must only be called when indexing is disabled"
        );
        let key = encode_key(input);
        let deleted = self.tree_mut().delete(&key);
        self.or_stop("delete", deleted);
        self.count = self.count.saturating_sub(1);
    }

    /// Check if a UTxO exists.
    ///
    /// # Panics
    ///
    /// Panics on an LSM read error rather than reporting `false`. Mapping a
    /// read error to "not found" here would surface as a false
    /// `InputNotFound` during validation — crash-don't-diverge.
    pub fn contains(&self, input: &TransactionInput) -> bool {
        let key = encode_key(input);
        self.or_stop("contains get", self.tree().get(&key))
            .is_some()
    }

    /// Apply a transaction: consume inputs, produce outputs.
    ///
    /// When indexing is enabled (at-tip mode) each input is looked up once to
    /// validate existence and update the address index.
    ///
    /// When indexing is disabled (replay mode) inputs are validated with a
    /// single `get` per input and then deleted without a second lookup, halving
    /// the LSM reads compared with the old `contains()` + `remove()` pattern.
    pub fn apply_transaction(
        &mut self,
        tx_hash: &TransactionHash,
        inputs: &[TransactionInput],
        outputs: &[TransactionOutput],
    ) -> Result<(), UtxoError> {
        if self.indexing_enabled {
            // At-tip mode: validate all inputs first (atomic check), then apply.
            // We must check all before modifying so that a partially-applied
            // transaction is not possible if an error is returned.
            for input in inputs {
                if !self.contains(input) {
                    return Err(UtxoError::InputNotFound(input.clone()));
                }
            }
            // `remove()` performs one LSM get + one delete.  The `contains()`
            // above was a separate get, so this is still 2 lookups per input
            // in at-tip mode — required for atomicity (check-before-modify).
            for input in inputs {
                self.remove(input);
            }
        } else {
            // Replay mode (indexing disabled): fuse the existence check and
            // the delete into a single pass — `remove()` does one `get` and
            // one `delete`, and we collect any missing inputs to report.
            for input in inputs {
                // `remove()` returns None both when the key is absent AND in
                // replay mode (where it skips deserialization).  To distinguish
                // the two cases in replay mode we still call `get` once via
                // `remove()`, but we skip the second `get` from `contains()`.
                // Net effect: 1 lookup per input instead of 2.
                if !self.contains(input) {
                    return Err(UtxoError::InputNotFound(input.clone()));
                }
                // Key exists — remove without reading the value.
                self.remove_fast(input);
            }
        }

        // Add new outputs
        for (idx, output) in outputs.iter().enumerate() {
            let new_input = TransactionInput {
                transaction_id: *tx_hash,
                index: idx as u32,
            };
            self.insert(new_input, output.clone());
        }

        Ok(())
    }

    /// Apply a complete block's UTxO changes using a single LSM batch write.
    ///
    /// Collects all output inserts and input deletes across every transaction
    /// in the block, then issues them to the LSM tree in one `apply_batch`
    /// call, which checks the flush threshold once per block rather than once
    /// per operation.
    ///
    /// Existence validation is performed before any writes: if any input is
    /// missing the entire batch is aborted and an error is returned, leaving
    /// the store unchanged.
    ///
    /// The `tx_inputs` slice contains one entry per transaction: a slice of
    /// `TransactionInput` values to spend.  `tx_outputs` contains one entry
    /// per transaction: a `(tx_hash, outputs)` tuple for the new UTxOs.
    /// Both slices must have the same length.
    ///
    /// This method is intended for block replay where indexing is disabled.
    /// Callers that need the address index updated must use `apply_transaction`
    /// per-transaction instead (the address index is not maintained by this
    /// method regardless of `indexing_enabled`).
    pub fn apply_block_batch(
        &mut self,
        tx_inputs: &[&[TransactionInput]],
        tx_outputs: &[(&TransactionHash, &[TransactionOutput])],
    ) -> Result<(), UtxoError> {
        debug_assert_eq!(
            tx_inputs.len(),
            tx_outputs.len(),
            "tx_inputs and tx_outputs must have the same length"
        );

        // --- Pass 1: existence check ---
        // Validate all inputs across all transactions before modifying anything.
        for inputs in tx_inputs {
            for input in *inputs {
                if !self.contains(input) {
                    return Err(UtxoError::InputNotFound(input.clone()));
                }
            }
        }

        // --- Pass 2: build batch ---
        // Collect inserts (outputs) and deletes (inputs) for a single LSM call.
        let total_outputs: usize = tx_outputs.iter().map(|(_, outs)| outs.len()).sum();
        let total_inputs: usize = tx_inputs.iter().map(|ins| ins.len()).sum();

        let mut lsm_inserts: Vec<(Key, Value)> = Vec::with_capacity(total_outputs);
        let mut lsm_deletes: Vec<Key> = Vec::with_capacity(total_inputs);

        // Encode new outputs
        for (tx_hash, outputs) in tx_outputs {
            for (idx, output) in outputs.iter().enumerate() {
                let new_input = TransactionInput {
                    transaction_id: **tx_hash,
                    index: idx as u32,
                };
                let key = encode_key(&new_input);
                let value = encode_value(output);

                // Update address index when enabled
                if self.indexing_enabled {
                    self.address_index
                        .entry(output.address.clone())
                        .or_default()
                        .insert(new_input.clone());
                }

                lsm_inserts.push((key, value));
            }
        }
        self.count += total_outputs;

        // Encode input deletes
        for inputs in tx_inputs {
            for input in *inputs {
                lsm_deletes.push(encode_key(input));
            }
        }
        self.count = self.count.saturating_sub(total_inputs);

        // --- Pass 3: single LSM batch write ---
        let written = self.tree_mut().apply_batch(&lsm_inserts, &lsm_deletes);
        self.or_stop("batch write", written);

        Ok(())
    }

    /// Rollback a transaction: restore inputs, remove outputs.
    pub fn rollback_transaction(
        &mut self,
        tx_hash: &TransactionHash,
        inputs: &[(TransactionInput, TransactionOutput)],
        output_count: usize,
    ) {
        // Remove outputs that were added
        for idx in 0..output_count {
            let input = TransactionInput {
                transaction_id: *tx_hash,
                index: idx as u32,
            };
            self.remove(&input);
        }

        // Restore spent inputs
        for (input, output) in inputs {
            self.insert(input.clone(), output.clone());
        }
    }

    /// Calculate total ADA in the UTxO set by scanning all entries.
    pub fn total_lovelace(&self) -> Lovelace {
        let mut total = 0u64;
        self.scan_all(|_, output| {
            total = total.saturating_add(output.value.coin.0);
        });
        Lovelace(total)
    }

    /// Get all UTxOs at a specific address (O(1) lookup via secondary index,
    /// then fetches values from LSM tree).
    pub fn utxos_at_address(
        &self,
        address: &Address,
    ) -> Vec<(TransactionInput, TransactionOutput)> {
        match self.address_index.get(address) {
            Some(inputs) => inputs
                .iter()
                .filter_map(|input| self.lookup(input).map(|output| (input.clone(), output)))
                .collect(),
            None => Vec::new(),
        }
    }

    /// Iterate over all UTxO entries by scanning the full LSM tree.
    ///
    /// Materialises the entire UTxO set into a `Vec`. Prefer [`scan_all`] for
    /// streaming callers — at preview-scale (~3M entries) this allocation is
    /// several GB and was one of the root causes of the post-replay OOM hang
    /// fixed in #403. Kept for tests that need a concrete collection.
    ///
    /// [`scan_all`]: Self::scan_all
    pub fn iter(&self) -> Vec<(TransactionInput, TransactionOutput)> {
        // Pre-size to avoid repeated reallocations of a multi-GB Vec.
        let mut out = Vec::with_capacity(self.count);
        self.scan_all(|input, output| out.push((input, output)));
        out
    }

    /// Stream every live UTxO entry into a callback without materialising
    /// the full set in memory.
    ///
    /// The LSM `tree.range()` API buffers every page within the requested
    /// range before returning, so a single full-key-space scan peaks at
    /// O(total_bytes) memory.  At preview scale (~3M UTxOs) that buffer is
    /// several GB; on a 32 GB machine the post-replay chain of a full scan +
    /// `rebuild_address_index` + `rebuild_stake_distribution` + snapshot
    /// serialisation was enough to get dugite-node Jetsam-killed (#403).
    ///
    /// To keep peak memory bounded we split the 36-byte UTxO key space into
    /// 256 chunks by the first byte of the transaction hash (which is a
    /// blake2b output and therefore uniformly distributed). Each chunk scans
    /// ~1/256 of the set, drops the per-chunk Vec, and moves on, so peak
    /// memory scales with chunk size rather than total set size.
    ///
    /// # Panics
    ///
    /// Panics on an LSM read error and on an entry that does not decode. A scan
    /// that left either out would hand its caller a short UTxO set, from which
    /// stake, reserves and query answers are derived.
    pub fn scan_all<F>(&self, mut f: F)
    where
        F: FnMut(TransactionInput, TransactionOutput),
    {
        self.full_scans.fetch_add(1, Ordering::Relaxed);
        // Split on the first byte of the 36-byte key so that chunks are
        // non-overlapping.  Each chunk is [[prefix, 0..0], [prefix, FF..FF]]
        // (inclusive both ends — matches LsmTree::range semantics).
        let mut from_bytes = [0u8; KEY_SIZE];
        let mut to_bytes = [0u8; KEY_SIZE];
        for prefix in 0u8..=255 {
            from_bytes[0] = prefix;
            for b in from_bytes.iter_mut().skip(1) {
                *b = 0x00;
            }
            to_bytes[0] = prefix;
            for b in to_bytes.iter_mut().skip(1) {
                *b = 0xFF;
            }
            let from = Key::from(&from_bytes[..]);
            let to = Key::from(&to_bytes[..]);
            // Skipping a chunk would hand callers a short UTxO set.
            let entries = self.or_stop("scan_all range", self.tree().range(&from, &to));
            for (key, value) in entries {
                let Some(input) = decode_key(&key) else {
                    self.failures.stop_undecodable(
                        "scan",
                        format!("a stored key has {} bytes", key.as_ref().len()),
                    )
                };
                let output = self.decode_or_stop("scan", &input, &value);
                f(input, output);
            }
        }
    }

    /// How often every entry was read ([`Self::scan_all`]) since the store was
    /// opened. On a mainnet-size set one such pass takes seconds to minutes.
    pub fn full_scans(&self) -> u64 {
        self.full_scans.load(Ordering::Relaxed)
    }

    /// Rebuild the address index and the entry count by scanning all UTxO
    /// entries. Must be called after opening from a snapshot.
    ///
    /// Uses [`scan_all`] to stream entries one at a time, avoiding the
    /// multi-GB intermediate `Vec` that `iter()` + rebuild produced prior
    /// to #403.
    ///
    /// [`scan_all`]: Self::scan_all
    pub fn rebuild_address_index(&mut self) {
        self.rebuild_address_index_with(|_, _| ());
    }

    /// [`Self::rebuild_address_index`], showing `visit` every entry on the way:
    /// for a caller that needs all of them too, and would read the set again.
    pub fn rebuild_address_index_with<F>(&mut self, mut visit: F)
    where
        F: FnMut(&TransactionInput, &TransactionOutput),
    {
        self.address_index.clear();
        let mut count = 0usize;
        // Rebuild into a local map so we don't need `&mut self` inside the
        // closure — `scan_all` takes `&self`.
        let mut address_index: HashMap<Address, HashSet<TransactionInput>> = HashMap::new();
        self.scan_all(|input, output| {
            count += 1;
            visit(&input, &output);
            address_index
                .entry(output.address)
                .or_default()
                .insert(input);
        });
        self.address_index = address_index;
        self.count = count;
        info!(
            "Address index rebuilt: {} addresses, {} UTxOs",
            self.address_index.len(),
            self.count,
        );
    }

    /// Count entries by scanning the LSM tree. Sets the internal count.
    ///
    /// Uses [`scan_all`] so that peak memory stays bounded even when the
    /// store holds millions of entries (#403).
    ///
    /// [`scan_all`]: Self::scan_all
    pub fn count_entries(&mut self) -> usize {
        let mut count = 0usize;
        self.scan_all(|_, _| count += 1);
        self.count = count;
        count
    }

    /// Save a persistent snapshot of the UTxO store.
    pub fn save_snapshot(&mut self, name: &str) -> Result<(), UtxoStoreError> {
        self.save_snapshot_labeled(name, "utxo")
    }

    /// Save a persistent snapshot of the UTxO store under `label`, which
    /// [`Self::snapshot_label`] reads back. A store that has failed is never
    /// saved, and an error here is such a failure.
    pub fn save_snapshot_labeled(&mut self, name: &str, label: &str) -> Result<(), UtxoStoreError> {
        self.check_usable()?;
        self.tree
            .save_snapshot(name, label)
            .map_err(|e| self.failures.failed("snapshot", &e))?;
        debug!("UTxO store snapshot saved: {name} ({label})");
        Ok(())
    }

    /// The names of this store's complete snapshots, sorted.
    pub fn list_snapshots(&self) -> Vec<String> {
        self.tree.list_snapshots()
    }

    /// The label a named snapshot was saved with.
    pub fn snapshot_label(&self, name: &str) -> Result<String, UtxoStoreError> {
        Ok(self.tree.snapshot_label(name)?)
    }

    /// Delete a persistent snapshot.
    pub fn delete_snapshot(&self, name: &str) -> Result<(), UtxoStoreError> {
        self.check_usable()?;
        self.tree.delete_snapshot(name)?;
        Ok(())
    }

    /// Write the memtable to disk without taking a snapshot. An error is a
    /// failure of the store, as for [`Self::save_snapshot_labeled`].
    pub fn flush(&mut self) -> Result<(), UtxoStoreError> {
        self.check_usable()?;
        self.tree
            .flush()
            .map_err(|e| self.failures.failed("flush", &e))?;
        Ok(())
    }

    fn check_usable(&self) -> Result<(), UtxoStoreError> {
        match self.failures.first.get() {
            Some(failure) => Err(failure.clone().into()),
            None => Ok(()),
        }
    }

    /// Rename a persistent snapshot, replacing any snapshot named `to`.
    pub fn rename_snapshot(&self, from: &str, to: &str) -> Result<(), UtxoStoreError> {
        self.check_usable()?;
        self.tree.rename_snapshot(from, to)?;
        Ok(())
    }

    /// Restore this already-open store in-place from a named LSM snapshot.
    ///
    /// Unlike `open_from_snapshot`, this does not acquire a new lock — the
    /// store is already open and locked.  Use this during rollback when the
    /// live store must be reset to a previously saved snapshot without
    /// releasing and re-acquiring the exclusive session lock.
    ///
    /// After restoration, `count_entries()` and `rebuild_address_index()` must
    /// be called by the caller to refresh the in-memory metadata.
    ///
    /// An error in the snapshot itself leaves the store as it was. After any
    /// other one it holds neither state, which is a failure of the store.
    pub fn restore_from_snapshot(&mut self, name: &str) -> Result<(), UtxoStoreError> {
        self.check_usable()?;
        if let Err(e) = self.tree.restore_from_snapshot(name) {
            return Err(if self.tree.is_restoring() {
                self.failures.failed("restore", &e).into()
            } else {
                e.into()
            });
        }
        self.count = 0;
        self.address_index.clear();
        Ok(())
    }

    /// Get the path to the UTxO store directory.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl std::fmt::Debug for UtxoStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UtxoStore")
            .field("path", &self.path)
            .field("count", &self.count)
            .field("indexing_enabled", &self.indexing_enabled)
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UtxoStoreError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("LSM error: {0}")]
    Lsm(#[from] dugite_lsm::Error),
    /// The store has failed, now or before, and is not used again.
    #[error(transparent)]
    Failed(#[from] UtxoStoreFailure),
    /// The store's values are in a different layout than this binary writes.
    #[error(
        "UTxO store at {path} has schema {found}, this node needs schema {expected}; \
         the store must be rebuilt"
    )]
    SchemaMismatch {
        path: PathBuf,
        found: String,
        expected: u32,
    },
}

/// The store's session lock, held until dropped. See [`UtxoStore::hold_lock`].
pub struct UtxoStoreLock(#[allow(dead_code)] dugite_lsm::SessionLock);

impl UtxoStoreError {
    /// The session lock could not be taken or read for a reason other than a
    /// holder: whether anyone holds the store is unknown.
    pub fn is_lock_failed(&self) -> bool {
        matches!(self, UtxoStoreError::Lsm(dugite_lsm::Error::LockFailed(_)))
    }

    /// Another live session holds the store.
    pub fn is_locked(&self) -> bool {
        matches!(
            self,
            UtxoStoreError::Lsm(dugite_lsm::Error::DatabaseLocked(_))
        )
    }

    /// There was no file handle left to open the store with. The store on disk
    /// may be whole.
    pub fn is_out_of_file_handles(&self) -> bool {
        match self {
            UtxoStoreError::Io(e) => dugite_lsm::is_out_of_file_handles(e),
            UtxoStoreError::Lsm(e) => e.is_out_of_file_handles(),
            UtxoStoreError::Failed(failure) => failure.out_of_file_handles,
            UtxoStoreError::SchemaMismatch { .. } => false,
        }
    }

    /// The tree on disk is damaged or half-restored: a run its manifest
    /// names cannot be opened, the manifest is bad or gone while runs exist,
    /// a checksum is bad, or a snapshot restore was interrupted. A snapshot of
    /// the store can repair it; the store as it is cannot be read.
    ///
    /// A run whose read failed (EIO, EACCES, no file handle left) is not known
    /// to be damaged: the error can pass, and the run be whole.
    pub fn is_damaged(&self) -> bool {
        let read_failed = matches!(
            self,
            UtxoStoreError::Lsm(dugite_lsm::Error::RunUnavailable { source, .. })
                if matches!(&**source, dugite_lsm::Error::Io(e) if !matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound
                        | std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::InvalidData
                ))
        );
        !read_failed
            && !self.is_out_of_file_handles()
            && matches!(
                self,
                UtxoStoreError::Lsm(
                    dugite_lsm::Error::RunUnavailable { .. }
                        | dugite_lsm::Error::ManifestMissing { .. }
                        | dugite_lsm::Error::RestoreInProgress
                        | dugite_lsm::Error::Manifest(_)
                        | dugite_lsm::Error::ChecksumMismatch { .. }
                        | dugite_lsm::Error::FileDamaged { .. }
                )
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::transaction::OutputDatum;
    use dugite_primitives::value::Value as TxValue;

    fn make_output(lovelace: u64) -> TransactionOutput {
        TransactionOutput {
            address: Address::Byron(dugite_primitives::address::ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: TxValue::lovelace(lovelace),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        }
    }

    /// An output can be far larger here than in its transaction: an empty list in
    /// a datum takes 1 byte there and 13 here. So 5 KB on the wire pass 64 KiB in
    /// the store, and such an output comes back whole from a snapshot.
    #[test]
    fn an_output_of_5_kb_can_take_more_than_64_kib_and_is_kept_whole() {
        use dugite_primitives::transaction::PlutusData;
        let output = |lists: usize| {
            let data = PlutusData::List(vec![PlutusData::List(vec![]); lists]);
            let raw_cbor = dugite_serialization::encode_plutus_data(&data);
            let wire = raw_cbor.len();
            let mut output = make_output(1);
            output.datum = OutputDatum::InlineDatum {
                data,
                raw_cbor: Some(raw_cbor),
            };
            (wire, output)
        };
        let size = |lists| (output(lists).0, encode_value(&output(lists).1).len());
        let (small, large) = (size(1_000), size(2_000));
        assert_eq!((large.0 - small.0, large.1 - small.1), (1_000, 13_000));
        let smallest = (1_000..).find(|n| size(*n).1 >= 65_536).unwrap();
        println!(
            "{smallest} lists: (wire, store) = {:?} bytes",
            size(smallest)
        );
        println!("5500 lists: (wire, store) = {:?} bytes", size(5_500));
        assert!(size(smallest).0 < 5_100);

        let dir = tempfile::tempdir().unwrap();
        let input = make_input(1, 0);
        let mut store = UtxoStore::open(dir.path()).unwrap();
        store.insert(input.clone(), output(smallest).1);
        store.save_snapshot("s").unwrap();
        drop(store);
        let mut store = UtxoStore::open(dir.path()).unwrap();
        store.restore_from_snapshot("s").unwrap();
        assert_eq!(store.lookup(&input), Some(output(smallest).1));
    }

    /// An output that takes exactly `bytes` in the store.
    fn output_of(bytes: usize) -> TransactionOutput {
        let with = |payload: usize| {
            let mut output = make_output(1);
            output.address = Address::Byron(dugite_primitives::address::ByronAddress {
                payload: vec![7; payload],
            });
            output
        };
        let output = with(bytes - encode_value(&with(0)).len());
        assert_eq!(encode_value(&output).len(), bytes, "control");
        output
    }

    fn copy_dir(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let to = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_dir(&entry.path(), &to);
            } else {
                std::fs::copy(entry.path(), &to).unwrap();
            }
        }
    }

    /// A process is killed after its store took a snapshot at the ledger's tip
    /// and went on. The next start, in the steps a node takes, holds exactly the
    /// snapshot: values around 64 KiB are whole, and nothing written later is
    /// left. `flushed`: some of the later writes are in a run.
    fn a_start_after_a_kill_is_at_the_snapshot(flushed: bool) {
        use crate::state::LedgerState;
        use dugite_primitives::block::Point;
        let ledger = || {
            let params = dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
            let mut ledger = LedgerState::new(params);
            let slot = dugite_primitives::time::SlotNo(10);
            ledger.tip.point = Point::Specific(slot, Hash32::from_bytes([9; 32]));
            ledger
        };
        let entries = |ledger: &LedgerState| {
            let mut entries = ledger.utxo.utxo_set.iter();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            entries
        };
        let open = |path: &Path| UtxoStore::open_with_config(path, 16, 16, 10).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);

        let mut killed = ledger();
        killed.attach_utxo_store(open(&path("live"))).unwrap();
        let sizes = [200, 65_534, 65_535, 65_536, 65_537, 200_000];
        for (i, bytes) in sizes.into_iter().enumerate() {
            let set = &mut killed.utxo.utxo_set;
            set.insert(make_input(i as u8, 0), output_of(bytes));
        }
        killed.save_utxo_snapshot().unwrap();
        let at_the_snapshot = entries(&killed);
        assert_eq!(at_the_snapshot.len(), sizes.len(), "control");

        let set = &mut killed.utxo.utxo_set;
        set.remove(&make_input(3, 0));
        set.insert(make_input(2, 0), make_output(5));
        set.insert(make_input(100, 0), output_of(70_000));
        if flushed {
            set.store_mut().unwrap().flush().unwrap();
        }
        set.remove(&make_input(4, 0));
        set.insert(make_input(101, 0), output_of(70_000));
        // The files as they are now, without what a drop would still do.
        copy_dir(&path("live"), &path("left"));
        copy_dir(&path("live"), &path("image"));

        let mut left = ledger();
        left.attach_utxo_store(open(&path("left"))).unwrap();
        assert_eq!(
            entries(&left) == at_the_snapshot,
            !flushed,
            "control: later writes are in the way of the start"
        );

        let mut started = ledger();
        let mut store = open(&path("image"));
        assert!(started
            .restore_utxo_store_before_attach(&mut store)
            .unwrap());
        started.attach_utxo_store(store).unwrap();
        assert!(entries(&started) == at_the_snapshot);
    }

    /// The address index, the count and the stake from one pass are those of a
    /// pass each, on a store that a start attaches and on one a replay leaves.
    #[test]
    fn one_pass_gives_the_index_the_count_and_the_stake_of_two() {
        use crate::state::LedgerState;
        use dugite_primitives::address::{BaseAddress, PointerAddress};
        use dugite_primitives::credentials::{Credential, Pointer};
        use dugite_primitives::network::NetworkId;
        let ledger = |pointers_excluded| {
            let params = dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
            let mut ledger = LedgerState::new(params);
            ledger.epochs.ptr_stake_excluded = pointers_excluded;
            ledger
        };
        let key = |b: u8| {
            Credential::VerificationKey(dugite_primitives::hash::Hash28::from_bytes([b; 28]))
        };
        let filled = || {
            let mut store = UtxoStore::new_temp().unwrap();
            for i in 0..=255u8 {
                let mut output = make_output(u64::from(i % 5) * 1_000);
                match i % 3 {
                    0 => {
                        output.address = Address::Base(BaseAddress {
                            network: NetworkId::Mainnet,
                            payment: key(i % 4),
                            stake: key(i % 7),
                        })
                    }
                    1 => {
                        output.address = Address::Pointer(PointerAddress {
                            network: NetworkId::Mainnet,
                            payment: key(i % 4),
                            pointer: Pointer {
                                slot: u64::from(i % 11),
                                tx_index: 0,
                                cert_index: 0,
                            },
                        })
                    }
                    _ => {}
                }
                store.insert(make_input(i, 0), output);
            }
            // What the pass has to set, not find.
            store.address_index.clear();
            store.count = 0;
            store
        };
        for pointers_excluded in [false, true] {
            let mut two = ledger(pointers_excluded);
            two.attach_utxo_store(filled()).unwrap();
            assert!(two.certs.stake_distribution.stake_map.is_empty());
            two.rebuild_stake_distribution();
            assert!(!two.certs.stake_distribution.stake_map.is_empty());
            assert_eq!(two.epochs.ptr_stake.is_empty(), pointers_excluded);

            let mut attached = ledger(pointers_excluded);
            // As in a ledger snapshot. Another stake than that of the outputs is an error.
            attached.certs.stake_distribution = two.certs.stake_distribution.clone();
            attached.epochs.ptr_stake = two.epochs.ptr_stake.clone();
            attached
                .attach_utxo_store_and_rebuild_stake(filled())
                .unwrap();
            let mut replayed = ledger(pointers_excluded);
            replayed.utxo.utxo_set.attach_store(filled());
            replayed.rebuild_address_index_and_stake();
            for one in [&attached, &replayed] {
                let store = |l: &LedgerState| {
                    let s = l.utxo.utxo_set.store().unwrap();
                    (s.address_index.clone(), s.count, s.full_scans())
                };
                let ((index, count, scans), (index_2, count_2, scans_2)) =
                    (store(one), store(&two));
                assert_eq!((count, count_2), (256, 256));
                assert_eq!((scans, scans_2), (1, 2));
                assert!(index == index_2);
                assert_eq!(
                    one.certs.stake_distribution.stake_map,
                    two.certs.stake_distribution.stake_map
                );
                assert_eq!(one.epochs.ptr_stake, two.epochs.ptr_stake);
            }
        }
    }

    #[test]
    fn a_kill_with_later_writes_in_a_run() {
        a_start_after_a_kill_is_at_the_snapshot(true);
    }

    #[test]
    fn a_kill_before_a_later_flush() {
        a_start_after_a_kill_is_at_the_snapshot(false);
    }

    fn make_output_with_addr(lovelace: u64, addr: &Address) -> TransactionOutput {
        TransactionOutput {
            address: addr.clone(),
            value: TxValue::lovelace(lovelace),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        }
    }

    fn make_input(hash_byte: u8, index: u32) -> TransactionInput {
        TransactionInput {
            transaction_id: Hash32::from_bytes([hash_byte; 32]),
            index,
        }
    }

    #[test]
    fn test_insert_lookup_delete() {
        let mut store = UtxoStore::new_temp().unwrap();
        let input = make_input(1, 0);
        let output = make_output(5_000_000);

        store.insert(input.clone(), output.clone());
        assert_eq!(store.len(), 1);
        assert!(store.contains(&input));

        let found = store.lookup(&input).unwrap();
        assert_eq!(found.value.coin.0, 5_000_000);

        let removed = store.remove(&input).unwrap();
        assert_eq!(removed.value.coin.0, 5_000_000);
        assert_eq!(store.len(), 0);
        assert!(!store.contains(&input));
    }

    /// A run whose read failed is not a damaged run; one that is gone is.
    #[cfg(unix)]
    #[test]
    fn test_a_failed_read_is_not_damage() {
        let run = |code| {
            UtxoStoreError::Lsm(dugite_lsm::Error::RunUnavailable {
                run_id: 1,
                source: Box::new(std::io::Error::from_raw_os_error(code).into()),
            })
        };
        // ENFILE, EMFILE, ENOENT, EIO, EACCES
        for (code, out_of_handles, damaged) in [
            (23, true, false),
            (24, true, false),
            (2, false, true),
            (5, false, false),
            (13, false, false),
        ] {
            let e = run(code);
            assert_eq!(e.is_out_of_file_handles(), out_of_handles, "{e}");
            assert_eq!(e.is_damaged(), damaged, "{e}");

            // A step of an open store that failed for it, such as a restore.
            let error = std::io::Error::from_raw_os_error(code).into();
            let failed = UtxoStore::new_temp()
                .unwrap()
                .failures
                .failed("restore", &error);
            let e = UtxoStoreError::from(failed);
            assert_eq!(e.is_out_of_file_handles(), out_of_handles, "{e}");
        }
    }

    #[test]
    fn test_a_read_view_does_not_see_later_blocks() {
        let mut store = UtxoStore::new_temp().unwrap();
        let (spent, created) = (make_input(1, 0), make_input(2, 0));
        store.insert(spent.clone(), make_output(5));
        let view = store.read_view();
        store
            .apply_transaction(
                &created.transaction_id,
                std::slice::from_ref(&spent),
                &[make_output(4)],
            )
            .unwrap();
        store.flush().unwrap();

        assert!(view.contains(&spent) && !view.contains(&created));
        assert_eq!(view.lookup(&spent).map(|o| o.value.coin.0), Some(5));
        assert_eq!(view.lookup(&created), None);
        let after = store.read_view();
        assert!(!after.contains(&spent) && after.contains(&created));
        assert_eq!(after.lookup(&created).map(|o| o.value.coin.0), Some(4));
    }

    /// The view's scan gives every entry it had when it was taken, in `TxIn` order, also
    /// after the store has spent, created and flushed.
    #[test]
    fn test_a_read_view_scans_its_own_moment_in_order() {
        let mut store = UtxoStore::new_temp().unwrap();
        // Inserted out of order, some flushed to a run and some left in the memtable.
        for (hash_byte, index) in [(9u8, 0u32), (1, 1), (200, 0), (1, 0)] {
            store.insert(
                make_input(hash_byte, index),
                make_output(u64::from(hash_byte)),
            );
        }
        store.flush().unwrap();
        store.insert(make_input(7, 3), make_output(7));
        let view = store.read_view();

        let created = make_input(2, 0);
        store
            .apply_transaction(
                &created.transaction_id,
                &[make_input(9, 0), make_input(7, 3)],
                &[make_output(4)],
            )
            .unwrap();
        store.flush().unwrap();

        let mut seen = Vec::new();
        view.scan_while(|input, output| {
            seen.push((input, output.value.coin.0));
            true
        });
        let expected: Vec<_> = [(1u8, 0u32), (1, 1), (7, 3), (9, 0), (200, 0)]
            .into_iter()
            .map(|(hash_byte, index)| (make_input(hash_byte, index), u64::from(hash_byte)))
            .collect();
        assert_eq!(seen, expected);

        let mut now = Vec::new();
        store.read_view().scan_while(|input, _| {
            now.push(input);
            true
        });
        assert_eq!(
            now,
            vec![
                make_input(1, 0),
                make_input(1, 1),
                make_input(2, 0),
                make_input(200, 0)
            ]
        );

        // `false` ends the scan: nothing after the entry that said so.
        let mut first_two = Vec::new();
        view.scan_while(|input, _| {
            first_two.push(input);
            first_two.len() < 2
        });
        assert_eq!(first_two, vec![make_input(1, 0), make_input(1, 1)]);
    }

    #[test]
    fn test_apply_transaction() {
        let mut store = UtxoStore::new_temp().unwrap();
        let genesis_input = make_input(1, 0);
        store.insert(genesis_input.clone(), make_output(10_000_000));

        let tx_hash = Hash32::from_bytes([2u8; 32]);
        let outputs = vec![make_output(7_000_000), make_output(3_000_000)];
        store
            .apply_transaction(&tx_hash, std::slice::from_ref(&genesis_input), &outputs)
            .unwrap();

        assert!(!store.contains(&genesis_input));
        assert_eq!(store.len(), 2);

        let out0 = store
            .lookup(&TransactionInput {
                transaction_id: tx_hash,
                index: 0,
            })
            .unwrap();
        assert_eq!(out0.value.coin.0, 7_000_000);
    }

    #[test]
    fn test_apply_transaction_missing_input() {
        let mut store = UtxoStore::new_temp().unwrap();
        let tx_hash = Hash32::from_bytes([2u8; 32]);
        let missing = make_input(99, 0);
        let result = store.apply_transaction(&tx_hash, &[missing], &[]);
        assert!(result.is_err());
    }

    #[test]
    fn test_total_lovelace() {
        let mut store = UtxoStore::new_temp().unwrap();
        store.insert(make_input(1, 0), make_output(5_000_000));
        store.insert(make_input(2, 0), make_output(3_000_000));
        assert_eq!(store.total_lovelace(), Lovelace(8_000_000));
    }

    #[test]
    fn test_rollback_transaction() {
        let mut store = UtxoStore::new_temp().unwrap();
        let genesis_input = make_input(1, 0);
        let genesis_output = make_output(10_000_000);
        store.insert(genesis_input.clone(), genesis_output.clone());

        let tx_hash = Hash32::from_bytes([2u8; 32]);
        let outputs = vec![make_output(7_000_000), make_output(3_000_000)];
        store
            .apply_transaction(&tx_hash, std::slice::from_ref(&genesis_input), &outputs)
            .unwrap();

        store.rollback_transaction(&tx_hash, &[(genesis_input.clone(), genesis_output)], 2);

        assert!(store.contains(&genesis_input));
        assert_eq!(store.len(), 1);
        assert_eq!(
            store.lookup(&genesis_input).unwrap().value.coin.0,
            10_000_000
        );
    }

    #[test]
    fn test_address_index() {
        let mut store = UtxoStore::new_temp().unwrap();
        let addr_a = Address::Byron(dugite_primitives::address::ByronAddress {
            payload: vec![1u8; 32],
        });
        let addr_b = Address::Byron(dugite_primitives::address::ByronAddress {
            payload: vec![2u8; 32],
        });

        store.insert(make_input(1, 0), make_output_with_addr(1_000_000, &addr_a));
        store.insert(make_input(1, 1), make_output_with_addr(2_000_000, &addr_a));
        store.insert(make_input(2, 0), make_output_with_addr(3_000_000, &addr_b));

        let a_utxos = store.utxos_at_address(&addr_a);
        assert_eq!(a_utxos.len(), 2);
        let b_utxos = store.utxos_at_address(&addr_b);
        assert_eq!(b_utxos.len(), 1);

        store.remove(&make_input(1, 0));
        assert_eq!(store.utxos_at_address(&addr_a).len(), 1);

        store.remove(&make_input(2, 0));
        assert_eq!(store.utxos_at_address(&addr_b).len(), 0);
    }

    #[test]
    fn test_rebuild_address_index() {
        let mut store = UtxoStore::new_temp().unwrap();
        let addr = Address::Byron(dugite_primitives::address::ByronAddress {
            payload: vec![1u8; 32],
        });
        store.insert(make_input(1, 0), make_output_with_addr(5_000_000, &addr));

        // Clear index to simulate fresh open
        store.address_index.clear();
        assert_eq!(store.utxos_at_address(&addr).len(), 0);

        store.rebuild_address_index();
        assert_eq!(store.utxos_at_address(&addr).len(), 1);
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn test_iter() {
        let mut store = UtxoStore::new_temp().unwrap();
        store.insert(make_input(1, 0), make_output(1_000_000));
        store.insert(make_input(2, 0), make_output(2_000_000));
        store.insert(make_input(3, 0), make_output(3_000_000));

        let entries = store.iter();
        assert_eq!(entries.len(), 3);

        let total: u64 = entries.iter().map(|(_, o)| o.value.coin.0).sum();
        assert_eq!(total, 6_000_000);
    }

    #[test]
    fn test_save_and_restore_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let utxo_path = dir.path().join("utxo");

        // Create store and insert data
        {
            let mut store = UtxoStore::open(&utxo_path).unwrap();
            store.insert(make_input(1, 0), make_output(5_000_000));
            store.insert(make_input(2, 0), make_output(3_000_000));
            assert_eq!(store.len(), 2);
            store.save_snapshot("test_snap").unwrap();
        }

        // Restore from snapshot
        {
            let mut store = UtxoStore::open_from_snapshot(&utxo_path, "test_snap").unwrap();
            store.rebuild_address_index();
            assert_eq!(store.len(), 2);
            assert_eq!(
                store.lookup(&make_input(1, 0)).unwrap().value.coin.0,
                5_000_000
            );
            assert_eq!(
                store.lookup(&make_input(2, 0)).unwrap().value.coin.0,
                3_000_000
            );
        }
    }

    #[test]
    fn test_key_encoding_roundtrip() {
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xAB; 32]),
            index: 42,
        };
        let key = encode_key(&input);
        let decoded = decode_key(&key).expect("well-formed KEY_SIZE key must decode");
        assert_eq!(decoded.transaction_id, input.transaction_id);
        assert_eq!(decoded.index, input.index);
    }

    /// #806 DEFECT B: a key shorter than [`KEY_SIZE`] must be reported as
    /// `None` rather than panicking on out-of-bounds slice indexing.
    #[test]
    fn test_decode_key_rejects_short_key() {
        let short = Key::from(&[0xAB; 10][..]);
        assert!(decode_key(&short).is_none());
    }

    #[test]
    fn test_open_with_custom_config() {
        let dir = tempfile::tempdir().unwrap();
        let utxo_path = dir.path().join("utxo");

        // Open with custom LSM config
        let mut store = UtxoStore::open_with_config(&utxo_path, 64, 128, 10).unwrap();

        // Basic operations should work
        store.insert(make_input(1, 0), make_output(5_000_000));
        store.insert(make_input(2, 0), make_output(3_000_000));
        assert_eq!(store.len(), 2);
        assert!(store.contains(&make_input(1, 0)));

        let found = store.lookup(&make_input(1, 0)).unwrap();
        assert_eq!(found.value.coin.0, 5_000_000);

        let removed = store.remove(&make_input(1, 0)).unwrap();
        assert_eq!(removed.value.coin.0, 5_000_000);
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn test_open_with_small_config() {
        let dir = tempfile::tempdir().unwrap();
        let utxo_path = dir.path().join("utxo");

        // Small config (low-memory profile values)
        let mut store = UtxoStore::open_with_config(&utxo_path, 32, 64, 5).unwrap();
        store.insert(make_input(1, 0), make_output(1_000_000));
        assert_eq!(store.len(), 1);
        assert_eq!(store.total_lovelace(), Lovelace(1_000_000));
    }

    /// Verify that apply_block_batch produces the same UTxO state as an
    /// equivalent sequence of apply_transaction calls (correctness parity).
    #[test]
    fn test_apply_block_batch_correctness() {
        // Reference store using per-transaction apply
        let mut ref_store = UtxoStore::new_temp().unwrap();
        ref_store.set_indexing_enabled(false);
        ref_store.insert(make_input(0xAA, 0), make_output(10_000_000));
        ref_store.insert(make_input(0xAA, 1), make_output(5_000_000));
        ref_store.insert(make_input(0xBB, 0), make_output(3_000_000));

        let tx1_hash = Hash32::from_bytes([0x01u8; 32]);
        let tx2_hash = Hash32::from_bytes([0x02u8; 32]);
        ref_store
            .apply_transaction(
                &tx1_hash,
                &[make_input(0xAA, 0)],
                &[make_output(9_000_000), make_output(1_000_000)],
            )
            .unwrap();
        ref_store
            .apply_transaction(&tx2_hash, &[make_input(0xBB, 0)], &[make_output(2_500_000)])
            .unwrap();

        // Batch store using apply_block_batch
        let mut batch_store = UtxoStore::new_temp().unwrap();
        batch_store.set_indexing_enabled(false);
        batch_store.insert(make_input(0xAA, 0), make_output(10_000_000));
        batch_store.insert(make_input(0xAA, 1), make_output(5_000_000));
        batch_store.insert(make_input(0xBB, 0), make_output(3_000_000));

        let tx1_ins = [make_input(0xAA, 0)];
        let tx1_outs = [make_output(9_000_000), make_output(1_000_000)];
        let tx2_ins = [make_input(0xBB, 0)];
        let tx2_outs = [make_output(2_500_000)];
        batch_store
            .apply_block_batch(
                &[tx1_ins.as_slice(), tx2_ins.as_slice()],
                &[
                    (&tx1_hash, tx1_outs.as_slice()),
                    (&tx2_hash, tx2_outs.as_slice()),
                ],
            )
            .unwrap();

        // Both stores should have identical UTxO counts and total lovelace
        assert_eq!(ref_store.len(), batch_store.len(), "UTxO count mismatch");
        assert_eq!(
            ref_store.total_lovelace(),
            batch_store.total_lovelace(),
            "Total lovelace mismatch"
        );

        // Old input (0xAA, 0) should be gone in both
        assert!(!ref_store.contains(&make_input(0xAA, 0)));
        assert!(!batch_store.contains(&make_input(0xAA, 0)));

        // New outputs should exist in both
        assert!(ref_store.contains(&TransactionInput {
            transaction_id: tx1_hash,
            index: 0
        }));
        assert!(batch_store.contains(&TransactionInput {
            transaction_id: tx1_hash,
            index: 0
        }));
    }

    /// Verify that apply_block_batch returns an error and leaves the store
    /// unchanged when an input is missing (atomicity guarantee).
    #[test]
    fn test_apply_block_batch_missing_input() {
        let mut store = UtxoStore::new_temp().unwrap();
        store.set_indexing_enabled(false);
        store.insert(make_input(0xAA, 0), make_output(5_000_000));

        let tx_hash = Hash32::from_bytes([0x01u8; 32]);
        let missing = make_input(0xFF, 0); // not in store
        let inputs = [missing];
        let outputs = [make_output(5_000_000)];

        let result =
            store.apply_block_batch(&[inputs.as_slice()], &[(&tx_hash, outputs.as_slice())]);
        assert!(result.is_err(), "expected error for missing input");
        // Store should be unchanged
        assert_eq!(store.len(), 1);
        assert!(store.contains(&make_input(0xAA, 0)));
    }

    /// Verify that apply_transaction in replay mode (indexing disabled) uses
    /// only one LSM lookup per input (no contains() + remove() double lookup).
    /// We cannot directly count lookups, but we verify correctness: after
    /// apply_transaction with indexing disabled, the inputs are gone and the
    /// outputs are present, and remove() returns None (no deserialization).
    #[test]
    fn test_apply_transaction_replay_mode() {
        let mut store = UtxoStore::new_temp().unwrap();
        store.set_indexing_enabled(false);

        let genesis_input = make_input(1, 0);
        store.insert(genesis_input.clone(), make_output(10_000_000));

        let tx_hash = Hash32::from_bytes([2u8; 32]);
        let outputs = vec![make_output(7_000_000), make_output(3_000_000)];
        store
            .apply_transaction(&tx_hash, std::slice::from_ref(&genesis_input), &outputs)
            .unwrap();

        assert!(!store.contains(&genesis_input));
        assert_eq!(store.len(), 2);
        let out0 = store
            .lookup(&TransactionInput {
                transaction_id: tx_hash,
                index: 0,
            })
            .unwrap();
        assert_eq!(out0.value.coin.0, 7_000_000);
    }

    // ===================================================================
    //  Coverage Sprint: UTxO store stress tests
    // ===================================================================

    /// Stress test apply_block_batch with many transactions in a single batch.
    /// Simulates a full block with 50 transactions, each spending 1 input and
    /// producing 2 outputs. Verifies correctness of the final UTxO set.
    #[test]
    fn test_apply_block_batch_stress_50_txs() {
        let mut store = UtxoStore::new_temp().unwrap();
        store.set_indexing_enabled(false);

        let num_txs = 50u8;

        // Seed the store with one UTxO per transaction
        for i in 0..num_txs {
            store.insert(make_input(i, 0), make_output(10_000_000));
        }
        assert_eq!(store.len(), num_txs as usize);

        // Build batch inputs and outputs
        let mut all_inputs: Vec<Vec<TransactionInput>> = Vec::new();
        let mut all_tx_hashes: Vec<Hash32> = Vec::new();
        let mut all_outputs: Vec<Vec<TransactionOutput>> = Vec::new();

        for i in 0..num_txs {
            all_inputs.push(vec![make_input(i, 0)]);
            let mut hash_bytes = [0u8; 32];
            hash_bytes[0] = i;
            hash_bytes[1] = 0xFF; // distinguish from inputs
            all_tx_hashes.push(Hash32::from_bytes(hash_bytes));
            all_outputs.push(vec![make_output(6_000_000), make_output(4_000_000)]);
        }

        let input_slices: Vec<&[TransactionInput]> =
            all_inputs.iter().map(|v| v.as_slice()).collect();
        let output_refs: Vec<(&Hash32, &[TransactionOutput])> = all_tx_hashes
            .iter()
            .zip(all_outputs.iter())
            .map(|(h, o)| (h, o.as_slice()))
            .collect();

        store
            .apply_block_batch(&input_slices, &output_refs)
            .unwrap();

        // 50 inputs removed, 100 outputs added (50 * 2)
        assert_eq!(store.len(), num_txs as usize * 2);
        assert_eq!(
            store.total_lovelace(),
            Lovelace(num_txs as u64 * 10_000_000)
        );

        // Verify all old inputs are gone
        for i in 0..num_txs {
            assert!(!store.contains(&make_input(i, 0)));
        }

        // Verify all new outputs exist
        for (i, hash) in all_tx_hashes.iter().enumerate() {
            assert!(
                store.contains(&TransactionInput {
                    transaction_id: *hash,
                    index: 0,
                }),
                "Output 0 for tx {} missing",
                i
            );
            assert!(
                store.contains(&TransactionInput {
                    transaction_id: *hash,
                    index: 1,
                }),
                "Output 1 for tx {} missing",
                i
            );
        }
    }

    /// Test remove_fast: directly writes tombstone without reading value.
    /// Requires indexing_enabled = false.
    #[test]
    fn test_remove_fast_basic() {
        let mut store = UtxoStore::new_temp().unwrap();
        store.set_indexing_enabled(false);

        let input = make_input(0xAA, 0);
        store.insert(input.clone(), make_output(5_000_000));
        assert_eq!(store.len(), 1);

        // remove_fast should succeed
        store.remove_fast(&input);
        assert_eq!(store.len(), 0);
        assert!(!store.contains(&input));
    }

    /// Test remove_fast with multiple entries.
    #[test]
    fn test_remove_fast_multiple() {
        let mut store = UtxoStore::new_temp().unwrap();
        store.set_indexing_enabled(false);

        for i in 0u8..10 {
            store.insert(make_input(i, 0), make_output(1_000_000 * (i as u64 + 1)));
        }
        assert_eq!(store.len(), 10);

        // Remove half using remove_fast
        for i in 0u8..5 {
            store.remove_fast(&make_input(i, 0));
        }
        assert_eq!(store.len(), 5);

        // Verify removed entries are gone
        for i in 0u8..5 {
            assert!(!store.contains(&make_input(i, 0)));
        }

        // Verify remaining entries still exist
        for i in 5u8..10 {
            assert!(store.contains(&make_input(i, 0)));
        }
    }

    /// Test apply_block_batch with an empty block (zero transactions).
    #[test]
    fn test_apply_block_batch_empty_block() {
        let mut store = UtxoStore::new_temp().unwrap();
        store.set_indexing_enabled(false);

        store.insert(make_input(1, 0), make_output(5_000_000));
        let initial_count = store.len();

        // Empty batch
        store.apply_block_batch(&[], &[]).unwrap();

        assert_eq!(
            store.len(),
            initial_count,
            "Empty batch should not change store"
        );
        assert!(store.contains(&make_input(1, 0)));
    }

    /// Test that apply_block_batch with a transaction that has no inputs (only outputs)
    /// works correctly. This simulates a "creation-only" scenario.
    #[test]
    fn test_apply_block_batch_no_inputs() {
        let mut store = UtxoStore::new_temp().unwrap();
        store.set_indexing_enabled(false);

        let tx_hash = Hash32::from_bytes([0x01; 32]);
        let outputs = [make_output(5_000_000)];
        let empty_inputs: [TransactionInput; 0] = [];

        store
            .apply_block_batch(
                &[empty_inputs.as_slice()],
                &[(&tx_hash, outputs.as_slice())],
            )
            .unwrap();

        assert_eq!(store.len(), 1);
        assert!(store.contains(&TransactionInput {
            transaction_id: tx_hash,
            index: 0,
        }));
    }

    /// Stress test: apply_block_batch followed by another batch that spends
    /// outputs created by the first batch. Verifies multi-batch correctness.
    #[test]
    fn test_apply_block_batch_chained_batches() {
        let mut store = UtxoStore::new_temp().unwrap();
        store.set_indexing_enabled(false);

        // Seed initial UTxO
        store.insert(make_input(0xAA, 0), make_output(100_000_000));

        // Batch 1: spend seed, create 2 outputs
        let tx1_hash = Hash32::from_bytes([0x01; 32]);
        let batch1_inputs = [make_input(0xAA, 0)];
        let batch1_outputs = [make_output(60_000_000), make_output(40_000_000)];

        store
            .apply_block_batch(
                &[batch1_inputs.as_slice()],
                &[(&tx1_hash, batch1_outputs.as_slice())],
            )
            .unwrap();
        assert_eq!(store.len(), 2);

        // Batch 2: spend both outputs from batch 1
        let tx2_hash = Hash32::from_bytes([0x02; 32]);
        let batch2_inputs = [
            TransactionInput {
                transaction_id: tx1_hash,
                index: 0,
            },
            TransactionInput {
                transaction_id: tx1_hash,
                index: 1,
            },
        ];
        let batch2_outputs = [make_output(99_000_000)]; // 1M fee

        store
            .apply_block_batch(
                &[batch2_inputs.as_slice()],
                &[(&tx2_hash, batch2_outputs.as_slice())],
            )
            .unwrap();

        assert_eq!(store.len(), 1);
        assert_eq!(store.total_lovelace(), Lovelace(99_000_000));
        assert!(store.contains(&TransactionInput {
            transaction_id: tx2_hash,
            index: 0,
        }));
    }

    // ===================================================================
    //  Issue #805: LSM read errors must panic, not be swallowed as `None`.
    // ===================================================================
    //
    // These tests force a real `Err` out of `LsmTree::get` by writing and
    // flushing a single key, then flipping a byte inside the
    // resulting SSTable page's data region so its CRC32 no longer matches.
    // The corruption is applied to the *already-open* store/session so that
    // the read hits `SsTableReader::read_page` (which re-reads from disk on
    // every call) rather than going through `LsmTree::open` -> `Run::open`,
    // which has its own (separate, out-of-scope) behavior of silently
    // dropping unreadable runs from the manifest at startup.
    //
    // If dugite-lsm's on-disk page layout (see `sstable/page.rs`) ever
    // changes, these tests will need updating alongside it.

    /// Build a store with a single entry that has already been flushed to
    /// an on-disk SSTable page, then corrupt that page's CRC so any
    /// subsequent read of it returns `Err`. Returns the store and the input
    /// whose backing page is now corrupt.
    fn make_store_with_corrupt_entry() -> (UtxoStore, TransactionInput, TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let utxo_path = dir.path().join("utxo");

        let mut store = UtxoStore::open_with_config(&utxo_path, 0, 1, 1).unwrap();
        let input = make_input(1, 0);
        store.insert(input.clone(), make_output(5_000_000));
        store.flush().unwrap();

        let active_dir = utxo_path.join("active");
        let data_file = std::fs::read_dir(&active_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("data"))
            .expect("expected a run-*.data file after forced flush");

        let mut bytes = std::fs::read(&data_file).unwrap();
        assert!(
            bytes.len() > 32,
            "data file too small to corrupt within the data region"
        );
        // Byte 15 falls inside the page's data region (header is the first
        // 10 bytes; our 36-byte key starts at data-region offset 2), so
        // flipping it changes the payload without touching the page-header
        // fields (entry_count/data_end/crc32) that `Page::decode` reads
        // before it even gets to the CRC check.
        bytes[15] ^= 0xFF;
        std::fs::write(&data_file, &bytes).unwrap();

        (store, input, dir)
    }

    #[test]
    #[should_panic(expected = "FATAL: UtxoStore lookup get failed")]
    fn test_lookup_panics_on_lsm_read_error() {
        let (store, input, _dir) = make_store_with_corrupt_entry();
        let _ = store.lookup(&input);
    }

    #[test]
    #[should_panic(expected = "FATAL: UtxoStore contains get failed")]
    fn test_contains_panics_on_lsm_read_error() {
        let (store, input, _dir) = make_store_with_corrupt_entry();
        let _ = store.contains(&input);
    }

    #[test]
    #[should_panic(expected = "FATAL: UtxoStore remove get failed")]
    fn test_remove_panics_on_lsm_read_error() {
        let (mut store, input, _dir) = make_store_with_corrupt_entry();
        let _ = store.remove(&input);
    }

    /// Sanity check that the corruption helper does NOT panic on a
    /// genuinely-absent key (`Ok(None)` path) — only a real read error
    /// should trigger the panic policy above.
    #[test]
    fn test_lookup_returns_none_for_genuinely_missing_key() {
        let (store, _input, _dir) = make_store_with_corrupt_entry();
        let missing = make_input(0xEE, 0);
        assert_eq!(store.lookup(&missing), None);
        assert!(!store.contains(&missing));
    }

    // ===================================================================
    //  #1275: the value layout is versioned by a schema marker
    // ===================================================================

    /// An output whose native reference script carries non-canonical
    /// original bytes: `RequireTimeStart 1` as an indefinite-length array.
    fn output_with_script_bytes() -> TransactionOutput {
        let mut out = make_output(3_000_000);
        out.script_ref = Some(dugite_primitives::transaction::ScriptRef::NativeScript {
            script: dugite_primitives::transaction::NativeScript::InvalidBefore(
                dugite_primitives::time::SlotNo(1),
            ),
            raw_cbor: Some(vec![0x9f, 0x04, 0x01, 0xff]),
        });
        out
    }

    #[test]
    fn test_script_bytes_survive_reopen_and_store_snapshot() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("utxo");
        let input = make_input(0x42, 0);
        let out = output_with_script_bytes();
        {
            let mut store = UtxoStore::open(&path).unwrap();
            store.insert(input.clone(), out.clone());
            store.save_snapshot("s").unwrap();
        }
        let store = UtxoStore::open(&path).unwrap();
        assert_eq!(store.lookup(&input), Some(out.clone()));
        drop(store);
        let snap = UtxoStore::open_from_snapshot(&path, "s").unwrap();
        assert_eq!(snap.lookup(&input), Some(out));
    }

    #[test]
    fn test_new_store_records_current_schema() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("utxo");
        UtxoStore::check_schema(&path).expect("a missing directory is a new store");
        drop(UtxoStore::open(&path).unwrap());
        let marker = std::fs::read_to_string(path.join(SCHEMA_FILE)).unwrap();
        assert_eq!(marker.trim(), UTXO_STORE_SCHEMA_VERSION.to_string());
        UtxoStore::check_schema(&path).unwrap();
        // An existing empty directory is also a new store.
        let empty = dir.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        drop(UtxoStore::open(&empty).unwrap());
        UtxoStore::check_schema(&empty).unwrap();
    }

    /// A store written before the marker existed has its LSM files and no
    /// marker. Every open path must refuse it rather than decode its values as
    /// the new layout.
    #[test]
    fn test_dir_left_by_a_crash_before_the_marker_rename_is_a_new_store() {
        // `prepare_dir` writes the marker's temporary file and renames it.
        // A crash between the two leaves a directory holding only that file,
        // and nothing in the tree. It must open as a new store, not be
        // refused as an older layout.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("utxo-store");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join(SCHEMA_TMP_FILE), "2").unwrap();
        let store = UtxoStore::open(&path).expect("a crash before the rename leaves a new store");
        drop(store);
        let marker = std::fs::read_to_string(path.join(SCHEMA_FILE)).unwrap();
        assert_eq!(marker.trim(), UTXO_STORE_SCHEMA_VERSION.to_string());
        assert!(!path.join(SCHEMA_TMP_FILE).exists());

        // A directory holding anything else is still not new.
        let other = dir.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join(SCHEMA_TMP_FILE), "2").unwrap();
        std::fs::write(other.join("MANIFEST"), "x").unwrap();
        assert!(matches!(
            UtxoStore::open(&other),
            Err(UtxoStoreError::SchemaMismatch { .. })
        ));
    }

    #[test]
    fn test_store_without_marker_is_rejected_by_every_open() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("utxo");
        {
            let mut store = UtxoStore::open(&path).unwrap();
            store.insert(make_input(0x01, 0), make_output(1));
            store.save_snapshot("ledger").unwrap();
        }
        std::fs::remove_file(path.join(SCHEMA_FILE)).unwrap();

        let is_mismatch = |r: Result<UtxoStore, UtxoStoreError>| {
            matches!(r, Err(UtxoStoreError::SchemaMismatch { .. }))
        };
        assert!(matches!(
            UtxoStore::check_schema(&path),
            Err(UtxoStoreError::SchemaMismatch { .. })
        ));
        assert!(is_mismatch(UtxoStore::open(&path)));
        assert!(is_mismatch(UtxoStore::open_with_config(&path, 1, 1, 10)));
        assert!(is_mismatch(UtxoStore::open_from_snapshot(&path, "ledger")));
        assert!(
            !path.join(SCHEMA_FILE).exists(),
            "a rejected open must not stamp the old store as current"
        );
    }

    #[test]
    fn test_store_with_other_schema_is_rejected() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("utxo");
        drop(UtxoStore::open(&path).unwrap());
        std::fs::write(path.join(SCHEMA_FILE), "1\n").unwrap();
        let err = UtxoStore::open(&path).unwrap_err();
        let UtxoStoreError::SchemaMismatch {
            found, expected, ..
        } = err
        else {
            panic!("expected SchemaMismatch, got {err:?}");
        };
        assert_eq!((found.as_str(), expected), ("1", UTXO_STORE_SCHEMA_VERSION));
    }

    // ── an entry that does not decode ────────────────────────────────────

    /// A store with one good entry and one whose key and value are written as
    /// they are: intact pages, but not what `encode_key`/`encode_value` write.
    fn store_with_raw_entry(key: &Key, value: &[u8]) -> (UtxoStore, TransactionInput) {
        let mut store = UtxoStore::new_temp().unwrap();
        let healthy = make_input(0x11, 0);
        store.insert(healthy.clone(), make_output(1_000_000));
        store.tree.insert(key, &Value::from(value)).unwrap();
        (store, healthy)
    }

    /// Such an entry is in the set, so no read may answer that it is not, and
    /// no scan may leave it out: each stops, as a failed read does.
    #[test]
    fn test_an_undecodable_entry_is_a_failure_not_an_absent_utxo() {
        use std::panic::{catch_unwind, AssertUnwindSafe};
        let bad = make_input(0x22, 0);
        let garbage: &[u8] = &[0xDE, 0xAD, 0xBE];
        type Use = fn(&mut UtxoStore, &TransactionInput);
        let uses: [(&str, Use); 6] = [
            ("lookup", |s, bad| drop(s.lookup(bad))),
            ("remove", |s, bad| drop(s.remove(bad))),
            ("scan", |s, _| s.scan_all(|_, _| ())),
            ("scan", |s, _| drop(s.iter())),
            ("scan", |s, _| _ = s.count_entries()),
            ("scan", |s, _| s.rebuild_address_index()),
        ];
        for (operation, use_it) in uses {
            let (mut store, healthy) = store_with_raw_entry(&encode_key(&bad), garbage);
            assert!(store.lookup(&healthy).is_some(), "control");
            let used = catch_unwind(AssertUnwindSafe(|| use_it(&mut store, &bad)));
            assert!(used.is_err(), "{operation}");
            let failure = store.failure().expect("kept").clone();
            assert_eq!(failure.operation, operation);
            let which = format!("{}#0 does not decode", bad.transaction_id);
            assert!(failure.error.contains(&which), "{failure}");
            assert!(store.save_snapshot("s").is_err(), "{operation}");
        }

        // The same for a view of the store, and the store stops with it.
        type Read = fn(&UtxoReadView, &TransactionInput);
        let reads: [(&str, Read); 2] = [
            ("lookup", |v, bad| drop(v.lookup(bad))),
            ("scan", |v, _| v.scan_while(|_, _| true)),
        ];
        for (operation, read) in reads {
            let (store, healthy) = store_with_raw_entry(&encode_key(&bad), garbage);
            let view = store.read_view();
            assert!(view.lookup(&healthy).is_some(), "control");
            let used = catch_unwind(AssertUnwindSafe(|| read(&view, &bad)));
            assert!(used.is_err(), "view: {operation}");
            assert_eq!(store.failure().expect("kept").operation, operation);
        }

        let (store, _) = store_with_raw_entry(&Key::from([0x22, 1, 2]), garbage);
        let scan = catch_unwind(AssertUnwindSafe(|| store.scan_all(|_, _| ())));
        assert!(scan.is_err());
        let failure = store.failure().expect("kept");
        assert_eq!(failure.error, "a stored key has 3 bytes");
    }

    /// A store in an older layout is refused before anything is read from it,
    /// so the node rebuilds it instead of stopping at the first value.
    #[test]
    fn test_a_store_in_an_older_layout_is_refused_before_a_value_is_read() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("utxo");
        let mut store = UtxoStore::open(&path).unwrap();
        let bad = encode_key(&make_input(0x22, 0));
        store
            .tree
            .insert(&bad, &Value::from(&[1u8, 2][..]))
            .unwrap();
        store.save_snapshot("s").unwrap();
        drop(store);
        // 3 is the last one without checksums.
        for older in ["2\n", "3\n"] {
            std::fs::write(path.join(SCHEMA_FILE), older).unwrap();
            for opened in [
                UtxoStore::open(&path),
                UtxoStore::open_from_snapshot(&path, "s"),
            ] {
                let e = opened.expect_err("refused");
                assert!(matches!(e, UtxoStoreError::SchemaMismatch { .. }), "{e}");
            }
        }
    }

    /// A restore that stops half-way is a failure of the store. One whose
    /// snapshot is missing or bad has changed nothing and is none.
    #[cfg(unix)]
    #[test]
    fn test_a_restore_that_stops_half_way_is_a_failure() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("utxo");
        let mut store = UtxoStore::open(&path).unwrap();
        let input = make_input(1, 0);
        store.insert(input.clone(), make_output(5));
        store.save_snapshot("s").unwrap();
        assert!(store.restore_from_snapshot("none").is_err());
        assert_eq!(store.failure(), None);
        assert!(store.lookup(&input).is_some());

        // A directory where the restore writes its manifest.
        std::fs::create_dir(path.join("MANIFEST.tmp")).unwrap();
        let e = store.restore_from_snapshot("s").unwrap_err();
        assert!(matches!(e, UtxoStoreError::Failed(_)), "{e:?}");
        assert_eq!(store.failure().unwrap().operation, "restore");
        assert!(store.delete_snapshot("s").is_err());
        assert!(store.rename_snapshot("s", "t").is_err());
        assert_eq!(store.list_snapshots(), ["s"]);
    }

    fn store_image(dir: &Path) -> std::collections::BTreeMap<std::path::PathBuf, Option<Vec<u8>>> {
        fn walk(
            root: &Path,
            dir: &Path,
            out: &mut std::collections::BTreeMap<std::path::PathBuf, Option<Vec<u8>>>,
        ) {
            for e in std::fs::read_dir(dir).unwrap() {
                let e = e.unwrap();
                let rel = e.path().strip_prefix(root).unwrap().to_path_buf();
                if e.file_type().unwrap().is_dir() {
                    out.insert(rel, None);
                    walk(root, &e.path(), out);
                } else {
                    out.insert(rel, Some(std::fs::read(e.path()).unwrap()));
                }
            }
        }
        let mut out = std::collections::BTreeMap::new();
        walk(dir, dir, &mut out);
        out
    }

    fn run_files(dir: &Path) -> Vec<std::path::PathBuf> {
        let mut v: Vec<_> = std::fs::read_dir(dir.join("active"))
            .map(|r| r.map(|e| e.unwrap().path()).collect())
            .unwrap_or_default();
        v.sort();
        v
    }

    /// A store opened through `UtxoStore::open` has its manifest from creation.
    #[test]
    fn test_a_fresh_store_has_a_manifest_at_creation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("utxo-store");
        let store = UtxoStore::open(&path).unwrap();
        assert!(path.join("MANIFEST").exists());
        drop(store);
    }

    /// A store with runs and no manifest is a damaged store through the real
    /// `UtxoStore::open`: typed, `is_damaged`, and not one run is deleted.
    #[test]
    fn test_open_with_runs_and_no_manifest_is_damaged_and_deletes_no_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("utxo-store");
        {
            let mut store = UtxoStore::open(&path).unwrap();
            store.insert(make_input(1, 0), make_output(5_000_000));
            store.flush().unwrap();
        }
        let runs = run_files(&path);
        assert!(!runs.is_empty(), "control: a flush wrote runs");
        std::fs::remove_file(path.join("MANIFEST")).unwrap();
        let before = store_image(&path);

        let Err(err) = UtxoStore::open(&path) else {
            panic!("must not open as an empty store");
        };
        assert!(err.is_damaged(), "{err}");
        assert!(
            matches!(
                err,
                UtxoStoreError::Lsm(dugite_lsm::Error::ManifestMissing { .. })
            ),
            "{err}"
        );
        assert_eq!(run_files(&path), runs, "no run was deleted");
        let mut after = store_image(&path);
        let mut before = before;
        after.remove(Path::new("lock"));
        before.remove(Path::new("lock"));
        assert_eq!(before, after, "the refusal writes nothing");
    }

    /// The read-only snapshot open of a store with no lock file writes nothing
    /// and creates no lock file.
    #[test]
    fn test_open_from_snapshot_read_only_writes_nothing_and_takes_no_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("utxo-store");
        {
            let mut store = UtxoStore::open(&path).unwrap();
            store.insert(make_input(1, 0), make_output(5_000_000));
            store.save_snapshot("slot-1").unwrap();
            store.insert(make_input(2, 0), make_output(6_000_000));
            store.flush().unwrap();
        }
        std::fs::remove_file(path.join("lock")).unwrap();
        let before = store_image(&path);
        let store = UtxoStore::open_from_snapshot_read_only(&path, "slot-1").unwrap();
        assert!(store.lookup(&make_input(1, 0)).is_some());
        assert!(
            store.lookup(&make_input(2, 0)).is_none(),
            "the live state is not read"
        );
        drop(store);
        assert!(!path.join("lock").exists(), "no lock file was created");
        assert_eq!(before, store_image(&path), "nothing was written");
    }

    /// The first failure is kept, told once, and ends every use of the store,
    /// also when its cause has passed.
    #[test]
    fn test_a_store_is_not_used_after_a_failure() {
        use std::panic::{catch_unwind, AssertUnwindSafe};
        let dir = tempfile::tempdir().unwrap();
        let mut store = UtxoStore::open(dir.path()).unwrap();
        let told = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let t = told.clone();
        store.on_failure(move |f| t.lock().push(f.clone()));
        let input = make_input(1, 0);
        store.insert(input.clone(), make_output(5));
        store.save_snapshot("before").unwrap();
        store.insert(make_input(2, 0), make_output(6));

        // A directory where the manifest is written: the flush cannot finish.
        let obstacle = dir.path().join("MANIFEST.tmp");
        std::fs::create_dir(&obstacle).unwrap();
        let first = match store.save_snapshot("after") {
            Err(UtxoStoreError::Failed(f)) => f,
            other => panic!("expected the failure, got {other:?}"),
        };
        assert_eq!(first.operation, "snapshot");
        assert!(!first.disk_full && !first.out_of_file_handles);
        std::fs::remove_dir(&obstacle).unwrap();

        assert_eq!(store.failure(), Some(&first));
        let same = |r: Result<(), UtxoStoreError>| match r {
            Err(UtxoStoreError::Failed(f)) => assert_eq!(f, first),
            other => panic!("expected the first failure, got {other:?}"),
        };
        same(store.save_snapshot("after"));
        same(store.flush());
        same(store.restore_from_snapshot("before"));
        let mut panics = |f: &mut dyn FnMut(&mut UtxoStore)| {
            assert!(catch_unwind(AssertUnwindSafe(|| f(&mut store))).is_err());
        };
        panics(&mut |s| drop(s.lookup(&input)));
        panics(&mut |s| _ = s.contains(&input));
        panics(&mut |s| _ = s.holds_entries());
        panics(&mut |s| drop(s.iter()));
        panics(&mut |s| s.insert(make_input(3, 0), make_output(7)));
        panics(&mut |s| drop(s.remove(&input)));
        panics(&mut |s| {
            drop(s.apply_block_batch(&[&[]], &[(&TransactionHash::from_bytes([9; 32]), &[])]))
        });
        assert_eq!(*told.lock(), std::slice::from_ref(&first), "told once");
        assert_eq!(store.list_snapshots(), ["before"]);

        // A hook set after the failure is told at once.
        let t = told.clone();
        store.on_failure(move |f| t.lock().push(f.clone()));
        assert_eq!(told.lock().len(), 2);
    }

    /// A read that fails in a view is the store's failure: the hook is told once, also one
    /// that was set after the view was taken, and neither the store nor another view of it is
    /// read again.
    #[test]
    fn test_a_read_error_in_a_view_stops_the_store() {
        use std::panic::{catch_unwind, AssertUnwindSafe};
        type Read = fn(&UtxoReadView, &TransactionInput);
        let reads: [(&str, Read); 3] = [
            ("lookup get", |v, input| drop(v.lookup(input))),
            ("contains get", |v, input| _ = v.contains(input)),
            ("scan range", |v, _| v.scan_while(|_, _| true)),
        ];
        for (operation, read) in reads {
            let (mut store, input, _dir) = make_store_with_corrupt_entry();
            let (view, other) = (store.read_view(), store.read_view());
            let told = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let t = told.clone();
            store.on_failure(move |f| t.lock().push(f.clone()));

            assert!(catch_unwind(AssertUnwindSafe(|| read(&view, &input))).is_err());
            let first = store.failure().expect("kept").clone();
            assert_eq!(first.operation, operation);
            assert_eq!(*told.lock(), std::slice::from_ref(&first));

            // Not in the store, so a read of it would answer without an error.
            let absent = make_input(9, 0);
            assert!(catch_unwind(AssertUnwindSafe(|| store.lookup(&absent))).is_err());
            assert!(catch_unwind(AssertUnwindSafe(|| other.lookup(&absent))).is_err());
            assert!(store.save_snapshot("s").is_err());
            assert_eq!(told.lock().len(), 1, "told once");
        }
    }

    /// A read that fails is such a failure too, and the cause is recognised.
    #[test]
    fn test_a_read_error_is_kept_with_its_cause() {
        let (store, input, _dir) = make_store_with_corrupt_entry();
        let read = std::panic::AssertUnwindSafe(|| store.lookup(&input));
        assert!(std::panic::catch_unwind(read).is_err());
        assert_eq!(store.failure().unwrap().operation, "lookup get");

        let cause = |code: i32| {
            let store = UtxoStore::new_temp().unwrap();
            let f = store
                .failures
                .failed("flush", &std::io::Error::from_raw_os_error(code).into());
            (f.disk_full, f.out_of_file_handles)
        };
        #[cfg(unix)]
        {
            assert_eq!(cause(28), (true, false), "ENOSPC");
            assert_eq!(cause(24), (false, true), "EMFILE");
            assert_eq!(cause(23), (false, true), "ENFILE");
            assert_eq!(cause(5), (false, false), "EIO");
        }
    }
}
