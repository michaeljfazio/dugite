//! Ledger state snapshot persistence: save, load, and UTxO store attachment.
//!
//! # Snapshot format
//!
//! All snapshots use bincode serialization of [`LedgerStateSnapshot`](super::snapshot_format::LedgerStateSnapshot).  The on-disk
//! layout is:
//!
//! ```text
//! [4 bytes]  magic  "DUGT"
//! [1 byte]   version (SNAPSHOT_VERSION)
//! [32 bytes] blake2b-256 checksum of the payload
//! [N bytes]  bincode payload (LedgerState)
//! ```
//!
//! Two legacy formats are also supported for backwards compatibility:
//! - **Legacy with checksum** – `DUGT` + 32-byte checksum + data (no version byte)
//! - **Legacy raw** – plain bincode with no header at all
//!
//! # Version policy
//!
//! Increment `SNAPSHOT_VERSION` whenever the serialized `LedgerState` layout
//! changes (adding, removing, or reordering fields).  Because bincode is
//! positional and not self-describing, structural changes break existing
//! snapshots.  This is acceptable — snapshots are an optimization, not critical
//! data.  The node can always reconstruct state from the chain.
//!
//! # Backend meta sidecar
//!
//! Each snapshot file `foo.bin` is accompanied by a JSON sidecar `foo.meta.json`
//! that records the UTxO backend used when the snapshot was taken.  On load,
//! callers use [`check_snapshot_backend_match`] to reject snapshots made with
//! a structurally-incompatible backend before loading the full bincode payload
//! — mirroring Haskell's `MetadataBackendMismatch` in `InitFailureRead`.  The
//! one asymmetric exception is a `dugite-mem` snapshot loaded under the
//! `dugite-lsm` backend: its inline UTxOs are *convertible* into the LSM store
//! at attach time (see [`BackendCheckResult::Convertible`]), so it is loaded
//! and migrated inline rather than discarded — the dugite analogue of Haskell's
//! offline `snapshot-converter` (`SnapshotConversion`, mem → LSM).  Missing
//! sidecars are handled via [`infer_backend_from_snapshot`] (back-compat for
//! existing `db-mainnet` snapshots that pre-date this feature).

use super::{LedgerError, LedgerState, MAX_SNAPSHOT_SIZE};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tracing::{debug, error, info, warn};

// ─── Backend tag ─────────────────────────────────────────────────────────────

/// UTxO storage backend tag embedded in a snapshot's `.meta.json` sidecar.
///
/// Mirrors Haskell's `UTxOHDMemSnapshot` / `UTxOHDLSMSnapshot` in
/// `Ouroboros.Consensus.Storage.LedgerDB.Snapshots` — a discriminant that
/// lets the loader detect backend mismatches before touching the bincode
/// payload (which is observationally equivalent across backends but
/// structurally incompatible: LSM snapshots have an empty `utxo_set`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SnapshotBackend {
    /// In-memory HashMap backend (`utxo_set` is non-empty in the `.bin`).
    DugiteMem,
    /// LSM on-disk backend (`utxo_set` is empty in the `.bin`; UTxOs live
    /// in the adjacent `utxo-store/` LSM directory).
    DugiteLsm,
}

impl SnapshotBackend {
    /// The canonical string tag written into `meta.json`.
    pub fn as_tag(self) -> &'static str {
        match self {
            SnapshotBackend::DugiteMem => "dugite-mem",
            SnapshotBackend::DugiteLsm => "dugite-lsm",
        }
    }

    /// Parse a tag string back to a [`SnapshotBackend`].
    pub fn from_tag(s: &str) -> Option<Self> {
        match s {
            "dugite-mem" => Some(SnapshotBackend::DugiteMem),
            "dugite-lsm" => Some(SnapshotBackend::DugiteLsm),
            _ => None,
        }
    }
}

// ─── Meta sidecar ────────────────────────────────────────────────────────────

/// JSON sidecar written next to each `.bin` snapshot file.
///
/// Written atomically (tmp + rename) after every successful `.bin` write, and
/// one that was there is removed before it. So a crash between the two leaves a
/// `.bin` without a sidecar, never with that of another file, and the next start
/// passes it over ([`SnapshotMeta::examine`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotMeta {
    /// Backend tag — must match the running node's configured backend.
    pub backend: String,
    /// Snapshot format version (`SNAPSHOT_VERSION`) at write time.
    pub snapshot_version: u8,
    /// Ledger tip slot (0 = origin).
    pub slot: u64,
    /// Ledger epoch number.
    pub epoch: u64,
    /// Number of UTxO entries at snapshot time (for diagnostics).
    pub utxo_count: u64,
    /// Blake2b-256 checksum of the bincode payload (hex, matches header bytes 5..37).
    pub state_checksum: String,
    /// The ledger tip's block hash (hex); `None` at Origin and in sidecars
    /// written before this field existed. Lets the node tell which chain a
    /// snapshot is on without loading it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tip_hash: Option<String>,
}

/// What a start finds beside a ledger snapshot ([`SnapshotMeta::examine`]).
#[derive(Debug, Clone)]
pub enum Sidecar {
    /// There is none.
    Missing,
    /// It was written for the snapshot.
    Own(SnapshotMeta),
    /// The two do not belong together, or the sidecar does not parse: one of them is
    /// not what was written. The reason.
    Damaged(String),
    /// Whole, but it names another checksum than the snapshot's header. The reason.
    Foreign(String),
    /// Not this snapshot's or not whole, and the snapshot has the format of another
    /// version: that is never damage.
    OtherVersion,
}

impl SnapshotMeta {
    /// The sidecar of `bin_path` as cardano-node judges the `meta` of a snapshot
    /// (ouroboros-consensus 5.5.0.0, `LedgerDB/Snapshots.hs` L357-371 and
    /// `LedgerDB/V2/LSM.hs` L584-588): no sidecar is one case, a bad one or another
    /// checksum the other. The snapshot's own bytes are compared with its header by
    /// [`LedgerState::load_snapshot`]. An error is a failed read of the sidecar. When the
    /// header cannot be read the sidecar counts, and whoever loads the file meets the
    /// error.
    pub fn examine(bin_path: &Path) -> Result<Sidecar, UnreadableStoreSnapshot> {
        let meta_path = Self::sidecar_path(bin_path);
        let raw = match std::fs::read(&meta_path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Sidecar::Missing),
            Err(e) => return Err(UnreadableStoreSnapshot::new(&meta_path, &e)),
        };
        let meta: SnapshotMeta = match serde_json::from_slice(&raw) {
            Ok(meta) => meta,
            // Before anything counts as damage.
            Err(_) if has_other_version(bin_path)? => return Ok(Sidecar::OtherVersion),
            Err(e) => {
                return Ok(Sidecar::Damaged(format!(
                    "its sidecar {} does not parse: {e}",
                    meta_path.display()
                )))
            }
        };
        Ok(match header_checksum(bin_path) {
            Ok(Some(found)) if found != meta.state_checksum && has_other_version(bin_path)? => {
                Sidecar::OtherVersion
            }
            Ok(Some(found)) if found != meta.state_checksum => Sidecar::Foreign(format!(
                "its sidecar {} names another checksum: expected {}, found {found}",
                meta_path.display(),
                meta.state_checksum
            )),
            Ok(None) => Sidecar::Damaged("it is too short, or has no DUGT header".into()),
            Ok(Some(_)) | Err(_) => Sidecar::Own(meta),
        })
    }

    /// The sidecar for the snapshot at `bin_path`, which `state` was loaded from. One that
    /// holds no UTxOs is taken for one that keeps them in the store, as a node with
    /// UTxOs in memory must not start without any.
    pub fn of_loaded(
        bin_path: &Path,
        state: &LedgerState,
    ) -> Result<SnapshotMeta, UnreadableStoreSnapshot> {
        let state_checksum = header_checksum(bin_path)?.ok_or_else(|| {
            let e = std::io::Error::other("the file changed while it was read");
            UnreadableStoreSnapshot::new(bin_path, &e)
        })?;
        let backend = if state.utxo.utxo_set.is_empty() {
            SnapshotBackend::DugiteLsm
        } else {
            SnapshotBackend::DugiteMem
        };
        Ok(SnapshotMeta {
            backend: backend.as_tag().to_string(),
            snapshot_version: LedgerState::SNAPSHOT_VERSION,
            slot: state.tip.point.slot().map(|s| s.0).unwrap_or(0),
            epoch: state.epoch.0,
            utxo_count: state.utxo.utxo_set.len() as u64,
            state_checksum,
            tip_hash: state.tip.point.hash().map(|h| h.to_hex()),
        })
    }

    /// Derive the sidecar path for a given snapshot `.bin` path.
    ///
    /// `ledger-snapshot-epoch5-slot12345.bin` → `ledger-snapshot-epoch5-slot12345.meta.json`
    pub fn sidecar_path(bin_path: &Path) -> PathBuf {
        let mut s = bin_path.as_os_str().to_owned();
        s.push(".meta.json");
        PathBuf::from(s)
    }

    /// Write `self` atomically as the sidecar next to `bin_path`.
    ///
    /// Uses a `.meta.json.tmp` staging file + rename for crash-safety.  A
    /// partial write never replaces an existing consistent sidecar, not even after a
    /// power loss: a start deletes a snapshot whose sidecar does not parse.
    pub fn write_atomic(&self, bin_path: &Path) -> std::io::Result<()> {
        let meta_path = Self::sidecar_path(bin_path);
        let tmp_path = {
            let mut s = meta_path.as_os_str().to_owned();
            s.push(".tmp");
            PathBuf::from(s)
        };
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        std::fs::write(&tmp_path, json.as_bytes())?;
        durable::rename(&tmp_path, &meta_path)
    }

    /// Remove the sidecar of `bin_path`, if there is one.
    pub fn remove(bin_path: &Path) -> std::io::Result<()> {
        let sidecar = Self::sidecar_path(bin_path);
        match std::fs::remove_file(&sidecar) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
            Ok(()) => {
                durable::note("remove", &sidecar);
                Ok(())
            }
        }
    }

    /// Whether this sidecar was written for the snapshot that is at `bin_path` now:
    /// the checksum in the file's header is the one it names. Reads the header only.
    /// A file without the `DUGT` header is described by none.
    pub fn describes(&self, bin_path: &Path) -> Result<bool, UnreadableStoreSnapshot> {
        Ok(header_checksum(bin_path)?.is_some_and(|checksum| self.state_checksum == checksum))
    }

    /// [`Self::read`], where a sidecar written for another file is `None`: nothing in
    /// it is this one's. When the snapshot's header cannot be read the sidecar counts,
    /// and whoever loads the file meets the error.
    pub fn read_own(bin_path: &Path) -> Result<Option<SnapshotMeta>, UnreadableStoreSnapshot> {
        let meta = Self::read(bin_path)?;
        if let Some(Ok(false)) = meta.as_ref().map(|m| m.describes(bin_path)) {
            warn!(
                snapshot = %bin_path.display(),
                "The sidecar beside this ledger snapshot was written for another one (the \
                 checksum differs): it is not used"
            );
            return Ok(None);
        }
        Ok(meta)
    }

    /// Load the sidecar for `bin_path`, or `None` if the file does not exist.
    ///
    /// Returns `None` (not `Err`) for missing sidecars so callers can apply
    /// the back-compat inference path ([`infer_backend_from_snapshot`]). One
    /// that cannot be read is `None` too: decide nothing destructive on it, see
    /// [`Self::read`].
    pub fn load(bin_path: &Path) -> Option<SnapshotMeta> {
        Self::read(bin_path).ok().flatten()
    }

    /// [`Self::load`], where a failed read is an error. `None` is a sidecar that
    /// does not exist or does not parse.
    pub fn read(bin_path: &Path) -> Result<Option<SnapshotMeta>, UnreadableStoreSnapshot> {
        let meta_path = Self::sidecar_path(bin_path);
        let raw = match std::fs::read(&meta_path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(UnreadableStoreSnapshot::new(&meta_path, &e)),
        };
        Ok(serde_json::from_slice(&raw)
            .map_err(|e| {
                warn!(
                    path = %meta_path.display(),
                    "Failed to parse snapshot meta sidecar: {e} — treating as absent"
                );
                e
            })
            .ok())
    }
}

/// The checksum in the header of the snapshot at `bin_path`; `None` without a whole
/// header.
fn header_checksum(bin_path: &Path) -> Result<Option<String>, UnreadableStoreSnapshot> {
    let mut header = [0u8; 37];
    let read = std::fs::File::open(bin_path)
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut header));
    match read {
        Ok(()) if &header[..4] == b"DUGT" => Ok(Some(hex(&header[5..]))),
        Err(e) if e.kind() != std::io::ErrorKind::UnexpectedEof => {
            Err(UnreadableStoreSnapshot::new(bin_path, &e))
        }
        _ => Ok(None),
    }
}

/// Whether the file at `bin_path` is a snapshot in the format of another version.
fn has_other_version(bin_path: &Path) -> Result<bool, UnreadableStoreSnapshot> {
    let mut start = [0u8; 5];
    match std::fs::File::open(bin_path)
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut start))
    {
        Ok(()) => Ok(&start[..4] == b"DUGT" && start[4] != LedgerState::SNAPSHOT_VERSION),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(UnreadableStoreSnapshot::new(bin_path, &e)),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ─── Infer backend from snapshot bytes (back-compat) ─────────────────────────

/// Infer the backend from a loaded `LedgerState` and the adjacent filesystem.
///
/// Used when no `.meta.json` sidecar exists (snapshots written before this
/// feature was added — e.g. `db-mainnet` epoch-329 LSM snapshot).
///
/// Rule:
/// - If `utxo_set` is non-empty → `DugiteMem` (UTxOs are in the bincode).
/// - If `utxo_set` is empty AND a `utxo-store` directory exists in `db_path`
///   → `DugiteLsm` (UTxOs live in the LSM tree).
/// - If `utxo_set` is empty AND no `utxo-store` exists → cannot determine;
///   return `None` (caller should accept provisionally).
pub fn infer_backend_from_snapshot(state: &LedgerState, db_path: &Path) -> Option<SnapshotBackend> {
    if !state.utxo.utxo_set.is_empty() {
        return Some(SnapshotBackend::DugiteMem);
    }
    let utxo_store_path = db_path.join("utxo-store");
    if utxo_store_path.exists() {
        return Some(SnapshotBackend::DugiteLsm);
    }
    // Empty utxo_set and no utxo-store: fresh ledger or unknown — cannot infer.
    None
}

/// Renames that a power loss cannot undo or leave with an empty file.
mod durable {
    use std::fs::File;
    use std::path::Path;

    #[cfg(test)]
    thread_local! {
        /// What was synced, removed or renamed on this thread, in order.
        pub(super) static STEPS: std::cell::RefCell<Vec<String>> =
            const { std::cell::RefCell::new(Vec::new()) };
        /// The error code every sync of a folder fails with on this thread.
        pub(super) static FOLDER_SYNCS_FAIL: std::cell::Cell<Option<i32>> =
            const { std::cell::Cell::new(None) };
    }

    pub(super) fn note(_what: &str, _path: &Path) {
        #[cfg(test)]
        STEPS.with_borrow_mut(|steps| {
            let name = _path.file_name().unwrap_or_default().to_string_lossy();
            steps.push(format!("{_what} {name}"));
        });
    }

    /// Sync `from`, rename it to `to`, and sync the folder.
    pub(super) fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
        let file = std::fs::OpenOptions::new().write(true).open(from)?;
        dugite_lsm::fsync::sync_file(&file)?;
        note("sync", from);
        std::fs::rename(from, to)?;
        note("rename to", to);
        sync_parent(to)
    }

    /// Sync the folder `path` is in, if the file system can.
    pub(super) fn sync_parent(path: &Path) -> std::io::Result<()> {
        let dir = match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        dugite_lsm::fsync::sync_dir_by(dir, |dir, way| {
            #[cfg(test)]
            if let Some(code) = FOLDER_SYNCS_FAIL.get() {
                return Err(std::io::Error::from_raw_os_error(code));
            }
            way.sync(dir)
        })?;
        note("sync the folder of", path);
        Ok(())
    }

    /// A file that is synced each time another `piece` bytes are written to it.
    ///
    /// A stop gives the save up when no byte of it was written for some time
    /// ([`super::save_progress`]). One sync of the whole file, 1.5 GB on mainnet, could
    /// take longer than that on a slow disk, and every stop would lose its save.
    pub(super) struct InPieces {
        pub(super) file: File,
        pub(super) piece: usize,
        pub(super) not_synced: usize,
    }

    impl InPieces {
        pub(super) fn new(file: File) -> Self {
            Self {
                file,
                piece: 64 << 20,
                not_synced: 0,
            }
        }
    }

    impl std::io::Write for InPieces {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.not_synced >= self.piece {
                dugite_lsm::fsync::sync_file(&self.file)?;
                note("sync", Path::new("a piece"));
                self.not_synced = 0;
            }
            let n = self.file.write(bytes)?;
            self.not_synced += n;
            Ok(n)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.file.flush()
        }
    }

    impl std::io::Seek for InPieces {
        fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
            self.file.seek(to)
        }
    }
}

// ─── Backend mismatch guard ───────────────────────────────────────────────────

/// Outcome of a backend-mismatch check.  The caller decides how to handle
/// each variant; typically `Mismatch` → skip the snapshot and try the next.
#[derive(Debug, PartialEq, Eq)]
pub enum BackendCheckResult {
    /// Backend matches the configured one (or cannot be determined). Safe to use.
    Ok,
    /// The snapshot was made with the in-memory backend (`dugite-mem`, UTxOs
    /// inline in the `.bin`) but the node is configured for the LSM backend
    /// (`dugite-lsm`). This asymmetric pair is *convertible at load time*: the
    /// inline `utxo_set` is migrated into the freshly-opened LSM store by the
    /// node's existing `attach_utxo_store` drain, so the snapshot can be loaded
    /// rather than discarded.
    ///
    /// This is the dugite analogue of Haskell's offline `snapshot-converter`
    /// (`Ouroboros.Consensus.Cardano.SnapshotConversion`, which converts a
    /// `UTxOHDMemSnapshot` to a `UTxOHDLSMSnapshot`). Because dugite's `.bin`
    /// payload is backend-agnostic (the only structural difference is whether
    /// `utxo_set` is populated inline), the conversion is performed inline on
    /// the first `run --utxo-backend lsm` after a `mithril-import` instead of
    /// forcing a full from-genesis replay.
    ///
    /// The reverse pairing (an LSM snapshot under the in-memory backend) is
    /// **not** convertible at load — those UTxOs live in the adjacent
    /// `utxo-store/` LSM tree, not inline — and remains a [`Mismatch`].
    ///
    /// [`Mismatch`]: BackendCheckResult::Mismatch
    Convertible {
        snapshot_backend: SnapshotBackend,
        configured_backend: SnapshotBackend,
    },
    /// The snapshot was made with a different backend and cannot be converted
    /// at load time. Must not be loaded.
    Mismatch {
        snapshot_backend: SnapshotBackend,
        configured_backend: SnapshotBackend,
    },
}

/// Classify a concrete `(snapshot_backend, configured_backend)` pair into the
/// load-time outcome. Centralised so the explicit-sidecar path and the
/// inference fallback share one rule.
///
/// * Equal backends → [`BackendCheckResult::Ok`].
/// * `DugiteMem` snapshot under a `DugiteLsm` node → [`BackendCheckResult::Convertible`]
///   (inline UTxOs are drained into the LSM store at attach time).
/// * Any other unequal pair → [`BackendCheckResult::Mismatch`].
fn classify_backend_pair(
    snapshot_backend: SnapshotBackend,
    configured_backend: SnapshotBackend,
) -> BackendCheckResult {
    match (snapshot_backend, configured_backend) {
        (a, b) if a == b => BackendCheckResult::Ok,
        (SnapshotBackend::DugiteMem, SnapshotBackend::DugiteLsm) => {
            BackendCheckResult::Convertible {
                snapshot_backend,
                configured_backend,
            }
        }
        _ => BackendCheckResult::Mismatch {
            snapshot_backend,
            configured_backend,
        },
    }
}

/// Check whether the meta sidecar's backend matches `configured_backend`.
///
/// `bin_path` is the path to the `.bin` snapshot file.  The sidecar is read
/// lazily inside this function.  If the sidecar is absent, `state` and
/// `db_path` are used for inference via [`infer_backend_from_snapshot`].
///
/// Returns [`BackendCheckResult::Ok`] when:
/// - The sidecar matches the configured backend.
/// - No sidecar exists and inference yields the same backend or is indeterminate.
///
/// Returns [`BackendCheckResult::Convertible`] when the snapshot is a
/// `dugite-mem` snapshot loaded under a `dugite-lsm` node — the inline UTxOs
/// can be migrated into the LSM store at attach time (see the variant docs).
///
/// Returns [`BackendCheckResult::Mismatch`] when the sidecar (or inference)
/// conclusively identifies a *different*, non-convertible backend from
/// `configured_backend`.
pub fn check_snapshot_backend_match(
    bin_path: &Path,
    state: &LedgerState,
    db_path: &Path,
    configured_backend: SnapshotBackend,
) -> BackendCheckResult {
    // Try explicit sidecar first.
    if let Some(meta) = SnapshotMeta::read_own(bin_path).ok().flatten() {
        if let Some(snap_backend) = SnapshotBackend::from_tag(&meta.backend) {
            return classify_backend_pair(snap_backend, configured_backend);
        }
        // Unknown tag string — treat as indeterminate; accept provisionally.
        warn!(
            backend_tag = %meta.backend,
            "Unknown snapshot backend tag in meta sidecar — accepting provisionally"
        );
        return BackendCheckResult::Ok;
    }

    // No sidecar — fall back to inference (back-compat for pre-meta snapshots).
    if let Some(inferred) = infer_backend_from_snapshot(state, db_path) {
        return classify_backend_pair(inferred, configured_backend);
    }
    // Could not be determined — accept provisionally.
    BackendCheckResult::Ok
}

/// Quarantine extension applied to snapshot files whose on-disk format
/// version is older than [`LedgerState::SNAPSHOT_VERSION`] and for which
/// no in-place migration path exists.
///
/// The file is renamed `<name>.bin` → `<name>.bin.vNN-unreadable` (where
/// `NN` is the snapshot's version byte). This:
///
///   1. Preserves the bytes for post-mortem analysis instead of silently
///      losing them when the caller falls through to a fresh-ledger start.
///   2. Removes the file from [`crate::startup::enumerate_snapshots`] (which
///      filters by the `.bin` suffix) so the next restart does not retry the
///      same unreadable snapshot in a loop.
///   3. Keeps the rename **inside** the database directory so operators
///      can find and inspect (or delete) it without hunting elsewhere on
///      the filesystem.
///
/// See issue #609.
const QUARANTINE_SUFFIX_PREFIX: &str = "v";
const QUARANTINE_SUFFIX_TAIL: &str = "-unreadable";

/// Refuse a state whose active slot coefficient no genesis can have. The windows of the
/// chain divide by it, and a zero one makes them endless.
///
/// The range is cardano-ledger's `PositiveUnitInterval`: from `1 / 10^19` to 1
/// (95b369053fd3, `BaseTypes.hs` L509-510 and L530-532).
fn check_active_slot_coefficients(state: &LedgerState) -> Result<(), LedgerError> {
    const MAX_INVERSE: u128 = 10_000_000_000_000_000_000;
    let gov = &state.gov.governance;
    let future = match &gov.future_pparams {
        super::FuturePParams::DefinitePParamsUpdate(pp)
        | super::FuturePParams::PotentialPParamsUpdate(Some(pp)) => Some(&**pp),
        _ => None,
    };
    let every = [
        Some(&state.epochs.protocol_params),
        Some(&state.epochs.prev_protocol_params),
        future,
        gov.ratify_plan().map(|plan| &plan.cur_pparams),
    ];
    for (numerator, denominator) in every
        .into_iter()
        .flatten()
        .map(|pp| pp.active_slot_coeff_rational())
    {
        let (n, d) = (u128::from(numerator), u128::from(denominator));
        if n == 0 || n > d || d > n * MAX_INVERSE {
            return Err(LedgerError::EpochTransition(format!(
                "Snapshot has the active slot coefficient {numerator}/{denominator}, which is \
                 not between 1/10^19 and 1: the file is damaged or was not written by a node"
            )));
        }
    }
    Ok(())
}

/// Rename `path` to `<path>.v{version}-unreadable` so that:
///
///   * the file is preserved for forensic inspection, and
///   * the next restart does not pick it up via the `.bin` enumerator.
///
/// Logs the rename outcome; failures are demoted to a warning because the
/// caller can still make forward progress (it will fall back to a fresh
/// ledger via chain replay). Returns the quarantine destination on
/// success or `None` if the rename failed.
fn quarantine_unreadable_snapshot(path: &Path, version: u8) -> Option<PathBuf> {
    // Build `<original-name>.v{N}-unreadable`. We append rather than
    // replace the extension so that `ledger-snapshot-epoch400-slot12345.bin`
    // becomes `ledger-snapshot-epoch400-slot12345.bin.v15-unreadable`,
    // preserving every original filename component for diagnostics.
    let mut target = path.as_os_str().to_owned();
    target.push(".");
    target.push(format!(
        "{QUARANTINE_SUFFIX_PREFIX}{version}{QUARANTINE_SUFFIX_TAIL}"
    ));
    let target = PathBuf::from(target);

    match std::fs::rename(path, &target) {
        Ok(()) => {
            warn!(
                original = %path.display(),
                quarantined = %target.display(),
                snapshot_version = version,
                "Quarantined unreadable ledger snapshot — chain will be \
                 replayed from ImmutableDB on next start. Inspect or \
                 delete the .{QUARANTINE_SUFFIX_PREFIX}{version}{QUARANTINE_SUFFIX_TAIL} \
                 file once recovery completes."
            );
            Some(target)
        }
        Err(e) => {
            warn!(
                path = %path.display(),
                error = %e,
                "Failed to rename unreadable snapshot for quarantine — \
                 operator may need to delete it manually before next start \
                 if it is the primary snapshot."
            );
            None
        }
    }
}

/// `std::io::Write` adapter that forwards every byte to an inner writer
/// and simultaneously feeds it into a blake2b-256 hasher.
///
/// Used by [`LedgerState::save_snapshot`] so that the snapshot digest can
/// be computed while `bincode::serialize_into` streams the payload to a
/// buffered file, without first materialising the whole payload in a
/// `Vec<u8>`.
struct HashingWriter<'a, W: std::io::Write> {
    inner: &'a mut W,
    hasher: dugite_primitives::hash::Blake2b256Hasher,
    bytes_written: u64,
}

static BYTES_WRITTEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The bytes this process has moved so far for the two halves of a save: those of the
/// UTxO store's runs, its flushes and compactions, and those of ledger snapshot files. A
/// save that is still going on is included: as long as this grows, it gets on.
pub fn save_progress() -> u64 {
    BYTES_WRITTEN.load(std::sync::atomic::Ordering::Relaxed) + dugite_lsm::timing::run_bytes_moved()
}

impl<'a, W: std::io::Write> std::io::Write for HashingWriter<'a, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        // Only hash bytes that were actually accepted by the underlying
        // writer — partial writes must not double-hash the prefix.
        self.hasher.update(&buf[..n]);
        self.bytes_written += n as u64;
        BYTES_WRITTEN.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl LedgerState {
    /// Current snapshot format version.
    ///
    /// Bincode is positional and not self-describing — any change to
    /// `LedgerStateSnapshot` field types or order is a breaking format
    /// change.  Bump this constant on every structural change and any
    /// snapshot written by a prior binary will be quarantined on load
    /// (see `load_snapshot`); operators rebuild from ImmutableDB chunks.
    ///
    /// dugite is pre-1.0 and makes no snapshot back-compat guarantee:
    /// there is no migration shim and no `serde(default)` fallbacks on
    /// fields added after launch.
    /// v22 (#736): added `rupd_addrs_rew` (pv≤6 RUPD startStep capture)
    /// and `pending_avvm_return` — both previously dropped on load,
    /// breaking byte-exactness across mid-epoch restarts in pv≤6 epochs.
    /// v23 (#766): `ProtocolParameters::min_fee_ref_script_cost_per_byte`
    /// changed from `u64` to `Rational` (Conway `NonNegativeInterval`), so
    /// the bincode layout of every embedded `protocol_params` /
    /// `prev_protocol_params` grew by one `u64` (the denominator).
    /// v24 (#770): `CostModels` gained `unknown_cost_models:
    /// BTreeMap<u8, Vec<i64>>` (unknown-language entries preserved per Haskell
    /// `_costModelsUnknown`), which bincode serializes as a length-prefixed
    /// sequence — changing the layout of every embedded `protocol_params` /
    /// `prev_protocol_params`.
    /// v25 (#782): no bincode layout change here, but `LedgerSeq`'s rollback
    /// delta model (`crates/dugite-ledger/src/ledger_seq.rs`) gained snapshot
    /// coverage for several `LedgerState` fields (`genesis_delegates`, `era`,
    /// `pending_donations`, `opcert_counters`, pre-Conway PPUP proposal maps,
    /// pending MIR accumulators, `pointer_map`, `script_stake_credentials`,
    /// `total_stake_key_deposits`, `extra_entropy`) that the delta model
    /// previously omitted entirely. An anchor advanced by an OLDER binary
    /// (`LedgerSeq::advance_anchor` → `apply_delta_to_state`) could have
    /// silently regressed one of those fields to a stale value before being
    /// persisted here. Bumping the version quarantines any snapshot saved
    /// under the old (incomplete) delta model, forcing a clean rebuild from
    /// ImmutableDB replay instead of trusting a possibly-mis-advanced anchor.
    /// v26 (#799): `ProposalState` (embedded wholesale inside
    /// `GovernanceState`, which is bincode-serialized as part of every
    /// `LedgerState` snapshot) gained a new `submission_index: u64` field
    /// used to recover on-chain proposal submission order for the
    /// ratification tie-break sort. This is a positional bincode layout
    /// change for every embedded `ProposalState` (live `proposals`,
    /// `last_ratified`, and `PulsingSnapshot::proposals`) — a snapshot
    /// written by a prior binary must be quarantined, not silently
    /// misinterpreted.
    /// v27 (#796): `PendingRewardUpdate::delta_reserves` changed from `u64`
    /// to `i128` so a degraded/low-block epoch (`epoch_fees` exceeding
    /// `treasury_cut + total_distributed`) can represent Haskell's signed
    /// `deltaR` reserves credit instead of silently saturating it to 0.
    /// `PendingRewardUpdate` is embedded in every `LedgerState` snapshot via
    /// `EpochSubState::pending_reward_update` / `last_applied_rupd`, so this
    /// is a positional bincode layout change — a snapshot written by a
    /// prior binary must be quarantined, not silently misinterpreted as a
    /// `u64`.
    /// v28 (#804): `LedgerState` gained a new top-level field
    /// `future_gen_delegs` (Haskell `dsFutureGenDelegs`, the pending queue
    /// behind `Certificate::GenesisKeyDelegation`), added to
    /// `LedgerStateSnapshot` right after `genesis_delegates` — a positional
    /// bincode layout change for every snapshot. Also closes the live-path
    /// gap where `GenesisKeyDelegation` certs were silently dropped
    /// (`eras::common::apply_shelley_cert`'s catch-all), leaving
    /// `genesis_delegates` permanently stale for any chain that crossed a
    /// real genesis-delegate rotation.
    ///
    /// v29: `GovernanceState.votes_by_action` (and
    /// `PulsingSnapshot.votes_by_action`) changed its per-action value
    /// type from `Vec<(Voter, VotingProcedure)>` to
    /// `imbl::OrdMap<Voter, VotingProcedure>`. The linear `Vec` scan used to
    /// implement last-vote-wins was O(n) per vote, collapsing to O(n^2) on
    /// governance actions that accumulate hundreds of thousands of votes
    /// (observed on preprod: ~396k votes on a single InfoAction). The map
    /// gives O(log n) last-wins inserts, matching Haskell's `Map voter Vote`.
    /// Serialized layout changes for every snapshot with any recorded votes.
    /// v30 (#902): `ConsensusSubState` gained `previous_epoch_nonce`
    /// (`praosStatePreviousEpochNonce`). Snapshots written by v29 and earlier
    /// do not carry it, so they must be replayed rather than loaded.
    /// v31 (#919): `ProtocolParameters` (embedded in every `protocol_params` /
    /// `prev_protocol_params` field) gained `min_utxo_value: Lovelace` (flat
    /// Shelley/Allegra/Mary `minUTxOValue`) and `coins_per_utxo_word: Lovelace`
    /// (lossless Alonzo `coinsPerUTxOWord`) — both required for the per-era
    /// minimum-UTxO dispatch that fixes false `OutputTooSmall` rejections of
    /// real Shelley/Allegra/Mary mainnet transactions. Positional bincode
    /// layout change for every embedded `protocol_params`/`prev_protocol_params`.
    /// v32 (#966): `PulsingSnapshot` (embedded in `GovernanceState`, which
    /// is bincode-serialized as part of every `LedgerState` snapshot) gained
    /// `treasury: u64` — Haskell `ensTreasury`, the frozen pot that
    /// `withdrawalCanWithdraw` gates `TreasuryWithdrawals` against. It was the
    /// one `dpEnactState` term never captured, so ratification fell back to the
    /// LIVE `epochs.treasury`, which by that point already included the current
    /// boundary's `applyRUpd`. Haskell's is sealed one boundary earlier, so a
    /// withdrawal that became affordable at boundary B enacted at B on dugite
    /// and at B+1 on cardano-node. Positional bincode layout change: snapshots
    /// written by v31 and earlier must be replayed, not loaded.
    // 33: #988 added `GovernanceState.pulsed_ratify_state` — the frozen DRep
    // pulser result. A positional bincode change inside `GovernanceState`, so
    // existing snapshots cannot supply it and must be rejected.
    // 34: #977 added `GovernanceState.future_pparams`.
    // 35: #988 step 2 — the epoch boundary now APPLIES `pulsed_ratify_state`
    //     instead of recomputing the ratification there, so the stored plan
    //     stopped being advisory and became consensus-bearing. Its `expired`
    //     field also changed meaning: it used to be `last_expired`, i.e. the
    //     ids actually removed INCLUDING descendants, and is now Haskell's
    //     `rsExpired` — only the candidates that failed ratification while past
    //     their expiry, with descendant expansion left to
    //     `proposalsApplyEnactment`. The layout is unchanged, so a v34 snapshot
    //     would load and its plan would be applied verbatim; rejecting them is
    //     what stops a plan decided under the old semantics from driving a
    //     boundary under the new ones.
    // 36: #988 step 3 — the five ad-hoc frozen fields
    //     (`drep_distribution_snapshot` + its two companions,
    //     `ratification_snapshot`, `pulsed_ratify_state`) collapsed into one
    //     `drep_pulsing_state: Option<DRepPulsingState>`, Haskell's
    //     `DRComplete PulsingSnapshot RatifyState`. A positional bincode
    //     layout change; a v35 snapshot would mis-deserialize, and v35 DID
    //     reach disk during validation.
    // 37: #994 added the two `PulsingSnapshot` presence flags. A scalar total
    //     cannot distinguish "no account delegates to AlwaysAbstain" from
    //     "accounts delegate zero stake", and upstream's `psDRepDistr` is one
    //     map whose keys exist only for the former. Positional bincode change.
    // 38: #1067 added `EpochSubState.non_myopic` (`EpochState.esNonMyopic`) and
    //     `PendingRewardUpdate.non_myopic` (`RewardUpdate.nonMyopic`). Two
    //     positional bincode additions, so a v37 snapshot cannot supply them.
    //     Neither field is reconstructible after the fact: `likelihoodsNM` is a
    //     0.9-decayed accumulator folded over every past epoch, and
    //     `rewardPotNM` is `_R` from a boundary whose inputs (reserves, fees,
    //     eta) have since moved. A lazy backfill would therefore not converge
    //     for ~20 epochs while looking authoritative the whole time — the #979
    //     failure mode — so existing DBs replay chunks instead.
    //     #1073 EXTENDS 38 in place with `PulsedRatifyState.enact_state`
    //     (`EnactedGovTerms`) — the `ensCommittee` / `ensConstitution` /
    //     `ensPrevGovActionIds` half of `rsEnactState`, which upstream returns
    //     from RATIFY alongside the `ensCurPParams` dugite already stored.
    //     Another positional bincode addition. It extends rather than bumps for
    //     the reason `xtask/tests/snapshot_one_bump_invariant.rs` exists: 38 is
    //     committed and gate-validated but NOT tagged, so no released artefact
    //     carries the narrower layout and operators replay exactly once. A
    //     local pre-change v38 database is NOT protected by that and must be
    //     re-replayed — the version number cannot reject a layout that shares
    //     its number.
    //
    //     #1085 extends 38 again with `DRepRegistration.delegs` — Haskell's
    //     `drepDelegs`, the reverse index `ConwayUnRegDRep` uses to clear its
    //     delegators. Same reasoning, same untagged window. The Mithril import
    //     path rebuilds it from the forward map, which is exact at PV10+; a
    //     chunk replay builds it from the certificates directly.
    //     (Commits landing this referred to it as "#1084" before the 2026-08-14
    //     renumbering recorded in CLAUDE.md; #1084 itself is the unrelated
    //     Byron delegation/update-state issue this file's v39 entry is about.)
    //
    // 39: v2.8.0 tagged 38 with ONLY the #1067/#1073/#1085 layout above. The
    //     one-bump plan `xtask/tests/snapshot_one_bump_invariant.rs` protected
    //     — "extend 38 in place while nothing tagged carries it" — is void the
    //     moment a release does, so this is a real bump, not another
    //     extension. That guard is deleted (see its own final commit message
    //     for what replaces it); this comment block is now what future
    //     extensions append to instead, exactly as 37 and 38 did before it.
    //
    //     39 ALSO carries #1088: every map/set field reachable from
    //     `LedgerStateSnapshot` now writes in key order (`BTreeMap`/`BTreeSet`,
    //     or a `*Wire` mirror struct for a type shared with live state) instead
    //     of whatever order `HashMap`/`imbl::HashMap` happened to iterate in.
    //     Not a positional field-count change — a `HashMap<K,V>` and a
    //     `BTreeMap<K,V>` holding the same entries decode identically either
    //     way, since bincode's map decode just reads length + pairs and
    //     inserts them — but it ships under 39 rather than as a drop-in fix
    //     because it lands in the same re-sync as #1067/#1073/#1085 and
    //     because "the bytes decode the same" is not the property that
    //     matters here: TWO NODES with identical state used to write DIFFERENT
    //     bytes, and that is now fixed for every reachable field, verified via
    //     `snapshot_format_hash_stability` in
    //     `crates/dugite-ledger/tests/snapshot_stability.rs`.
    //
    //     39 ALSO carries #1084: `LedgerStateSnapshot` gains `byron`, mirroring
    //     the new top-level `LedgerState.byron: ByronSubState` field — Byron's
    //     `UPI.State` (update-proposal system: registered proposals, votes,
    //     endorsements, candidate protocol updates, the adopted protocol-
    //     parameter record) and `DI.State` (heavyweight delegation: the active
    //     `delegator -> delegate` bimap plus its scheduling queue), the two
    //     `ChainValidationState` fields Byron carries beyond the UTxO set
    //     already modelled. Neither is reconstructible after the fact: a
    //     resumed node with no delegation map cannot verify Byron block
    //     issuers' authority, and a resumed node with no adopted-parameters
    //     record would silently regress `byronProtocolParams` to genesis
    //     values on every restart mid-Byron — which is precisely the #979
    //     failure mode `EpochSubState.non_myopic` was bumped to avoid in v38.
    //     A positional bincode addition, so it ships under the SAME
    //     version 39 rather than a further bump — 39 was bumped this same
    //     session specifically anticipating both this and #1071's addition
    //     (see that commit's message). Already `BTreeMap`/`BTreeSet`-backed
    //     end to end on the LIVE type (no `*Wire` mirror needed, unlike the
    //     fields #1088 above had to retrofit), so #1088's determinism
    //     property holds for it from the start.
    //
    // 40: #1275 — `ScriptRef::NativeScript` became a struct variant carrying
    //     the script's original bytes (`raw_cbor`, its `MemoBytes`), so every
    //     native reference script in `utxo_set` gains a positional
    //     `Option<bytes>` after the script tree. A v39 snapshot's native
    //     scripts lack it and would mis-deserialize. Not backfillable: the
    //     bytes are gone from a v39 snapshot, and they are what the script is
    //     hashed and sized over (`hashScript`, `originalBytesSize`), so a v39
    //     UTxO set loaded with re-encoded scripts would falsely reject valid
    //     spends and mis-charge the reference-script fee — the defect this
    //     version fixes. Real bump, not an extension of 39: 39 is in no tagged
    //     release, but local and validation databases DO carry it, and the
    //     version byte is the only thing that can reject them. The LSM UTxO
    //     store's value layout changed with it; see `UTXO_STORE_SCHEMA_VERSION`
    //     in `utxo_store.rs`.
    //
    // 41: Byron's PBFT signer window. `ByronSubState` (`LedgerStateSnapshot.byron`)
    //     gains a trailing `pbft: ByronPbftState` — the last `k` block signers
    //     `(slot, genesis key)` plus their per-key counts and the window size `k`, Haskell's
    //     `PBftState` (`inWindow`, `counts`), which `PBFT.updateChainDepState`
    //     needs for the `floor(0.22 k)` signature threshold and the slot
    //     monotonicity check. A positional addition inside an existing field, so
    //     a v40 snapshot taken mid-Byron would mis-deserialize and is rejected;
    //     a snapshot taken after Byron carries an empty window and loses
    //     nothing, but the version byte cannot tell the two apart. Real bump,
    //     not an extension of 40: 40 is on local and validation databases.
    //
    // 42 (#1323): `LedgerStateSnapshot.era_starts`, the epoch each crossed-into
    //     era started in, `Vec<(Era, EpochNo)>` after `era`. Haskell persists
    //     every past era's bound in the `HardForkState` telescope; dugite kept
    //     them only as a per-network table, so a devnet's mid-chain fork epoch
    //     (and a future era on any network) was lost on restart and
    //     `GetEraSummaries` answered from the table. Not backfillable: the epoch
    //     of a past fork is nowhere in an older snapshot. A v41 or older
    //     snapshot is rejected by the version byte.
    //
    // 43 (#1163; #1099 and #1323 took 41 and 42 first):
    //     `NativeScript::ScriptNOfK`'s threshold widened from `u32` to
    //     `i64` (Haskell's `RequireMOf !Int`), so every `n of k` script in a
    //     native reference script in `utxo_set` is 4 bytes wider under
    //     bincode's fixed-width integers. A v40 snapshot's thresholds were
    //     clamped into `[0, u32::MAX]` when decoded, but each native reference
    //     script carries its original bytes since v40, so a migration that
    //     re-decodes them was possible. It was not written: no tagged release
    //     carries v40 (v2.8.0 is 38), so released nodes replay from chunks anyway.
    //     The LSM UTxO store's value layout changed with it; see
    //     `UTXO_STORE_SCHEMA_VERSION` in `utxo_store.rs`. A v42 or older
    //     snapshot is rejected by the version byte.
    //
    // 44 (#1197; #1099, #1323 and #1163 took 41-43 first): `StakeSnapshot` gained
    //     `pool_num_delegators` and `pool_self_delegated_owners`. Haskell's
    //     `StakePoolSnapShot` takes `spssNumDelegators` and `selfDelegatedOwners`
    //     from the pool's unfiltered delegator set (zero-stake delegators
    //     included), while the snapshot's `delegations` is the non-zero
    //     `ActiveStake` half. A v43 or older snapshot cannot supply them (its
    //     `delegations` also still holds zero-stake credentials), so it is
    //     rejected rather than guessed at.
    //
    // 45 (#1198; #1099, #1323, #1163 and #1197 took 41-44 first): no layout
    //     change. `GovernanceState.num_dormant_epochs` is now counted as
    //     Haskell's `updateNumDormantEpochs` does (no proposal with
    //     `expires_epoch >= new_epoch`, not "no proposals"), so a snapshot
    //     written after a boundary where every remaining proposal was in its
    //     last epoch carries an UNDERCOUNTED counter, and every DRep expiry
    //     bumped by it (`drepExpiry` += dormant epochs when the next proposal
    //     arrives) is too small. Neither is recomputable from the snapshot, so
    //     the version byte is what rejects those databases.
    //
    // 46 (#1328): NO layout change, and a version-45 snapshot STILL LOADS, except
    //     one whose tip era is Byron. Byron's `app_versions` and
    //     `registered_software_update_proposals` were never maintained before
    //     this version, so a Byron-era snapshot written by an older build holds
    //     an empty `app_versions` and stale confirmed software proposals; the
    //     software-update rules (`svCanFollow`, the null-update check) would then
    //     refuse the next on-chain proposal. That content is not recomputable
    //     from the snapshot, so such a snapshot is quarantined and the ledger is
    //     rebuilt by replay (until version 47 retired the special case).
    //     Every other version-45 snapshot is byte-for-byte valid and is NOT
    //     discarded: a global bump would have forced every database to replay.
    //
    // 47: `LedgerStateSnapshot.rupd_pulses` (`EpochSubState::rupd_pulses`), a
    //     positional `u64` after `rupd_snapshot`: how many times the reward
    //     pulser has been pulsed since the 4k/f mark, i.e. where Haskell's
    //     `nesRu` pulser stands. A restart inside the pulsing window rebuilds
    //     the fold at that position; without it the `Pulsing` arm of `nesRu`
    //     could not be reported until the next boundary. Not backfillable: the
    //     count of blocks since the mark is nowhere in an older snapshot. A v46
    //     or older snapshot is rejected by the version byte, and the special
    //     case that let version 45 load (version 46 changed no layout) goes
    //     with it, since this version does change the layout.
    //
    //     Version 47 also rejects every snapshot that carries DRep expiries
    //     computed without the dormant-epoch subtraction at protocol version 9
    //     for UpdateDRep and the vote-driven refresh (#1744; Haskell skips that
    //     subtraction only at registration). Those expiries are not
    //     recomputable from a snapshot, so no older version may ever be
    //     re-admitted, unlike the version 45/46 special case.
    //
    // 48 (#1659; #1717 took 47 first): LAYOUT CHANGE.
    //     `ProtocolParameters.active_slots_coeff` is the exact genesis
    //     `PositiveUnitInterval` as a `Rational` (two `u64`), not an `f64`: the
    //     leader check, the stability windows and the rewards expectation read
    //     the exact ratio, where the float was re-approximated (12 fixed
    //     denominators, then millionths) on every use. It is a positional bincode
    //     change inside EVERY embedded `ProtocolParameters` (live, previous,
    //     future, the pulser's), so a version-47 snapshot, written by a build that
    //     still stores the `f64`, cannot be decoded as one. It is REFUSED and
    //     quarantined (the ledger is rebuilt by replay), like every older version:
    //     the 47 rule above stands, with no special case re-admitting an older
    //     snapshot, the DRep-expiry rejection (#1744, #1749) included.
    //
    // 49 (#1762): LAYOUT CHANGE. `PulsingSnapshot.pool_distr`, the SPO voting
    //     stake frozen with the DRep pulser (mark plus proposal deposits), after
    //     `drep_abstain_delegated`. Not backfillable: the proposals, accounts and
    //     pool delegations it was computed from at the boundary may have moved by
    //     the time a snapshot is written. It must not be re-admitted by a special
    //     case either, because an older snapshot also carries a ratification
    //     RESULT decided without the deposits (`PulsedRatifyState`), which the
    //     next boundary would apply as it stands. The ledger is rebuilt by replay.
    //
    // 50 (#1761): LAYOUT CHANGE. `PulsingSnapshot.drep_expiry` becomes
    //     `drep_state`, the whole DRep registration as of the freeze (expiry,
    //     anchor, deposit, delegators), which `GetGovState` reports as
    //     `psDRepState`. Not backfillable: DReps may have registered, updated or
    //     retired since the boundary. The ledger is rebuilt by replay.
    //
    // 51 (#1168): LAYOUT CHANGE. `PoolRegistration.metadata_hash` holds the
    //     registered bytes (`pmHash :: ByteArray`), not 32 bytes padded with
    //     zeros. Not backfillable: whether trailing zeros are padding is not
    //     recorded. The ledger is rebuilt by replay. The version byte alone
    //     refuses an older payload: it still decodes, with the 64 hex characters
    //     a `Hash32` is written as read as a 64-byte hash. No special case may
    //     re-admit it.
    //
    // 52 (#2119): LAYOUT CHANGE. `LedgerStateSnapshot.blocks_after_voting`, how many
    //     blocks of the epoch followed the voting deadline (`shelleyAfterVoting`),
    //     after `era_starts`. The next hard fork by protocol version is decided by
    //     it. Not backfillable: an older snapshot has the count nowhere, and a 0 in
    //     its place would refuse the first block of that fork. The ledger is rebuilt
    //     by replay.
    //
    // 53 (#2142): NO layout change; the meaning of a stored field changes. In a
    //     ledger imported from a cardano-node snapshot `era_starts` holds the hard
    //     forks before the import too. A version-52 snapshot of an imported ledger
    //     has them nowhere, and once it has crossed a fork itself nothing tells its
    //     record from a whole one, so it cannot be filled on load. The ledger is
    //     rebuilt by replay. No release has written version 39 to 52.
    //
    // 54 (#2221): NO layout change; the values of stored fields change. A ledger that
    //     version 53 or older imported from a cardano-node snapshot holds the pool
    //     owners registered at the import in its mark, set and go snapshots, not those
    //     of the snapshots, and after a boundary perhaps wrong reward balances. Nothing
    //     in it tells that. On mainnet its pools also have reward addresses of a test
    //     network (#2220). It is not used, and the ledger is rebuilt by replaying the
    //     node's own blocks. No release has written version 53.
    pub(crate) const SNAPSHOT_VERSION: u8 = 54;

    /// The current on-disk snapshot layout version.
    ///
    /// A thin public wrapper around [`Self::SNAPSHOT_VERSION`] (itself
    /// `pub(crate)` so callers outside this crate cannot depend on the exact
    /// number for anything other than the check below). Exists so
    /// `crates/dugite-ledger/tests/snapshot_stability.rs` — an external
    /// integration-test crate — can tie its pinned layout hash to the
    /// version it was computed against, replacing
    /// `xtask/tests/snapshot_one_bump_invariant.rs` (deleted: its `git
    /// tag`-based mechanism was vacuous under CI's shallow checkouts, which
    /// carry no tags). See that test for the full design.
    pub fn snapshot_version() -> u8 {
        Self::SNAPSHOT_VERSION
    }

    /// Whether the file at `path` has the format that this version loads, by its first bytes.
    pub fn has_loadable_format(path: &Path) -> Result<bool, UnreadableStoreSnapshot> {
        use std::io::Read;
        let mut start = Vec::new();
        std::fs::File::open(path)
            .and_then(|file| file.take(5).read_to_end(&mut start))
            .map_err(|e| UnreadableStoreSnapshot::new(path, &e))?;
        Ok(start.strip_prefix(b"DUGT") == Some(&[Self::SNAPSHOT_VERSION][..]))
    }

    /// Save ledger state snapshot to disk using bincode serialization.
    ///
    /// Format: `[4-byte magic "DUGT"][1-byte version][32-byte blake2b checksum][bincode data]`
    ///
    /// The write is atomic: data is written to a `.tmp` file and then renamed
    /// over the final path so that a crash mid-write does not produce a partial
    /// or corrupt snapshot file.
    ///
    /// The payload is streamed through a two-pass write:
    ///
    ///   1. First pass: `bincode::serialize_into` writes directly to the
    ///      temp file via a buffered writer while simultaneously feeding
    ///      every byte into an incremental blake2b hasher. No full
    ///      in-memory `Vec<u8>` copy of the snapshot is ever produced.
    ///   2. Second pass: seek back to the header slot and overwrite the
    ///      placeholder checksum with the computed hash.
    ///
    /// Prior to #403 this function allocated a single contiguous `Vec<u8>`
    /// via `bincode::serialize(&snapshot)` before writing it out. At
    /// preview scale (~3M UTxOs in the in-memory backend) that allocation
    /// was multiple GB and contributed materially to the post-replay OOM
    /// that killed dugite-node on 32 GB hosts.
    pub fn save_snapshot(&self, path: &Path) -> Result<(), LedgerError> {
        // After a failure of the store the ledger can hold part of a block.
        if let Some(failure) = self.utxo.utxo_set.store().and_then(|s| s.failure()) {
            return Err(LedgerError::UtxoError(failure.to_string()));
        }
        // Build the serde-friendly snapshot view (Arc::clone for the big
        // shared maps, HashMap::clone for the rest) and delegate to the
        // off-lock-friendly writer. Issue #649 (`save_ledger_snapshot` on
        // the node side) takes the same `snapshot` view inside the lock and
        // performs `write_snapshot_view_to_path` from a `spawn_blocking`
        // task — see crates/dugite-node/src/node/epoch.rs.
        let snapshot = super::snapshot_format::LedgerStateSnapshot::from(self);
        // The in-memory `utxo_set` is empty exactly when an LSM store is
        // attached (UTxOs live on-disk); derive the backend tag from that.
        let backend = if self.utxo.utxo_set.has_store() {
            SnapshotBackend::DugiteLsm
        } else {
            SnapshotBackend::DugiteMem
        };
        let total_bytes = Self::write_snapshot_view_to_path(&snapshot, path, backend)?;
        info!(
            "Snapshot     saved (epoch={}, {} UTxOs, {:.1} MB)",
            self.epoch.0,
            self.utxo.utxo_set.len(),
            total_bytes as f64 / 1_048_576.0,
        );
        Ok(())
    }

    /// Serialise a `LedgerStateSnapshot` to `path` using the canonical
    /// versioned format described above. Returns the total bytes written
    /// (header + checksum + payload) so the caller can report metrics.
    ///
    /// **Issue #649** — this is the lock-free factor of [`Self::save_snapshot`].
    /// `LedgerStateSnapshot` is `Send + 'static` (HashMaps + Arcs), so the
    /// node's snapshot path captures the view inside its `LedgerState`
    /// write lock and then hands it to `tokio::task::spawn_blocking` for
    /// the disk-bound write, releasing the lock seconds earlier.
    ///
    /// Atomicity / crash safety is preserved unchanged: the payload is
    /// streamed to `<path>.tmp` via `HashingWriter` (no full `Vec<u8>` in
    /// memory — see #403), the checksum placeholder is rewritten by
    /// seeking back to its offset, the file is flushed, and the `.tmp`
    /// file is atomically renamed over `path`. A crash before the rename
    /// leaves `path` untouched; a crash after leaves a consistent file.
    pub fn write_snapshot_view_to_path(
        snapshot: &super::snapshot_format::LedgerStateSnapshot,
        path: &Path,
        backend: SnapshotBackend,
    ) -> Result<u64, LedgerError> {
        use dugite_primitives::hash::Blake2b256Hasher;
        use std::io::{Seek, SeekFrom, Write};

        let tmp_path = path.with_extension("tmp");

        let file = std::fs::File::create(&tmp_path)
            .map_err(|e| LedgerError::EpochTransition(format!("Failed to create snapshot: {e}")))?;
        let file = durable::InPieces::new(file);
        let mut writer = std::io::BufWriter::with_capacity(1 << 20, file);

        // Header: "DUGT" (4) + version (1) + blake2b placeholder (32).
        // We fill the checksum slot with zeros, remember its offset, and
        // rewrite it once the payload has been streamed and hashed.
        writer.write_all(b"DUGT").map_err(|e| {
            LedgerError::EpochTransition(format!("Failed to write snapshot header: {e}"))
        })?;
        writer.write_all(&[Self::SNAPSHOT_VERSION]).map_err(|e| {
            LedgerError::EpochTransition(format!("Failed to write snapshot version: {e}"))
        })?;
        const CHECKSUM_LEN: usize = 32;
        let checksum_offset: u64 = 4 + 1;
        writer.write_all(&[0u8; CHECKSUM_LEN]).map_err(|e| {
            LedgerError::EpochTransition(format!("Failed to write checksum placeholder: {e}"))
        })?;

        // Stream the payload through a `HashingWriter` that forwards writes
        // to the buffered file while updating a blake2b-256 hasher in-line.
        // `bincode::serialize_into` never materialises the whole payload in
        // memory — it walks the struct and emits bytes incrementally.
        let mut hashing_writer = HashingWriter {
            inner: &mut writer,
            hasher: Blake2b256Hasher::new(),
            bytes_written: 0,
        };
        bincode::serialize_into(&mut hashing_writer, snapshot).map_err(|e| {
            LedgerError::EpochTransition(format!("Failed to serialize ledger state: {e}"))
        })?;
        let payload_bytes = hashing_writer.bytes_written;
        let checksum = hashing_writer.hasher.finalize();

        // Rewrite the checksum placeholder now that the payload hash is
        // known.  Flush afterwards so the file on disk is consistent before
        // the atomic rename.
        writer.flush().map_err(|e| {
            LedgerError::EpochTransition(format!("Failed to flush snapshot payload: {e}"))
        })?;
        writer
            .seek(SeekFrom::Start(checksum_offset))
            .map_err(|e| LedgerError::EpochTransition(format!("Failed to seek snapshot: {e}")))?;
        writer.write_all(checksum.as_bytes()).map_err(|e| {
            LedgerError::EpochTransition(format!("Failed to write snapshot checksum: {e}"))
        })?;
        writer
            .flush()
            .map_err(|e| LedgerError::EpochTransition(format!("Failed to flush snapshot: {e}")))?;
        drop(writer);

        let total_bytes = 4 + 1 + CHECKSUM_LEN as u64 + payload_bytes;

        // A sidecar that is there describes another file: an older snapshot at this
        // slot, or one whose pruning was cut short. Gone first, it cannot be taken for
        // the new file's if we stop before that one is written.
        // On the disk too, before the file it does not describe. Synced also when there
        // is none now: its removal, by a pruning, may not have reached the disk.
        SnapshotMeta::remove(path)
            .and_then(|()| durable::sync_parent(path))
            .map_err(|e| {
                LedgerError::EpochTransition(format!("Failed to remove the old sidecar: {e}"))
            })?;
        // Synced before the sidecar is written, so that one always has its whole file.
        // (cardano-node syncs neither: `LedgerDB/Snapshots.hs` L546-549, L401-412.)
        durable::rename(&tmp_path, path)
            .map_err(|e| LedgerError::EpochTransition(format!("Failed to rename snapshot: {e}")))?;

        // Write the backend meta sidecar (mirrors Haskell's per-snapshot
        // `SnapshotMetadata` with its backend tag). Emitted AFTER the atomic
        // `.bin` rename: a crash between the two leaves a snapshot that is not
        // complete, and the next start passes it over. (cardano-node writes `meta`
        // last too: `LedgerDB/V2/LSM.hs` L463-473.)
        let state_checksum: String = checksum
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let meta = SnapshotMeta {
            backend: backend.as_tag().to_string(),
            snapshot_version: Self::SNAPSHOT_VERSION,
            slot: snapshot.tip.point.slot().map(|s| s.0).unwrap_or(0),
            epoch: snapshot.epoch.0,
            utxo_count: snapshot.utxo_set.len() as u64,
            state_checksum,
            tip_hash: snapshot.tip.point.hash().map(|h| h.to_hex()),
        };
        meta.write_atomic(path).map_err(|e| {
            LedgerError::EpochTransition(format!("Failed to write the snapshot's sidecar: {e}"))
        })?;
        Ok(total_bytes)
    }

    /// Quarantine the snapshot at `path` as `<name>.vNN-unreadable` without
    /// loading it, `NN` being its version byte (0 when it has no `DUGT`
    /// header). Returns the new path, or `None` if the rename failed.
    ///
    /// For a snapshot that must never be loaded again even though its own
    /// format is fine: one whose UTxO store was rejected and is about to be
    /// wiped. Left in place, it would later be paired with a store it does not
    /// describe, for instance by an older binary after a downgrade.
    pub fn quarantine_snapshot(path: &Path) -> Option<PathBuf> {
        let mut header = [0u8; 5];
        let version = match std::fs::File::open(path)
            .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut header))
        {
            Ok(()) if &header[..4] == b"DUGT" => header[4],
            _ => 0,
        };
        quarantine_unreadable_snapshot(path, version)
    }

    /// Load ledger state snapshot from disk.
    ///
    /// Rejects snapshots larger than [`MAX_SNAPSHOT_SIZE`] to prevent OOM.
    ///
    /// The one format it reads is `DUGT` + version byte + 32-byte checksum + data, at the
    /// current `SNAPSHOT_VERSION`. A file of another version is quarantined, which is an error.
    /// One without that header, one that fails its checksum and one that does not decode
    /// are [`LedgerError::DamagedSnapshot`]. This function leaves them in place; a start
    /// deletes them.
    pub fn load_snapshot(path: &Path) -> Result<Self, LedgerError> {
        let damaged = |what: String| LedgerError::DamagedSnapshot {
            path: path.to_path_buf(),
            what,
        };
        let raw = std::fs::read(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                LedgerError::EpochTransition(format!("Failed to read snapshot: {e}"))
            } else {
                UnreadableStoreSnapshot::new(path, &e).into()
            }
        })?;

        // Reject oversized snapshot files to prevent OOM from malicious data
        if raw.len() > MAX_SNAPSHOT_SIZE {
            return Err(LedgerError::EpochTransition(format!(
                "Snapshot size {} exceeds maximum allowed size {}",
                raw.len(),
                MAX_SNAPSHOT_SIZE
            )));
        }

        // Snapshot framing is `DUGT(4) + version(1) + checksum(32) + payload`.
        // No back-compat: any other shape or mismatched version is rejected
        // and quarantined so the caller can rebuild from ImmutableDB chunks.
        if raw.len() < 37 || &raw[..4] != b"DUGT" {
            return Err(damaged("it is too short, or has no DUGT header".into()));
        }
        let version = raw[4];
        if version != Self::SNAPSHOT_VERSION {
            // Quarantine the file so the same unreadable bytes do not get
            // retried on the next restart; ChainDB is untouched so the
            // ledger will be rebuilt by replaying chunks.
            quarantine_unreadable_snapshot(path, version);
            return Err(LedgerError::EpochTransition(format!(
                "Snapshot version {version} does not match the current \
                 SNAPSHOT_VERSION {}. The unreadable snapshot has been \
                 quarantined; the ledger will be rebuilt by replaying \
                 ImmutableDB chunks.",
                Self::SNAPSHOT_VERSION,
            )));
        }
        let stored_checksum = &raw[5..37];
        let payload = &raw[37..];
        let computed = dugite_primitives::hash::blake2b_256(payload);
        if computed.as_bytes() != stored_checksum {
            return Err(damaged(format!(
                "checksum mismatch: expected {}, found {}",
                hex(stored_checksum),
                hex(computed.as_bytes())
            )));
        }
        debug!(version, "Loading versioned snapshot");
        let data = payload;

        // Defense-in-depth against malicious payloads that encode enormous
        // internal allocations: a byte-count limit plus clamped collection
        // pre-allocation (see `snapshot_format::decode_snapshot_payload`).
        let snapshot = super::snapshot_format::decode_snapshot_payload(data)
            .map_err(|e| damaged(format!("Failed to deserialize ledger state: {e}")))?;
        let mut state = LedgerState::from(snapshot);
        check_active_slot_coefficients(&state).map_err(|e| damaged(e.to_string()))?;
        // A registered stake credential must hold a deposit entry; the refund
        // checks fail closed without one (see
        // `CertSubState::accounts_without_deposit`). Snapshots written after a
        // Mithril import before the importer recorded zero deposits lack the
        // entry for exactly the accounts whose Haskell deposit is 0 (the
        // importer skipped only `deposit == 0`; genesis staking and every
        // certificate path have always written one). Repair those to 0 rather
        // than refusing the snapshot, which would stop every such node from
        // starting. A snapshot format bump would force a full chunk replay for
        // a value that is determined exactly.
        let missing = state.certs.accounts_without_deposit();
        if !missing.is_empty() {
            for key in &missing {
                state.certs.stake_key_deposits.insert(*key, 0);
            }
            warn!(
                repaired = missing.len(),
                "Snapshot held registered stake credentials with no deposit entry; \
                 recorded a deposit of 0 for each"
            );
        }
        // A registered pool must hold a deposit entry, and POOLREAP fails
        // closed on one without (`CertSubState::take_pool_deposit`). Snapshots
        // written after a Mithril import before the importer recorded zero
        // deposits, or after a genesis pool was seeded before genesis pools
        // recorded theirs, lack the entry, and the TRUE value differs between
        // the two (0 for the import, the genesis `poolDeposit` for a genesis
        // pool). Only the genesis config can tell them apart, so this loader
        // does NOT guess: it leaves the entry missing. The node repairs it at
        // startup with `repair_missing_pool_deposits`; every other caller of
        // `load_snapshot` (conversion, benchmarks, examples, tools) has no
        // genesis and never retires a pool, so a retirement there fails
        // closed rather than crediting a made-up amount.
        state.utxo.utxo_set.rebuild_address_index();
        // Re-enable indexing so subsequent insert/remove operations maintain the index.
        // The #[serde(skip)] on indexing_enabled defaults to false after deserialization.
        state.utxo.utxo_set.set_indexing_enabled(true);
        // After loading a snapshot, incremental stake tracking may have drifted.
        // Rebuild stake distribution from the full UTxO set, then recompute
        // pool_stake for all existing snapshots (mark/set/go).
        //
        // IMPORTANT: Only run if the UTxO set is non-empty. When using an LSM-backed
        // UTxO store, the store hasn't been attached yet at this point — the in-memory
        // set is empty. Running rebuild_stake_distribution on an empty set would wipe
        // all pool_stake values, causing block producers to see zero stake. The caller
        // (dugite-node) runs rebuild + recompute again AFTER attaching the LSM store.
        if !state.utxo.utxo_set.is_empty() {
            state.rebuild_stake_distribution();
            state.recompute_snapshot_pool_stakes();
        }
        // After loading a snapshot, the node is past genesis — RUPD should fire
        // at the next epoch boundary.
        state.epochs.snapshots.rupd_ready = true;
        debug!(
            "Snapshot loaded from {} ({:.1} MB, {} UTxOs, epoch {})",
            path.display(),
            raw.len() as f64 / 1_048_576.0,
            state.utxo.utxo_set.len(),
            state.epoch.0,
        );
        Ok(state)
    }

    /// Why the ledger state at `path` does not decode, whatever its checksum. `None` if it
    /// does, or if it is one [`Self::load_snapshot`] refuses unread (another version, or
    /// too large). An error is a failed read. Changes nothing.
    pub fn why_undecodable(path: &Path) -> Result<Option<String>, UnreadableStoreSnapshot> {
        let raw = std::fs::read(path).map_err(|e| UnreadableStoreSnapshot::new(path, &e))?;
        if raw.len() > MAX_SNAPSHOT_SIZE {
            return Ok(None);
        }
        if raw.len() < 37 || &raw[..4] != b"DUGT" {
            return Ok(Some("it is too short, or has no DUGT header".into()));
        }
        if raw[4] != Self::SNAPSHOT_VERSION {
            return Ok(None);
        }
        let (stored, payload) = (&raw[5..37], &raw[37..]);
        let Err(e) = super::snapshot_format::decode_snapshot_payload(payload) else {
            return Ok(None);
        };
        Ok(Some(format!(
            "Failed to deserialize ledger state: {e} (checksum: expected {}, found {})",
            hex(stored),
            hex(dugite_primitives::hash::blake2b_256(payload).as_bytes())
        )))
    }

    /// Save the attached UTxO store's LSM snapshot.
    ///
    /// Call this BEFORE writing the ledger snapshot it pairs with: an
    /// LSM-mode ledger snapshot holds no UTxOs, and a ledger file is only a
    /// start point while the store snapshot saved at its tip exists (see
    /// [`utxo_store_snapshot_name`]). A crash between the two leaves a store
    /// snapshot no ledger file pairs with, which nothing uses and the next
    /// prune removes.
    ///
    /// The snapshot is named by the tip slot and labelled with the full tip,
    /// so each ledger snapshot keeps its own; one saved again at the same
    /// slot replaces the old one atomically. Requires mutable access because
    /// `LsmTree::save_snapshot` is `&mut self`.
    ///
    /// A store that is not known to be at the ledger tip (see
    /// [`crate::utxo::UtxoSet::store_is_paired`]) is an error, and nothing is
    /// saved: a label is a claim that the store holds the UTxO set at that
    /// tip, and a later start or rollback trusts it. The node pairs the store
    /// before it applies or saves anything, so no regular save meets this.
    /// The store itself has not failed and stays usable.
    ///
    /// On an error no ledger snapshot may be written either, and the store
    /// takes no further use (see [`crate::utxo_store::UtxoStore`]).
    pub fn save_utxo_snapshot(&mut self) -> Result<(), LedgerError> {
        let label = utxo_snapshot_label(&self.tip.point);
        let name = utxo_store_snapshot_name(self.tip.point.slot().map(|s| s.0).unwrap_or(0));
        let paired = self.utxo.utxo_set.store_is_paired();
        let Some(store) = self.utxo.utxo_set.store_mut() else {
            return Ok(());
        };
        let err = |e: crate::utxo_store::UtxoStoreError| {
            LedgerError::EpochTransition(format!("Failed to save UTxO store snapshot: {e}"))
        };
        if !paired {
            return Err(LedgerError::EpochTransition(format!(
                "Failed to save UTxO store snapshot: the store is not known to hold the UTxO \
                 set at the ledger tip ({label})"
            )));
        }
        store.save_snapshot_labeled(&name, &label).map_err(err)?;
        debug!("UTxO store snapshot {name} saved ({} entries)", store.len());
        Ok(())
    }

    /// Put the attached UTxO store back to the snapshot saved at this
    /// ledger's tip.
    ///
    /// The live store is never at the loaded ledger snapshot after a crash
    /// (SIGKILL, OOM, power loss, a fatal-exit path). Memtable flushes land
    /// between snapshots, so it holds some of the blocks applied up to the
    /// crash, and nothing says which. A validating replay does not
    /// tolerate that: the inputs a replayed block spends are
    /// already gone, so an honest block fails `BadInputsUTxO`. Haskell's
    /// LedgerDB never reads live tables at startup; it restores them from the
    /// snapshot that pairs with the ledger state.
    ///
    /// On `Restored` the store is marked paired and its address index is
    /// rebuilt (the restore empties it). On `DrainedAtTip` it keeps the paired
    /// mark the drain gave it. Otherwise the store is left alone, marked
    /// unpaired, and must not be used under this ledger.
    pub fn restore_utxo_store_to_ledger_snapshot(
        &mut self,
    ) -> Result<UtxoStoreRestore, LedgerError> {
        let want = utxo_snapshot_label(&self.tip.point);
        // `attach_utxo_store` records explicitly when it filled an empty
        // store from this ledger's own inline UTxO set. (The paired flag alone
        // cannot say: attach also marks an empty store under an empty set
        // paired, and that store holds nothing to restore from.)
        let drained_here = self.utxo.utxo_set.take_drained_at_attach();
        let Some(store) = self.utxo.utxo_set.store_mut() else {
            return Ok(UtxoStoreRestore::NoStore);
        };
        let Some(name) = paired_utxo_snapshot(store, &want) else {
            if drained_here && !store.has_labelled_snapshot() {
                // The store was empty and now holds exactly the inline set of
                // the snapshot just loaded: the UTxO set at its tip, with
                // nothing stale to tell apart from it. There is no store
                // snapshot to restore, and none is needed. Marking it unpaired
                // here would refuse a store that is provably at the tip.
                return Ok(UtxoStoreRestore::DrainedAtTip);
            }
            let label = store
                .snapshot_label(&utxo_store_snapshot_name(
                    self.tip.point.slot().map(|s| s.0).unwrap_or(0),
                ))
                .ok();
            self.utxo.utxo_set.set_store_paired(false);
            return Ok(UtxoStoreRestore::Unpaired { label });
        };
        store
            .restore_from_snapshot(&name)
            .map_err(LedgerError::UtxoStoreRestore)?;
        // Counts the entries too.
        self.utxo.utxo_set.rebuild_address_index();
        self.utxo.utxo_set.set_store_paired(true);
        Ok(UtxoStoreRestore::Restored)
    }

    /// Put `store`, which is not attached yet, back to the snapshot saved at
    /// this ledger's tip. `false`, with nothing changed, when it has none or
    /// this ledger brings its own UTxOs.
    ///
    /// Nothing has read the store's live state by then, and nothing has to:
    /// the restore throws it away, whatever a crash left in it. Attaching reads
    /// all of it. A caller that got `true` marks the attached store paired.
    pub fn restore_utxo_store_before_attach(
        &self,
        store: &mut crate::utxo_store::UtxoStore,
    ) -> Result<bool, LedgerError> {
        if self.utxo.utxo_set.has_store() || !self.utxo.utxo_set.is_empty() {
            return Ok(false);
        }
        let want = utxo_snapshot_label(&self.tip.point);
        let Some(name) = paired_utxo_snapshot(store, &want) else {
            return Ok(false);
        };
        store
            .restore_from_snapshot(&name)
            .map_err(LedgerError::UtxoStoreRestore)?;
        Ok(true)
    }

    /// Replace this state with `snapshot` (a ledger snapshot loaded from
    /// disk) and put the attached UTxO store at the snapshot's tip.
    ///
    /// An LSM-mode ledger snapshot carries no UTxOs: they live in the store,
    /// which must be restored from the store snapshot labelled with the same
    /// tip. When there is none, nothing is changed and `false` is returned;
    /// adopting the snapshot over any other store state would leave UTxOs
    /// from blocks the ledger no longer has, or lose ones it needs.
    pub fn adopt_snapshot_with_utxo_store(
        &mut self,
        snapshot: LedgerState,
    ) -> Result<bool, LedgerError> {
        if !self.utxo.utxo_set.has_store() {
            self.adopt_snapshot_state(snapshot);
            return Ok(true);
        }
        let want = utxo_snapshot_label(&snapshot.tip.point);
        let store = self.utxo.utxo_set.store_mut().expect("checked above");
        let Some(name) = paired_utxo_snapshot(store, &want) else {
            return Ok(false);
        };
        store
            .restore_from_snapshot(&name)
            .map_err(LedgerError::UtxoStoreRestore)?;
        let mut store = self.utxo.utxo_set.detach_store().expect("checked above");
        store.set_indexing_enabled(true);
        // Counts the entries too.
        store.rebuild_address_index();
        self.adopt_snapshot_state(snapshot);
        self.utxo.utxo_set.attach_store(store);
        self.utxo.utxo_set.set_indexing_enabled(true);
        self.utxo.utxo_set.set_store_paired(true);
        Ok(true)
    }

    /// Attach an on-disk UTxO store to this ledger state.
    ///
    /// All subsequent UTxO operations will use the LSM-backed store.
    /// If the ledger has in-memory UTxOs (from bincode snapshot load),
    /// they are migrated to the store before attachment.
    ///
    /// # Errors
    ///
    /// An inline UTxO set (a `dugite-mem` snapshot being converted) is the
    /// complete UTxO set at its tip. Draining it into a store that already
    /// holds entries would union two UTxO sources: whatever the store held at
    /// some other slot (a previous LSM run, a backend switch, a drain that
    /// crashed) would survive as phantom outputs, and the node would accept a
    /// transaction that spends one (#1285). That is refused, never merged.
    /// The caller owns the rebuild and must hand over an empty store; the node
    /// wipes `utxo-store` before opening it. Haskell likewise never reads
    /// live tables left over from another run: ouroboros-consensus
    /// `Ouroboros.Consensus.Storage.LedgerDB.V2.LSM.loadSnapshot` (ouroboros-
    /// consensus-lsm, LSM.hs lines 541-580 at 9c25f1f0ad) opens the tables
    /// with `LSM.openTableFromSnapshotWith ... (fromString $ snapshotToDirName ds)`,
    /// i.e. from the snapshot's own named tables, and fails on a checksum
    /// mismatch; it never layers them over an existing session's contents.
    pub fn attach_utxo_store(
        &mut self,
        store: crate::utxo_store::UtxoStore,
    ) -> Result<(), LedgerError> {
        self.attach_and_visit(store, |_| ())
    }

    /// [`Self::attach_utxo_store`] and [`Self::rebuild_stake_distribution`] in
    /// one pass over the store. An empty store leaves the stake as it is.
    ///
    /// Only for a store that is at the ledger tip: the stake is that of the
    /// outputs in it.
    ///
    /// The stake this state holds was kept block by block and saved, so it must be
    /// the same. A difference is an error in that keeping, and is logged; the state
    /// goes on with the stake of the outputs.
    pub fn attach_utxo_store_and_rebuild_stake(
        &mut self,
        store: crate::utxo_store::UtxoStore,
    ) -> Result<(), LedgerError> {
        let mut stake = super::epoch::StakeOfOutputs::new(self);
        self.attach_and_visit(store, |output| stake.add(output))?;
        if !self.utxo.utxo_set.is_empty() {
            if let Some(difference) = stake.difference_from(self) {
                error!(
                    tip = %self.tip,
                    credentials = difference.credentials,
                    pointers = difference.pointers,
                    lovelace = %difference.lovelace,
                    largest = %difference.examples(),
                    "The stake in the ledger snapshot is not that of its UTxO set. This is a fault \
                     of this node. It goes on with the stake of the UTxO set, but the stake \
                     snapshots of the last epoch boundaries may have been taken from the wrong \
                     one. Leader slots in this epoch and the next may then be wrong, so that the \
                     node refuses valid blocks or forges invalid ones, and so may the rewards of \
                     the next three epoch boundaries and those already paid. A restart does not \
                     repair that. Stop the node and import the ledger state again \
                     (`mithril-import`, with the ancillary archive), which replaces all of it. \
                     Or move `utxo-store` and every `ledger-snapshot*` out of the database \
                     directory: the next start then makes the state again from the stored blocks, \
                     which can take long and can repeat the fault if this version causes it. \
                     Please report this message"
                );
            } else {
                info!(
                    credentials = stake.credentials.len(),
                    pointers = stake.pointers.len(),
                    "Compared the stake in the ledger snapshot with that of its UTxO set: no \
                     difference"
                );
            }
            self.set_stake_of_outputs(stake);
        } else {
            info!(
                "The stake in the ledger snapshot was not compared with that of its UTxO set: the \
                 UTxO set is empty"
            );
        }
        Ok(())
    }

    /// [`Self::attach_utxo_store`], showing `visit` every output of the store.
    fn attach_and_visit(
        &mut self,
        mut store: crate::utxo_store::UtxoStore,
        mut visit: impl FnMut(&dugite_primitives::transaction::TransactionOutput),
    ) -> Result<(), LedgerError> {
        let drains = !self.utxo.utxo_set.is_empty() && !self.utxo.utxo_set.has_store();
        if drains && store.holds_entries() {
            return Err(LedgerError::UtxoError(format!(
                "refusing to drain {} inline UTxOs into a UTxO store that already holds \
                 entries: the two sets would be merged and the store's stale entries would \
                 become phantom outputs. The store must be empty: move the whole `utxo-store` \
                 directory away and restart. Leave the ledger snapshots: the one in use \
                 holds its own UTxOs, and the store is rebuilt from it",
                self.utxo.utxo_set.len()
            )));
        }
        // Migrate any in-memory UTxOs to the store. `iter()` used to
        // materialise every entry into a throw-away `Vec` before the copy
        // loop; at preview scale (~3M UTxOs) that intermediate buffer was
        // multi-GB.  Stream the HashMap directly instead (#403).
        // An empty store now holds exactly the migrated set, which is the
        // set at the ledger tip. A store that already had entries holds
        // whatever was last written to it.
        let paired = !store.holds_entries();
        let drained = drains && paired;
        if drains {
            let count = self.utxo.utxo_set.len();
            tracing::info!("Migrating {} in-memory UTxOs to on-disk store", count);
            self.utxo.utxo_set.scan_all(|input, output| {
                store.insert(input.clone(), output.clone());
            });
        }
        store.set_indexing_enabled(true);
        store.rebuild_address_index_with(|_, output| visit(output));
        self.utxo.utxo_set.attach_store(store);
        self.utxo.utxo_set.set_store_paired(paired);
        self.utxo.utxo_set.set_drained_at_attach(drained);
        tracing::info!("UTxO store attached ({} entries)", self.utxo.utxo_set.len());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::LedgerStateSnapshot;
    use dugite_primitives::era::Era;
    use dugite_primitives::protocol_params::ProtocolParameters;
    use dugite_primitives::time::EpochNo;
    use dugite_primitives::value::Lovelace;

    // -----------------------------------------------------------------------
    // 1. Save/load roundtrip: verify that key fields survive serialisation
    // -----------------------------------------------------------------------

    // ── Issue #649: write_snapshot_view_to_path tests ─────────────────

    /// `write_snapshot_view_to_path` is the off-lock-friendly factor of
    /// `save_snapshot`. Given a `LedgerStateSnapshot`, it must produce a
    /// byte-identical on-disk file that `load_snapshot` can read back to
    /// the same field values.
    #[test]
    fn test_write_snapshot_view_roundtrips_via_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("view-roundtrip.bin");

        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        state.epoch = EpochNo(11);
        state.epochs.treasury = Lovelace(123_456_789);
        state.era = Era::Conway;

        let view = LedgerStateSnapshot::from(&state);
        let bytes =
            LedgerState::write_snapshot_view_to_path(&view, &path, SnapshotBackend::DugiteMem)
                .expect("static write must succeed");
        assert!(bytes > 0, "writer must report payload bytes written");

        let loaded = LedgerState::load_snapshot(&path).unwrap();
        assert_eq!(loaded.epoch, EpochNo(11));
        assert_eq!(loaded.epochs.treasury, Lovelace(123_456_789));
        assert_eq!(loaded.era, Era::Conway);
    }

    /// `save_snapshot(&self)` and `write_snapshot_view_to_path(&view)`
    /// must produce byte-identical output when given the same logical
    /// state. The whole point of factoring is for `save_ledger_snapshot`
    /// on the node side to clone a `Snapshot` under the lock and drive
    /// the disk write off the lock with no semantic change.
    #[test]
    fn test_write_view_byte_identical_to_save_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let p1 = dir.path().join("via-save.bin");
        let p2 = dir.path().join("via-view.bin");

        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        state.epoch = EpochNo(3);
        state.epochs.treasury = Lovelace(999_999);
        state.era = Era::Conway;

        state.save_snapshot(&p1).unwrap();
        let view = LedgerStateSnapshot::from(&state);
        LedgerState::write_snapshot_view_to_path(&view, &p2, SnapshotBackend::DugiteMem).unwrap();

        let bytes1 = std::fs::read(&p1).unwrap();
        let bytes2 = std::fs::read(&p2).unwrap();
        assert_eq!(
            bytes1, bytes2,
            "static write must produce byte-identical output to save_snapshot"
        );
    }

    // ── Backend meta-tag + mismatch guard (Haskell-mirror, Phase 1) ──────

    #[test]
    fn test_snapshot_backend_tag_roundtrip() {
        for b in [SnapshotBackend::DugiteMem, SnapshotBackend::DugiteLsm] {
            assert_eq!(SnapshotBackend::from_tag(b.as_tag()), Some(b));
        }
        assert_eq!(SnapshotBackend::from_tag("not-a-backend"), None);
    }

    /// A start deletes a snapshot whose sidecar is damaged and passes over one without
    /// any, so neither may be what a power loss leaves of a save: the state is on the disk
    /// before its sidecar is, and an old sidecar is gone before the new state is there.
    #[test]
    fn a_save_is_on_the_disk_step_by_step() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.bin");
        let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let steps = |state: &LedgerState| {
            durable::STEPS.with_borrow_mut(Vec::clear);
            state.save_snapshot(&path).unwrap();
            durable::STEPS.with_borrow(Vec::clone)
        };
        let save = [
            "sync the folder of s.bin",
            "sync s.tmp",
            "rename to s.bin",
            "sync the folder of s.bin",
            "sync s.bin.meta.json.tmp",
            "rename to s.bin.meta.json",
            "sync the folder of s.bin.meta.json",
        ];
        assert_eq!(steps(&state), save);
        let mut again = vec!["remove s.bin.meta.json"];
        again.extend(save);
        assert_eq!(steps(&state), again);
    }

    /// Where the file system cannot sync a folder, a save succeeds. One whose folder sync
    /// fails is an error, and leaves no sidecar.
    #[cfg(unix)]
    #[test]
    fn a_save_succeeds_where_a_folder_cannot_be_synced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.bin");
        let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        // EINVAL has this number on every system.
        durable::FOLDER_SYNCS_FAIL.set(Some(22));
        state.save_snapshot(&path).unwrap();
        state.save_snapshot(&path).unwrap();
        assert!(SnapshotMeta::read_own(&path).unwrap().is_some());

        // EIO, the same.
        durable::FOLDER_SYNCS_FAIL.set(Some(5));
        assert!(state.save_snapshot(&path).is_err());
        assert!(SnapshotMeta::read_own(&path).unwrap().is_none());
        durable::FOLDER_SYNCS_FAIL.set(None);
        state.save_snapshot(&path).unwrap();
    }

    /// No sync is of more than a piece and one write, however long the file is.
    #[test]
    fn a_long_file_is_synced_in_pieces() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let file = std::fs::File::create(dir.path().join("f")).unwrap();
        let mut file = durable::InPieces::new(file);
        file.piece = 10;
        durable::STEPS.with_borrow_mut(Vec::clear);
        for i in 0..7u8 {
            file.write_all(&[i; 4]).unwrap();
        }
        // Before the 4th and the 7th write, of 12 bytes each.
        durable::STEPS.with_borrow(|s| assert_eq!(*s, ["sync a piece", "sync a piece"]));
        assert_eq!(file.not_synced, 4);
        let written = std::fs::read(dir.path().join("f")).unwrap();
        assert_eq!(written, (0..7u8).flat_map(|i| [i; 4]).collect::<Vec<_>>());
    }

    #[test]
    fn test_meta_sidecar_written_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger-snapshot-epoch5-slot999.bin");
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        state.epoch = EpochNo(5);
        let view = LedgerStateSnapshot::from(&state);
        LedgerState::write_snapshot_view_to_path(&view, &path, SnapshotBackend::DugiteLsm).unwrap();

        // The `.bin.meta.json` sidecar must exist and roundtrip.
        let meta = SnapshotMeta::load(&path).expect("sidecar must exist after write");
        assert_eq!(meta.backend, "dugite-lsm");
        assert_eq!(meta.snapshot_version, LedgerState::SNAPSHOT_VERSION);
        // blake2b-256 → 64 hex chars.
        assert_eq!(meta.state_checksum.len(), 64);
    }

    /// A new snapshot whose sidecar is not written, by a crash or a failure, is not
    /// left with the sidecar of the file it replaced, or of one that is gone.
    #[test]
    fn a_new_snapshot_is_never_left_with_an_old_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger-snapshot-epoch5-slot999.bin");
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let write = |state: &LedgerState| {
            let view = LedgerStateSnapshot::from(state);
            LedgerState::write_snapshot_view_to_path(&view, &path, SnapshotBackend::DugiteLsm)
                .unwrap();
        };
        write(&state);
        let old = SnapshotMeta::load(&path).expect("sidecar");
        assert!(old.describes(&path).unwrap());

        // The sidecar cannot be written: a folder is where its staging file goes.
        let staging = dir
            .path()
            .join("ledger-snapshot-epoch5-slot999.bin.meta.json.tmp");
        std::fs::create_dir(&staging).unwrap();
        state.epoch = EpochNo(5);
        let view = LedgerStateSnapshot::from(&state);
        LedgerState::write_snapshot_view_to_path(&view, &path, SnapshotBackend::DugiteLsm)
            .expect_err("a save without its sidecar is no save");
        assert!(!old.describes(&path).unwrap(), "control: another file");
        assert!(SnapshotMeta::load(&path).is_none());
        // One an earlier build left there is not read as this file's.
        std::fs::remove_dir(&staging).unwrap();
        old.write_atomic(&path).unwrap();
        assert!(SnapshotMeta::load(&path).is_some(), "control");
        assert!(SnapshotMeta::read_own(&path).unwrap().is_none());

        write(&state);
        let new = SnapshotMeta::read_own(&path).unwrap().expect("sidecar");
        assert!(new.describes(&path).unwrap());
    }

    #[test]
    fn a_save_counts_the_bytes_it_writes() {
        let dir = tempfile::tempdir().unwrap();
        let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let view = LedgerStateSnapshot::from(&state);
        let path = dir.path().join("ledger-snapshot.bin");
        let before = save_progress();
        let total =
            LedgerState::write_snapshot_view_to_path(&view, &path, SnapshotBackend::DugiteMem)
                .unwrap();
        // All but the header. Other tests may save at the same time.
        assert!(save_progress() - before >= total - 37);
    }

    #[test]
    fn test_guard_rejects_backend_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger-snapshot.bin");
        let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let view = LedgerStateSnapshot::from(&state);
        // Snapshot tagged as the LSM backend.
        LedgerState::write_snapshot_view_to_path(&view, &path, SnapshotBackend::DugiteLsm).unwrap();

        // Loading under the in-memory backend is a mismatch (must be rejected).
        assert!(matches!(
            check_snapshot_backend_match(&path, &state, dir.path(), SnapshotBackend::DugiteMem),
            BackendCheckResult::Mismatch { .. }
        ));
        // Loading under the matching LSM backend is fine.
        assert_eq!(
            check_snapshot_backend_match(&path, &state, dir.path(), SnapshotBackend::DugiteLsm),
            BackendCheckResult::Ok
        );
    }

    #[test]
    fn test_guard_mem_snapshot_under_lsm_is_convertible() {
        // The mithril-import path always writes a `dugite-mem` snapshot (inline
        // UTxOs). Loading it under the LSM backend must NOT be a hard mismatch
        // (which would force a from-genesis replay); it is `Convertible`, and
        // the node migrates the inline UTxOs into the LSM store at attach time.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger-snapshot.bin");
        let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let view = LedgerStateSnapshot::from(&state);
        LedgerState::write_snapshot_view_to_path(&view, &path, SnapshotBackend::DugiteMem).unwrap();

        assert!(
            matches!(
                check_snapshot_backend_match(&path, &state, dir.path(), SnapshotBackend::DugiteLsm),
                BackendCheckResult::Convertible {
                    snapshot_backend: SnapshotBackend::DugiteMem,
                    configured_backend: SnapshotBackend::DugiteLsm,
                }
            ),
            "a dugite-mem snapshot under the LSM backend must be convertible, not rejected"
        );
        // The same mem snapshot under the mem backend is a plain match.
        assert_eq!(
            check_snapshot_backend_match(&path, &state, dir.path(), SnapshotBackend::DugiteMem),
            BackendCheckResult::Ok
        );
    }

    #[test]
    fn test_guard_lsm_snapshot_under_mem_is_hard_mismatch() {
        // The reverse direction is NOT convertible: an LSM snapshot keeps its
        // UTxOs in the adjacent `utxo-store/` tree, not inline, so loading it
        // under the in-memory backend must be a hard mismatch (matches Haskell
        // `V2/InMemory.hs`, which rejects any non-`UTxOHDMemSnapshot`).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger-snapshot.bin");
        let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let view = LedgerStateSnapshot::from(&state);
        LedgerState::write_snapshot_view_to_path(&view, &path, SnapshotBackend::DugiteLsm).unwrap();

        assert!(matches!(
            check_snapshot_backend_match(&path, &state, dir.path(), SnapshotBackend::DugiteMem),
            BackendCheckResult::Mismatch {
                snapshot_backend: SnapshotBackend::DugiteLsm,
                configured_backend: SnapshotBackend::DugiteMem,
            }
        ));
    }

    #[test]
    fn test_guard_backcompat_missing_sidecar_infers_backend() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger-snapshot.bin");
        let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let view = LedgerStateSnapshot::from(&state);
        LedgerState::write_snapshot_view_to_path(&view, &path, SnapshotBackend::DugiteLsm).unwrap();
        // Simulate a pre-meta snapshot (e.g. existing db-mainnet): drop the sidecar.
        std::fs::remove_file(SnapshotMeta::sidecar_path(&path)).unwrap();
        // Empty in-mem utxo_set + a `utxo-store` dir ⇒ inferred DugiteLsm.
        std::fs::create_dir_all(dir.path().join("utxo-store")).unwrap();
        assert_eq!(
            check_snapshot_backend_match(&path, &state, dir.path(), SnapshotBackend::DugiteLsm),
            BackendCheckResult::Ok,
            "no-sidecar LSM db must still load under LSM (back-compat)"
        );
        assert!(matches!(
            check_snapshot_backend_match(&path, &state, dir.path(), SnapshotBackend::DugiteMem),
            BackendCheckResult::Mismatch { .. }
        ));
    }

    #[test]
    fn test_guard_backcompat_indeterminate_is_accepted() {
        // Empty utxo_set, no utxo-store dir, no sidecar ⇒ cannot infer ⇒
        // accept provisionally under any backend (do not reject).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger-snapshot.bin");
        let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let view = LedgerStateSnapshot::from(&state);
        LedgerState::write_snapshot_view_to_path(&view, &path, SnapshotBackend::DugiteMem).unwrap();
        std::fs::remove_file(SnapshotMeta::sidecar_path(&path)).unwrap();
        assert_eq!(
            check_snapshot_backend_match(&path, &state, dir.path(), SnapshotBackend::DugiteLsm),
            BackendCheckResult::Ok
        );
    }

    /// Save a `LedgerState` with recognisable field values, load it back, and
    /// verify that `epoch`, `treasury`, and `era` are preserved exactly.
    #[test]
    fn test_save_load_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("roundtrip.bin");

        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        state.epoch = EpochNo(7);
        state.epochs.treasury = Lovelace(42_000_000);
        state.era = Era::Conway;

        state.save_snapshot(&path).unwrap();
        let loaded = LedgerState::load_snapshot(&path).unwrap();

        assert_eq!(loaded.epoch, EpochNo(7), "epoch must survive roundtrip");
        assert_eq!(
            loaded.epochs.treasury,
            Lovelace(42_000_000),
            "treasury must survive roundtrip"
        );
        assert_eq!(loaded.era, Era::Conway, "era must survive roundtrip");
    }

    // -----------------------------------------------------------------------
    // 2. Magic bytes: first 4 bytes of the on-disk file must be b"DUGT"
    // -----------------------------------------------------------------------

    /// Save a snapshot and verify that the raw on-disk file starts with the
    /// expected `DUGT` magic word.
    #[test]
    fn test_magic_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("magic.bin");

        let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        state.save_snapshot(&path).unwrap();

        let raw = std::fs::read(&path).unwrap();
        assert!(raw.len() >= 4, "snapshot file must be at least 4 bytes");
        assert_eq!(&raw[..4], b"DUGT", "first 4 bytes must be magic word DUGT");
    }

    // -----------------------------------------------------------------------
    // 3. Checksum verification: stored checksum matches blake2b-256 of payload
    // -----------------------------------------------------------------------

    /// Save a snapshot, then manually re-derive the blake2b-256 checksum over
    /// the payload region (bytes 37..) and assert it equals the stored
    /// checksum (bytes 5..37).
    #[test]
    fn test_checksum_verification() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("checksum.bin");

        let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        state.save_snapshot(&path).unwrap();

        let raw = std::fs::read(&path).unwrap();

        // Header layout: DUGT(4) + version(1) + checksum(32) + payload(N)
        assert!(
            raw.len() > 37,
            "snapshot must be longer than the 37-byte header"
        );
        let stored_checksum = &raw[5..37];
        let payload = &raw[37..];
        let computed = dugite_primitives::hash::blake2b_256(payload);
        assert_eq!(
            computed.as_bytes(),
            stored_checksum,
            "stored checksum must equal blake2b-256(payload)"
        );
    }

    // -----------------------------------------------------------------------
    // 4. Corrupted data detected: flipping a payload byte must cause an error
    // -----------------------------------------------------------------------

    /// Save a snapshot, flip a single byte in the payload region, then attempt
    /// to load it — the checksum mismatch must produce a `LedgerError`.
    #[test]
    fn test_corrupted_data_detected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("corrupt.bin");

        let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        state.save_snapshot(&path).unwrap();

        // Flip a byte in the payload (byte 40 is well within the payload region).
        let mut raw = std::fs::read(&path).unwrap();
        assert!(
            raw.len() > 40,
            "snapshot must be long enough to corrupt byte 40"
        );
        raw[40] ^= 0xFF;
        std::fs::write(&path, &raw).unwrap();

        let result = LedgerState::load_snapshot(&path);
        assert!(
            result.is_err(),
            "loading a corrupted snapshot must return an error"
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("checksum") || msg.contains("corrupt"),
            "error message must mention checksum or corruption, got: {msg}"
        );
    }

    // -----------------------------------------------------------------------
    // 5. Size limit enforcement: MAX_SNAPSHOT_SIZE constant and reject path
    // -----------------------------------------------------------------------

    /// Verify that `MAX_SNAPSHOT_SIZE` is 10 GiB and that a file whose raw
    /// length exceeds the limit is rejected before any deserialisation attempt.
    #[test]
    fn test_size_limit_enforcement() {
        // The constant must be exactly 10 GiB.
        assert_eq!(
            MAX_SNAPSHOT_SIZE,
            10 * 1024 * 1024 * 1024,
            "MAX_SNAPSHOT_SIZE must be 10 GiB"
        );

        // Write a tiny file whose first 8 bytes encode a length field larger
        // than MAX_SNAPSHOT_SIZE — the raw-bytes size check triggers first.
        // We achieve this by writing (MAX_SNAPSHOT_SIZE + 1) bytes so that
        // the check `raw.len() > MAX_SNAPSHOT_SIZE` fires immediately.
        //
        // Writing 10 GiB to disk is impractical in a unit test, so instead
        // we construct a file that *claims* (via its bincode length prefix)
        // to contain an enormous allocation.  The with_limit() guard inside
        // load_snapshot rejects it at the deserialization stage.
        let dir = tempfile::tempdir().unwrap();
        let malicious_path = dir.path().join("malicious.bin");

        // Raw bincode (no DUGT header, so raw path taken): a u64 length
        // that exceeds MAX_SNAPSHOT_SIZE.
        let huge_len: u64 = (MAX_SNAPSHOT_SIZE as u64) + 1;
        let mut payload = huge_len.to_le_bytes().to_vec();
        payload.extend_from_slice(&[0u8; 64]); // padding so the file exists
        std::fs::write(&malicious_path, &payload).unwrap();

        let result = LedgerState::load_snapshot(&malicious_path);
        // The file is < MAX_SNAPSHOT_SIZE bytes so the raw-size gate passes,
        // but bincode's with_limit() should reject the giant allocation.
        assert!(
            result.is_err(),
            "a snapshot claiming a huge allocation must be rejected"
        );
    }

    // -----------------------------------------------------------------------
    // 6. Header-less snapshots must be rejected (no back-compat path)
    // -----------------------------------------------------------------------

    /// A plain bincode-serialised snapshot without the `DUGT` framing header
    /// must be rejected by `load_snapshot`. Pre-1.0 dugite makes no snapshot
    /// back-compat guarantee; the legacy raw-bincode loader was removed
    /// along with the rest of the snapshot back-compat machinery.
    #[test]
    fn test_unframed_snapshot_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy-raw.bin");

        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        state.epoch = EpochNo(3);

        let snapshot = LedgerStateSnapshot::from(&state);
        let raw_bincode = bincode::serialize(&snapshot).unwrap();
        std::fs::write(&path, &raw_bincode).unwrap();

        let err = LedgerState::load_snapshot(&path).unwrap_err();
        assert!(
            matches!(err, LedgerError::DamagedSnapshot { .. }),
            "expected DamagedSnapshot error, got {err:?}",
        );
    }

    // -----------------------------------------------------------------------
    // 7. Version byte in header: byte at position 4 must equal SNAPSHOT_VERSION
    // -----------------------------------------------------------------------

    /// Save a snapshot and assert that byte 4 (the version field) equals
    /// the current `SNAPSHOT_VERSION` constant (whatever it happens to be).
    #[test]
    fn test_version_in_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("version.bin");

        let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        state.save_snapshot(&path).unwrap();

        let raw = std::fs::read(&path).unwrap();
        assert!(raw.len() > 4, "snapshot must be longer than 4 bytes");
        assert_eq!(
            raw[4],
            LedgerState::SNAPSHOT_VERSION,
            "byte 4 must be SNAPSHOT_VERSION ({})",
            LedgerState::SNAPSHOT_VERSION
        );
    }

    // -----------------------------------------------------------------------
    // 8. Atomic write: the .tmp file must NOT exist after save completes
    // -----------------------------------------------------------------------

    /// Save a snapshot and verify that the `.tmp` staging file has been
    /// renamed away and does not exist on disk after `save_snapshot` returns.
    #[test]
    fn test_atomic_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("atomic.bin");
        let tmp_path = path.with_extension("tmp");

        let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        state.save_snapshot(&path).unwrap();

        // The final file must exist.
        assert!(
            path.exists(),
            "final snapshot file must exist after save_snapshot"
        );
        // The temporary staging file must have been renamed away.
        assert!(
            !tmp_path.exists(),
            ".tmp staging file must not exist after save_snapshot completes (atomic rename)"
        );
    }

    // -----------------------------------------------------------------------
    // 9. Version-mismatch quarantine (issue #609)
    // -----------------------------------------------------------------------
    //
    // When the on-disk SNAPSHOT_VERSION is older than the current code's
    // SNAPSHOT_VERSION, the bincode layout is not forward-compatible: any
    // field added, removed, or reordered in `LedgerStateSnapshot` (or any of
    // its transitively-serialised types like `CostModels`) makes the prior
    // stream undecodable. Issue #609 reported the user-visible failure mode:
    //
    //   WARN dugite_ledger::state::snapshot: Snapshot version mismatch
    //         snapshot_version=15 current_version=16
    //   Failed to load ledger snapshot, starting fresh:
    //         tag for enum is not valid, found 65
    //
    // Followed by silent deletion of the ledger snapshot and a full from-
    // genesis re-sync.
    //
    // The two tests below pin the new behaviour:
    //
    //   * `load_snapshot` returns `Err` *immediately* on a version that is
    //     less than `SNAPSHOT_VERSION` — it must not attempt the doomed
    //     bincode decode.
    //   * The unreadable file is renamed to `<name>.vNN-unreadable` so that
    //     (a) its bytes are preserved for forensic inspection and (b) the
    //     `.bin` suffix-based enumerator in `dugite_node::startup` does not
    //     pick it back up on the next restart.

    /// Version 47 inserted the reward pulser's position into the layout, and 48 changed
    /// `active_slots_coeff`, so a version-45 or version-46 snapshot cannot be decoded as one:
    /// each is refused and quarantined, and the ledger is rebuilt by replay. See
    /// `SNAPSHOT_VERSION` 47 and 48.
    #[test]
    fn pre_pulser_position_snapshots_are_replayed() {
        use dugite_primitives::era::Era;
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, era: Era, version: u8| {
            let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
            state.era = era;
            let path = dir.path().join(name);
            state.save_snapshot(&path).unwrap();
            let mut raw = std::fs::read(&path).unwrap();
            raw[4] = version; // the checksum covers the payload only
            std::fs::write(&path, raw).unwrap();
            path
        };
        for version in [45u8, 46] {
            let name = format!("conway-v{version}.bin");
            let old = write(&name, Era::Conway, version);
            let err = LedgerState::load_snapshot(&old).unwrap_err().to_string();
            assert!(err.contains("replaying"), "{err}");
            assert!(!old.exists(), "quarantined, not retried on the next start");
            assert!(dir
                .path()
                .join(format!("{name}.v{version}-unreadable"))
                .exists());
        }
        let now = write(
            "byron-current.bin",
            Era::Byron,
            LedgerState::SNAPSHOT_VERSION,
        );
        assert_eq!(LedgerState::load_snapshot(&now).unwrap().era, Era::Byron);
    }

    /// A snapshot can carry a coefficient that no genesis can, with a checksum that is
    /// right. Such a file is refused, wherever in it the parameters are.
    #[test]
    fn a_snapshot_with_an_impossible_active_slot_coefficient_is_refused() {
        use crate::state::FuturePParams;
        use dugite_primitives::transaction::Rational;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bin");
        let load = |place: &str, numerator: u64, denominator: u64| {
            let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
            let f = Rational {
                numerator,
                denominator,
            };
            let mut with_f = ProtocolParameters::mainnet_defaults();
            with_f.active_slots_coeff = f.clone();
            let gov = std::sync::Arc::make_mut(&mut state.gov.governance);
            match place {
                "current" => state.epochs.protocol_params.active_slots_coeff = f,
                "previous" => state.epochs.prev_protocol_params.active_slots_coeff = f,
                "definite" => {
                    gov.future_pparams = FuturePParams::DefinitePParamsUpdate(Box::new(with_f))
                }
                "potential" => {
                    gov.future_pparams =
                        FuturePParams::PotentialPParamsUpdate(Some(Box::new(with_f)))
                }
                _ => unreachable!(),
            }
            state.save_snapshot(&path).unwrap();
            LedgerState::load_snapshot(&path).map(|_| ())
        };
        const E19: u64 = 10_000_000_000_000_000_000;
        for place in ["current", "previous", "definite", "potential"] {
            for (numerator, denominator) in [(1, 20), (1, 1), (1, E19)] {
                load(place, numerator, denominator).unwrap_or_else(|e| panic!("{place}: {e}"));
            }
            for (numerator, denominator) in [(0, 1), (0, 0), (1, 0), (21, 20), (1, E19 + 1)] {
                let e = load(place, numerator, denominator).unwrap_err().to_string();
                assert!(
                    e.contains(&format!(
                        "active slot coefficient {numerator}/{denominator}"
                    )),
                    "{place}: {e}"
                );
            }
        }
    }

    /// Version 48 changes `ProtocolParameters.active_slots_coeff` from an `f64` to an exact
    /// ratio, inside every embedded `ProtocolParameters`, so a version-47 snapshot (written by
    /// the build that stored the `f64`) cannot be decoded: it is REFUSED and quarantined, and
    /// the ledger is rebuilt by replay, whatever its tip era. The same holds for every older
    /// version. See `SNAPSHOT_VERSION` 48.
    #[test]
    fn pre_exact_active_slots_coeff_snapshots_are_replayed() {
        use dugite_primitives::era::Era;
        let dir = tempfile::tempdir().unwrap();
        for (version, era) in [
            (45u8, Era::Conway),
            (45, Era::Byron),
            (46, Era::Conway),
            (47, Era::Conway),
            (47, Era::Byron),
            (48, Era::Conway),
            (49, Era::Conway),
        ] {
            let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
            state.era = era;
            let path = dir.path().join(format!("{era:?}-v{version}.bin"));
            state.save_snapshot(&path).unwrap();
            let mut raw = std::fs::read(&path).unwrap();
            raw[4] = version; // the checksum covers the payload only
            std::fs::write(&path, raw).unwrap();
            let err = LedgerState::load_snapshot(&path).unwrap_err().to_string();
            assert!(err.contains("replaying"), "{version} {era:?}: {err}");
            assert!(!path.exists(), "quarantined, not retried on the next start");
        }
        // The current version loads.
        let now = dir.path().join("now.bin");
        LedgerState::new(ProtocolParameters::mainnet_defaults())
            .save_snapshot(&now)
            .unwrap();
        assert!(LedgerState::load_snapshot(&now).is_ok());
    }

    /// Build a synthetic snapshot file whose header advertises `version`
    /// (must be ≥ 1, < `SNAPSHOT_VERSION`, and < 128 so that the versioned
    /// header branch is taken) but whose payload is empty. The blake2b
    /// checksum is the digest of the empty payload, so the header itself is
    /// internally consistent — we want `load_snapshot` to reject on the
    /// version check, not on a checksum mismatch.
    fn write_versioned_snapshot_stub(path: &Path, version: u8) {
        assert!(
            version > 0 && version < 128 && version < LedgerState::SNAPSHOT_VERSION,
            "stub helper expects an older, valid version byte"
        );
        let mut bytes = Vec::with_capacity(37);
        bytes.extend_from_slice(b"DUGT");
        bytes.push(version);
        let empty_payload_hash = dugite_primitives::hash::blake2b_256(&[]);
        bytes.extend_from_slice(empty_payload_hash.as_bytes());
        std::fs::write(path, &bytes).unwrap();
    }

    /// Older snapshot versions must produce a clear, version-aware error
    /// *before* bincode is invoked. Issue #609 — silent chain wipe.
    #[test]
    fn test_version_mismatch_returns_error_and_does_not_attempt_decode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.bin");
        // Use the version one behind the current code path — that's the
        // exact case from the #609 reproduction (v15 read by v16 binary).
        let old_version = LedgerState::SNAPSHOT_VERSION - 2;
        write_versioned_snapshot_stub(&path, old_version);

        let result = LedgerState::load_snapshot(&path);
        let err = result.expect_err("older snapshot version must be rejected");
        let msg = err.to_string();

        // Error must surface BOTH version numbers so an operator reading
        // logs can immediately tell which bump caused the rejection.
        assert!(
            msg.contains(&old_version.to_string()),
            "error must mention on-disk version {old_version}, got: {msg}"
        );
        assert!(
            msg.contains(&LedgerState::SNAPSHOT_VERSION.to_string()),
            "error must mention current SNAPSHOT_VERSION {}, got: {msg}",
            LedgerState::SNAPSHOT_VERSION
        );
        // Error must NOT be the bincode tag-decode noise from the old code
        // path. If this assertion ever fires, the early-return version
        // guard has regressed and silent chain wipe is back.
        assert!(
            !msg.contains("tag for enum is not valid"),
            "version mismatch must not surface bincode-internal errors, got: {msg}"
        );
    }

    /// Quarantine renames the unreadable file to `<name>.vNN-unreadable`
    /// inside the same directory, so that (a) the bytes survive for
    /// forensics and (b) the next startup does not retry it (the
    /// `.bin`-suffix enumerator no longer matches).
    #[test]
    fn test_version_mismatch_quarantines_original_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("quarantine.bin");
        let old_version = LedgerState::SNAPSHOT_VERSION - 2;
        write_versioned_snapshot_stub(&path, old_version);

        let _ = LedgerState::load_snapshot(&path);

        // The original `.bin` must no longer exist — otherwise the next
        // restart would attempt to load it again and hit the same failure.
        assert!(
            !path.exists(),
            "unreadable snapshot must be moved out of the .bin slot"
        );

        // The expected quarantine path must exist and contain the original
        // header bytes (so post-mortem tooling can decode the version
        // field even after the file is renamed).
        let expected_quarantine = {
            let mut s = path.as_os_str().to_owned();
            s.push(format!(".v{old_version}-unreadable"));
            PathBuf::from(s)
        };
        assert!(
            expected_quarantine.exists(),
            "quarantined file must exist at {}",
            expected_quarantine.display()
        );
        let bytes = std::fs::read(&expected_quarantine).unwrap();
        assert_eq!(&bytes[..4], b"DUGT", "quarantine must preserve magic word");
        assert_eq!(
            bytes[4], old_version,
            "quarantine must preserve original version byte"
        );

        // The quarantine extension must not match the `*.bin` glob the
        // startup enumerator uses, so the next restart skips it. We
        // assert that here against the literal suffix the enumerator
        // checks for (`.bin`), which would be brittle to re-import — but
        // is sufficient as a defense-in-depth check that the rename did
        // its job.
        assert!(
            !expected_quarantine
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.ends_with(".bin"))
                .unwrap_or(false),
            "quarantined filename must not end with .bin"
        );
    }
}

/// The label of a "ledger" UTxO snapshot saved at `tip`.
pub fn utxo_snapshot_label(tip: &dugite_primitives::block::Point) -> String {
    match tip {
        dugite_primitives::block::Point::Origin => "utxo tip=origin".to_string(),
        dugite_primitives::block::Point::Specific(slot, hash) => {
            format!("utxo tip={}:{}", slot.0, hash.to_hex())
        }
    }
}

/// The name of the UTxO store snapshot saved with the ledger snapshot whose
/// tip is at `slot`. Its label ([`utxo_snapshot_label`]) carries the full
/// tip, which a restore checks.
pub fn utxo_store_snapshot_name(slot: u64) -> String {
    format!("slot-{slot}")
}

/// The slot a [`utxo_store_snapshot_name`] names, `None` for any other name.
pub fn parse_utxo_store_snapshot_name(name: &str) -> Option<u64> {
    let slot = name.strip_prefix("slot-")?;
    if slot.is_empty() || !slot.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    slot.parse().ok()
}

/// The suffix of a store snapshot directory still being written.
pub const UTXO_SNAPSHOT_STAGING_SUFFIX: &str = dugite_lsm::SNAPSHOT_STAGING_SUFFIX;

/// The suffix of a store snapshot that was replaced and not deleted yet. It
/// ends in [`UTXO_SNAPSHOT_STAGING_SUFFIX`].
pub const UTXO_SNAPSHOT_REPLACED_SUFFIX: &str = dugite_lsm::SNAPSHOT_REPLACED_SUFFIX;

/// The single store snapshot a node wrote before snapshots were named by
/// slot. Unlabelled when written before labels existed; then it cannot be
/// placed on the chain (see `attach_utxo_store_at_open` in dugite-node).
pub const LEGACY_UTXO_SNAPSHOT: &str = "ledger";
/// The one before it, kept by an earlier development build.
pub const LEGACY_UTXO_SNAPSHOT_PREV: &str = "ledger-prev";

/// The tip a UTxO store snapshot label names: `Some(None)` for Origin,
/// `Some(Some((slot, hash)))` otherwise, `None` if `label` is not one
/// [`utxo_snapshot_label`] writes.
pub fn parse_utxo_snapshot_label(
    label: &str,
) -> Option<Option<(u64, dugite_primitives::hash::Hash32)>> {
    let rest = label.strip_prefix("utxo tip=")?;
    if rest == "origin" {
        return Some(None);
    }
    let (slot, hash) = rest.split_once(':')?;
    let slot = slot.parse::<u64>().ok()?;
    let hash = dugite_primitives::hash::Hash32::from_hex(hash).ok()?;
    Some(Some((slot, hash)))
}

/// A file or folder that says which snapshots there are could not be read. What
/// it holds is unknown, so this is not "there is none".
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("cannot read {}: {error}", path.display())]
pub struct UnreadableStoreSnapshot {
    pub path: std::path::PathBuf,
    pub error: String,
    /// No file handle was left.
    pub out_of_file_handles: bool,
    /// It was read, and is not what was written: a restart does not change that.
    pub damaged: bool,
}

impl UnreadableStoreSnapshot {
    pub fn new(path: &std::path::Path, e: &std::io::Error) -> Self {
        Self {
            path: path.to_path_buf(),
            error: e.to_string(),
            out_of_file_handles: dugite_lsm::is_out_of_file_handles(e),
            damaged: false,
        }
    }
}

/// The tip of the store snapshot named for `slot`; `None` when it does not
/// exist or its label names no tip at that slot. Read from the snapshot
/// metadata on disk, so it works before the store is opened. `store_dir` is
/// the store's directory (`utxo-store`).
pub fn utxo_store_snapshot_tip(
    store_dir: &std::path::Path,
    slot: u64,
) -> Result<Option<(u64, dugite_primitives::hash::Hash32)>, UnreadableStoreSnapshot> {
    let label = utxo_store_snapshot_label(store_dir, &utxo_store_snapshot_name(slot))?;
    Ok(label
        .and_then(|label| parse_utxo_snapshot_label(&label).flatten())
        .filter(|(s, _)| *s == slot))
}

/// The label of the store snapshot `name`, read from its metadata on disk
/// without opening the store. `None` when there is no such complete
/// snapshot; one whose metadata is damaged is an error that says so.
/// `store_dir` is the store's directory (`utxo-store`).
pub fn utxo_store_snapshot_label(
    store_dir: &std::path::Path,
    name: &str,
) -> Result<Option<String>, UnreadableStoreSnapshot> {
    dugite_lsm::find_snapshot_label(store_dir, name).map_err(|e| {
        let path = dugite_lsm::snapshot_metadata_path(store_dir, name);
        UnreadableStoreSnapshot {
            damaged: e.kind() == std::io::ErrorKind::InvalidData,
            ..UnreadableStoreSnapshot::new(&path, &e)
        }
    })
}

/// The tips of every store snapshot named by slot that carries one, newest
/// first. `store_dir` is the store's directory (`utxo-store`). What cannot be
/// read is left out: decide nothing destructive on this list.
pub fn utxo_store_pair_tips(
    store_dir: &std::path::Path,
) -> Vec<(u64, dugite_primitives::hash::Hash32)> {
    let mut tips: Vec<_> = dugite_lsm::list_snapshots(store_dir)
        .iter()
        .filter_map(|name| parse_utxo_store_snapshot_name(name))
        .filter_map(|slot| utxo_store_snapshot_tip(store_dir, slot).ok().flatten())
        .collect();
    tips.sort_by_key(|t| std::cmp::Reverse(t.0));
    tips
}

/// Whether the store at `store_dir` has any snapshot labelled with the
/// ledger tip it was saved at. A store without one cannot pair with a ledger
/// snapshot. See [`utxo_store_pair_tips`] for what cannot be read.
pub fn utxo_store_has_labelled_snapshot(store_dir: &std::path::Path) -> bool {
    !utxo_store_pair_tips(store_dir).is_empty()
}

/// Rename the labelled store snapshots an earlier build saved under fixed
/// names ([`LEGACY_UTXO_SNAPSHOT`], [`LEGACY_UTXO_SNAPSHOT_PREV`]) to the
/// name for their tip's slot, so they pair with their ledger snapshots. An
/// unlabelled one is left alone. Returns how many were renamed. Safe to
/// repeat after a crash: each rename is whole. When a label cannot be read
/// nothing is renamed.
pub fn migrate_legacy_utxo_store_snapshots(
    store_dir: &std::path::Path,
) -> Result<usize, LegacySnapshotError> {
    let mut renames = Vec::new();
    // The older one first, so the newer one wins if both name one slot.
    for legacy in [LEGACY_UTXO_SNAPSHOT_PREV, LEGACY_UTXO_SNAPSHOT] {
        let label = match utxo_store_snapshot_label(store_dir, legacy) {
            Ok(Some(label)) => label,
            // The build that used these names wrote no checksum: the store is of an
            // older schema, which is judged after this.
            Ok(None) => continue,
            Err(e) if e.damaged => continue,
            Err(e) => return Err(e.into()),
        };
        let Some(Some((slot, _))) = parse_utxo_snapshot_label(&label) else {
            continue;
        };
        renames.push((legacy, utxo_store_snapshot_name(slot)));
    }
    for (legacy, name) in &renames {
        dugite_lsm::rename_snapshot(store_dir, legacy, name)?;
    }
    Ok(renames.len())
}

/// Why [`migrate_legacy_utxo_store_snapshots`] failed.
#[derive(Debug, thiserror::Error)]
pub enum LegacySnapshotError {
    /// A label could not be read. Nothing was renamed.
    #[error(transparent)]
    Unreadable(#[from] UnreadableStoreSnapshot),
    #[error(transparent)]
    Rename(#[from] dugite_lsm::Error),
}

impl crate::utxo_store::UtxoStore {
    /// The tips of this store's snapshots named by slot, newest first. See
    /// [`utxo_store_pair_tips`].
    pub fn pair_tips(&self) -> Vec<(u64, dugite_primitives::hash::Hash32)> {
        utxo_store_pair_tips(self.path())
    }

    /// Whether any snapshot of this store carries a tip label.
    pub fn has_labelled_snapshot(&self) -> bool {
        utxo_store_has_labelled_snapshot(self.path())
    }
}

/// The store snapshot whose label is `label`: the one named for its slot.
fn paired_utxo_snapshot(store: &crate::utxo_store::UtxoStore, label: &str) -> Option<String> {
    let slot = match parse_utxo_snapshot_label(label)? {
        Some((slot, _)) => slot,
        None => 0,
    };
    let name = utxo_store_snapshot_name(slot);
    store
        .snapshot_label(&name)
        .is_ok_and(|l| l == label)
        .then_some(name)
}

/// Outcome of [`LedgerState::restore_utxo_store_to_ledger_snapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UtxoStoreRestore {
    /// The store now holds the UTxO set at the ledger tip.
    Restored,
    /// The store was empty when attached and was just filled from this
    /// ledger's own inline UTxO set (an in-memory snapshot converted to the
    /// LSM backend), so it already holds the set at the ledger tip and stays
    /// paired. It was not touched.
    DrainedAtTip,
    /// No on-disk store is attached; the UTxO set came with the snapshot.
    NoStore,
    /// The store's "ledger" snapshot is missing, unlabelled, or from another
    /// tip. The store was not touched.
    Unpaired { label: Option<String> },
}
