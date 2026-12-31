//! Which ledger snapshot the node starts from, and which ones it keeps.
//!
//! cardano-node's LedgerDB comes up anchored at the immutable tip and
//! re-pushes the volatile chain as individually rollback-able states, so a
//! rollback of up to k blocks after a restart is served in memory
//! (`LedgerDB/V2.hs` snapshots `anchorHandle`; init `pruneToImmTipOnly`s).
//!
//! dugite writes its snapshots at the live tip and gets the same guarantee
//! from which one it starts with. A snapshot is a start point only when the
//! ChainDB says it is final enough: its tip is on the selected chain and at
//! least k blocks below the selected tip, or on the immutable chain. The
//! startup replay then re-applies the whole volatile suffix after it, with
//! validation, pushing a delta per block, so the in-memory window again
//! covers every rollback up to k. The snapshot's own tip only has to match
//! the ChainDB's block at its slot: a file never vouches for itself, and one
//! whose tip a fork switch orphaned is never chosen.
//!
//! With the LSM backend a ledger snapshot holds no UTxOs. It is a start
//! point only together with the UTxO store snapshot saved at its tip
//! ([`dugite_ledger::state::utxo_store_snapshot_name`]); either one without
//! the other is not.

use std::path::{Path, PathBuf};

use dugite_ledger::state::UnreadableStoreSnapshot;
use dugite_ledger::Sidecar;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use tracing::{debug, info, warn};

/// The prefix of a ledger snapshot file name; see [`ledger_snapshot_path`].
const FILE_PREFIX: &str = "ledger-snapshot-epoch";

/// `ledger-snapshot.bin`: a hard link to the newest ledger snapshot.
pub(crate) const LATEST_SNAPSHOT: &str = "ledger-snapshot.bin";

/// The folder with the ledger state of a Mithril import, which the next start turns into a
/// ledger snapshot.
pub(crate) const MITHRIL_STATE: &str = "haskell-ledger";

/// What [`MITHRIL_STATE`] is called for a moment, to see whether it can be renamed.
pub(crate) const MITHRIL_STATE_TRIED: &str = "haskell-ledger.renaming";

/// What [`MITHRIL_STATE`] is called once it is imported, until it is deleted.
pub(crate) const MITHRIL_STATE_DONE: &str = "haskell-ledger.imported";

/// The file a ledger snapshot with this epoch and tip slot is written to.
pub(crate) fn ledger_snapshot_path(database_path: &Path, epoch: u64, slot: u64) -> PathBuf {
    database_path.join(format!("{FILE_PREFIX}{epoch}-slot{slot}.bin"))
}

/// A ledger snapshot file on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SnapshotFile {
    /// The tip slot its name carries; `None` for the legacy `epochN.bin` name.
    pub slot: Option<u64>,
    pub epoch: u64,
    pub path: PathBuf,
}

/// [`list_ledger_snapshots`] for the tests, where the folder can be read.
#[cfg(test)]
pub(crate) fn ledger_snapshot_files(database_path: &Path) -> Vec<SnapshotFile> {
    list_ledger_snapshots(database_path).expect("list the database folder")
}

/// Every `ledger-snapshot-epoch*.bin` file, newest tip slot first; legacy
/// names without a slot last. An error is a failed read of the folder: which
/// snapshots there are is unknown then.
pub(crate) fn list_ledger_snapshots(database_path: &Path) -> std::io::Result<Vec<SnapshotFile>> {
    #[cfg(test)]
    tests_failed_read::check(database_path)?;
    let entries = match std::fs::read_dir(database_path) {
        Ok(entries) => entries.collect::<std::io::Result<Vec<_>>>()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    let mut files: Vec<SnapshotFile> = entries
        .into_iter()
        .filter_map(|entry| {
            let name = entry.file_name();
            let rest = name
                .to_str()?
                .strip_prefix(FILE_PREFIX)?
                .strip_suffix(".bin")?
                .to_string();
            let mut parts = rest.splitn(2, "-slot");
            let epoch = parts.next()?.parse::<u64>().ok()?;
            let slot = match parts.next() {
                Some(s) => Some(s.parse::<u64>().ok()?),
                None => None,
            };
            Some(SnapshotFile {
                slot,
                epoch,
                path: entry.path(),
            })
        })
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse((f.slot.is_some(), f.slot, f.epoch)));
    Ok(files)
}

/// How final a snapshot's tip is on the selected chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Depth {
    /// At least k blocks below the selected tip: every rollback the
    /// protocol allows stays above it.
    KDeep,
    /// On the immutable chain, but fewer than k blocks below the selected
    /// tip (the VolatileDB holds less than k blocks). Rollbacks below the
    /// immutable tip are refused anyway, so it is a start point too.
    Immutable,
    /// On the volatile selected chain, within k blocks of its tip: a
    /// rollback target, never a start point.
    Shallow,
}

/// A ledger snapshot whose tip is on the selected chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub path: PathBuf,
    pub slot: u64,
    /// The selected chain's block at `slot`. The file's loaded tip must be
    /// exactly this point; check it with [`Candidate::matches`].
    pub hash: Hash32,
    pub depth: Depth,
    /// Listed without a UTxO store snapshot at its tip, because it says it
    /// carries its own UTxOs. Once loaded it must have them.
    pub must_carry_utxos: bool,
}

impl Candidate {
    /// Whether a loaded snapshot's tip is this candidate's point.
    pub(crate) fn matches(&self, tip: &dugite_primitives::block::Point) -> bool {
        tip.slot() == Some(SlotNo(self.slot)) && tip.hash() == Some(&self.hash)
    }
}

/// Whether a ledger snapshot needs the UTxO store snapshot saved at its tip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StorePairing {
    /// In-memory backend, or a store that is being rebuilt: only snapshots that
    /// carry their UTxOs are left then.
    NotNeeded,
    /// LSM backend: an LSM-mode ledger snapshot is usable only with the
    /// store snapshot saved at its tip, labelled with that exact tip.
    Required { store_dir: PathBuf },
}

impl StorePairing {
    /// The pairing rule for a database whose store is at `store_dir`. A store
    /// without any labelled snapshot (a first sync killed before the first one,
    /// or a store written before labels existed) pairs with nothing: what it
    /// holds cannot be placed on the chain, so the ledger is replayed, as
    /// cardano-node does when no snapshot can be used (`LedgerDB/API.hs`
    /// `initialize`, `tryNewestFirst`).
    pub(crate) fn for_backend(lsm: bool, store_dir: &Path) -> Self {
        if lsm {
            StorePairing::Required {
                store_dir: store_dir.to_path_buf(),
            }
        } else {
            StorePairing::NotNeeded
        }
    }
}

/// The tip hash a snapshot's `.meta.json` sidecar records, if any.
fn sidecar_tip_hash(meta: Option<&dugite_ledger::SnapshotMeta>) -> Option<Hash32> {
    Hash32::from_hex(meta?.tip_hash.as_deref()?).ok()
}

/// Whether the sidecar says the snapshot carries its own UTxO set.
fn holds_its_utxos(meta: Option<&dugite_ledger::SnapshotMeta>) -> bool {
    meta.is_some_and(|m| m.backend == dugite_ledger::SnapshotBackend::DugiteMem.as_tag())
}

/// Test seam: one read of a folder, or the link made at a path, fails. Thread-local; `Node::new` runs on the
/// calling thread.
#[cfg(test)]
pub(crate) mod tests_failed_read {
    use std::path::{Path, PathBuf};

    thread_local! {
        /// The folder, the OS error, and how many reads of it succeed before.
        static FAILS: std::cell::RefCell<Option<(PathBuf, i32, usize)>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(crate) fn arm(path: &Path, os_error: i32, after: usize) {
        FAILS.with(|f| *f.borrow_mut() = Some((path.to_path_buf(), os_error, after)));
    }

    /// Whether the failure was not met yet. Disarms it.
    pub(crate) fn disarm() -> bool {
        FAILS.with(|f| f.borrow_mut().take().is_some())
    }

    pub(crate) fn check(path: &Path) -> std::io::Result<()> {
        FAILS.with(|f| {
            let mut f = f.borrow_mut();
            match f.as_mut() {
                Some((armed, _, after)) if armed == path && *after > 0 => {
                    *after -= 1;
                    Ok(())
                }
                Some((armed, os_error, _)) if armed == path => {
                    let e = std::io::Error::from_raw_os_error(*os_error);
                    *f = None;
                    Err(e)
                }
                _ => Ok(()),
            }
        })
    }
}

/// Every ledger snapshot whose tip is on the ChainDB's selected chain,
/// newest first, with how deep it is.
///
/// The tip hash comes from the sidecar, then from the paired store
/// snapshot's label, and only then from `load` (a full load; pass one
/// that returns `None` where that is too costly). A file without a sidecar
/// of its own, whose hash is unknown, whose tip is not the selected chain's
/// block at its slot, or that
/// lacks its store snapshot under [`StorePairing::Required`] is left out.
pub(crate) fn candidates(
    database_path: &Path,
    chain_db: &dugite_storage::ChainDB,
    k: u64,
    pairing: &StorePairing,
    load: &mut dyn FnMut(&Path) -> Option<Loaded>,
) -> Vec<Candidate> {
    candidates_and_passed_over(database_path, chain_db, k, pairing, load, &mut Vec::new())
}

/// What loading a ledger snapshot file says about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Loaded {
    pub hash: Hash32,
    pub carries_utxos: bool,
}

/// A ledger snapshot the node does not start from, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PassedOver {
    pub path: PathBuf,
    pub slot: u64,
    pub reason: &'static str,
    /// The read that failed, when that is the reason. Whether the snapshot
    /// has its pair is then unknown: a start must not go on to an older one or
    /// to genesis, which would delete the pair with the store.
    pub unreadable: Option<UnreadableStoreSnapshot>,
    /// Something of it was read and is not what was written: see [`settle_damaged`].
    pub damage: Option<Damage>,
}

/// What of a ledger snapshot is damaged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Damage {
    /// The ledger state, or its sidecar: how it shows.
    Ledger(String),
    /// The metadata of the UTxO store snapshot saved with it.
    Store(UnreadableStoreSnapshot),
}

/// The reason of a snapshot without a sidecar. That is written last, so the save was not
/// finished.
pub(crate) const NO_SIDECAR: &str = "it has no `.meta.json` file, which is written last";

/// The reason of a [`Damage::Ledger`].
pub(crate) const DAMAGED: &str = "it is damaged";

/// Judge the damaged snapshots newer than the one the node starts from (`None`: from
/// genesis), newest first, as cardano-node does with each snapshot it tries before the
/// one it uses (ouroboros-consensus 5.5.0.0):
///
/// - One whose ledger state is damaged is deleted (`LedgerDB/API.hs` L636-639: "If we fail
///   to use this snapshot for any other reason, delete it and try an older one").
/// - One whose UTxO store snapshot is damaged ends the start, and stays
///   (`LedgerDB/V2/LSM.hs` L574-581: the exception of `openTableFromSnapshotWith` is not
///   one of the failures that `initialize` handles). But the state is decoded before
///   that (L567-569), so one whose state does not decode either is deleted.
///
/// cardano-node does not delete a snapshot whose name has a suffix
/// (`deleteSnapshotIfTemporary`). dugite has no such names: a file with one is not listed
/// ([`list_ledger_snapshots`]), so it is neither used nor deleted.
///
/// Whether any was deleted. With an error, which ends the start, none was.
pub(crate) fn settle_damaged(
    database_path: &Path,
    passed_over: &[PassedOver],
    start_slot: Option<u64>,
) -> Result<bool, UnreadableStoreSnapshot> {
    let mut newer: Vec<&PassedOver> = passed_over
        .iter()
        .filter(|p| start_slot.is_none_or(|start| p.slot > start))
        .collect();
    newer.sort_by_key(|p| std::cmp::Reverse(p.slot));
    let mut damaged = Vec::new();
    for p in newer {
        let what = match &p.damage {
            Some(Damage::Ledger(what)) => what.clone(),
            Some(Damage::Store(e)) => match dugite_ledger::LedgerState::why_undecodable(&p.path)? {
                Some(what) => format!("{what}; and its UTxO store snapshot: {e}"),
                None => return Err(e.clone()),
            },
            None => continue,
        };
        damaged.push((p, what));
    }
    for (p, what) in &damaged {
        warn!(
            snapshot = %p.path.display(),
            "This ledger snapshot is damaged, and is deleted: {what}"
        );
        delete_snapshot(database_path, &p.path, p.slot);
    }
    Ok(!damaged.is_empty())
}

/// Delete the ledger snapshot at `path`, `ledger-snapshot.bin` if that is the same file, and
/// the UTxO store snapshot saved with it. What cannot be deleted is logged, and is judged
/// again at the next start.
fn delete_snapshot(database_path: &Path, path: &Path, slot: u64) {
    let latest = database_path.join(LATEST_SNAPSHOT);
    // Or the next start would give it its name again.
    let is_latest = std::fs::metadata(&latest).is_ok_and(|meta| same_file(path, &latest, &meta));
    let mut files = vec![path];
    if is_latest {
        files.push(&latest);
    }
    for file in files {
        // The ledger file first: a sidecar without one is removed by the pruner.
        for part in [
            file.to_path_buf(),
            dugite_ledger::SnapshotMeta::sidecar_path(file),
        ] {
            if let Err(e) = remove_path_if_exists(&part) {
                warn!(path = %part.display(), "Failed to delete a damaged ledger snapshot: {e}");
                return;
            }
        }
    }
    let store = dugite_ledger::state::utxo_store_snapshot_name(slot);
    let store = database_path
        .join("utxo-store")
        .join("snapshots")
        .join(store);
    if let Err(e) = remove_path_if_exists(&store) {
        warn!(
            path = %store.display(),
            "Failed to delete the UTxO store snapshot of a damaged ledger snapshot: {e}"
        );
    }
}

/// The reason of a [`PassedOver`] snapshot that keeps its UTxOs in a store
/// that has no snapshot saved at its tip.
pub(crate) const NO_PAIR: &str = "it has no UTxO store snapshot saved at its tip";

/// The passed-over snapshots, newest first, each with its reason, as a sentence
/// for the warning of a start from genesis. Empty when there are none.
pub(crate) fn list_passed_over(passed_over: &[PassedOver]) -> String {
    if passed_over.is_empty() {
        return String::new();
    }
    let mut newest_first: Vec<&PassedOver> = passed_over.iter().collect();
    newest_first.sort_by_key(|p| std::cmp::Reverse(p.slot));
    let snapshots: Vec<String> = newest_first
        .iter()
        .map(|p| {
            format!(
                "{} ({})",
                p.path.file_name().unwrap_or_default().to_string_lossy(),
                p.reason
            )
        })
        .collect();
    format!(" Not used: {}.", snapshots.join("; "))
}

/// Why a candidate of this depth is not a start point; `None` when it is
/// one. `immutable_db_is_empty`: only a k-deep snapshot is one then.
pub(crate) fn not_a_start_point(depth: Depth, immutable_db_is_empty: bool) -> Option<&'static str> {
    match depth {
        Depth::Shallow => Some(
            "its tip is on the selected chain but fewer than k blocks below the selected tip: \
             a rollback target, not a start point",
        ),
        Depth::Immutable if immutable_db_is_empty => Some(
            "the ImmutableDB is empty, so only a snapshot k blocks below the selected tip is a \
             start point",
        ),
        Depth::KDeep | Depth::Immutable => None,
    }
}

/// The reason for a snapshot above the end of the chain the start goes on from.
pub(crate) const NEWER_THAN_THE_CHAIN: &str = "it is newer than the end of the selected chain";

/// The reason for a snapshot of a block that is stored and follows the end of the chain the
/// start goes on from: a Genesis start cut the selection there, the ledger refused a block
/// after it, or a node that cut its chain back was killed before the new blocks came.
pub(crate) const AFTER_THE_CHAIN: &str = "its block is stored after the end of the selected chain";

/// [`AFTER_THE_CHAIN`], when this start made the cut.
pub(crate) const ABOVE_THE_GENESIS_CUT: &str =
    "in Genesis mode a start goes on from at most k blocks past the immutable tip, and this \
     snapshot is above that. Nothing has to be done: the stored blocks up to it are applied \
     again";

/// This start cut the selected chain ([`dugite_storage::ChainDB::truncate_selection_to_depth`]):
/// that is why a snapshot is after its end.
pub(crate) fn name_the_genesis_cut(passed_over: &mut [PassedOver]) {
    for p in passed_over {
        if p.reason == AFTER_THE_CHAIN {
            p.reason = ABOVE_THE_GENESIS_CUT;
        }
    }
}

/// Whether `hash` is a stored block whose chain goes through the end of the selected chain.
fn follows_the_selected_chain(chain_db: &dugite_storage::ChainDB, hash: &Hash32) -> bool {
    let end = chain_db.get_tip().point;
    let mut at = *hash;
    while let Some((_, _, parent)) = chain_db.get_volatile_block_link(&at) {
        if end.hash() == Some(&parent) {
            return true;
        }
        at = parent;
    }
    false
}

/// Before a replay from genesis: say so if there is a snapshot that would do, were the
/// chain, whose last block is `end`, long enough. An imported ledger state can be newer
/// than the blocks that came with it, and only another import helps then.
pub(crate) fn warn_if_newer_than_the_chain(
    passed_over: &[PassedOver],
    end: &dugite_primitives::block::Point,
) {
    let newer = passed_over
        .iter()
        .filter(|p| p.reason == NEWER_THAN_THE_CHAIN);
    let Some(oldest) = newer.min_by_key(|p| p.slot) else {
        return;
    };
    let meta = dugite_ledger::SnapshotMeta::read_own(&oldest.path);
    warn!(
        snapshot = %oldest.path.display(),
        snapshot_slot = oldest.slot,
        snapshot_hash = %sidecar_tip_hash(meta.ok().flatten().as_ref())
            .map_or_else(|| "unknown".into(), |h| h.to_hex()),
        chain_end = %end,
        "The ledger snapshot is LATER than the last block of the chain this start goes on \
         from, so it cannot be used, and the ledger is replayed from genesis. On mainnet \
         that can take very long. If the snapshot came with a Mithril import, stop the node \
         and import a LATER Mithril snapshot instead. Not if this or an earlier start cut the \
         stored blocks because an endorser block is missing: no Mithril snapshot contains any, so \
         let the replay go on"
    );
}

/// Log, at info, every passed-over snapshot newer than the one the node
/// starts from, with the reason. Without it an operator cannot tell why an
/// older snapshot was restored. (A start from genesis: see
/// [`list_passed_over`].)
pub(crate) fn log_passed_over(passed_over: &[PassedOver], start_slot: u64) {
    for p in passed_over {
        if p.slot > start_slot {
            info!(
                snapshot = %p.path.display(),
                slot = p.slot,
                start_slot,
                reason = p.reason,
                "Ledger snapshot newer than the start point passed over",
            );
        }
    }
}

/// The slot of the block `hash` on the selected chain, if it is on it.
fn on_chain_at(
    database_path: &Path,
    chain_db: &dugite_storage::ChainDB,
    hash: &Hash32,
) -> Result<Option<SlotNo>, UnreadableStoreSnapshot> {
    use dugite_storage::{chain_db::ChainDBError, immutable_db::ImmutableDBError};
    let immutable = database_path.join("immutable");
    #[cfg(test)]
    tests_failed_read::check(&immutable)
        .map_err(|e| UnreadableStoreSnapshot::new(&immutable, &e))?;
    chain_db
        .canonical_point_slot(hash)
        .map_err(|e| UnreadableStoreSnapshot {
            path: immutable,
            out_of_file_handles: matches!(
                &e,
                ChainDBError::Immutable(ImmutableDBError::UnreadableChunk(f))
                    if f.out_of_file_descriptors()
            ),
            error: e.to_string(),
            damaged: false,
        })
}

/// How deep the block `hash` at `slot` is on the selected chain, or why a ledger there
/// cannot be placed on it. An error is a failed read.
pub(crate) fn place_on_chain(
    database_path: &Path,
    chain_db: &dugite_storage::ChainDB,
    k: u64,
    slot: u64,
    hash: &Hash32,
) -> Result<Result<Depth, &'static str>, UnreadableStoreSnapshot> {
    if on_chain_at(database_path, chain_db, hash)? != Some(SlotNo(slot)) {
        let end = chain_db.get_tip().point.slot().map_or(0, |s| s.0);
        return Ok(Err(if follows_the_selected_chain(chain_db, hash) {
            AFTER_THE_CHAIN
        } else if slot > end {
            NEWER_THAN_THE_CHAIN
        } else {
            "its tip is not on the selected chain"
        }));
    }
    let tip_block_no = chain_db.get_tip().block_number.0;
    let immutable_tip_block_no = chain_db.get_immutable_tip().block_number.0;
    let has_immutable = chain_db.get_immutable_tip_point().is_some();
    Ok(Ok(match chain_db.get_volatile_block_meta(hash) {
        Some((_, block_no)) if tip_block_no.saturating_sub(block_no.0) >= k => Depth::KDeep,
        Some(_) => Depth::Shallow,
        // On the immutable chain, at or below its tip.
        None if has_immutable && tip_block_no.saturating_sub(immutable_tip_block_no) >= k => {
            Depth::KDeep
        }
        None => Depth::Immutable,
    }))
}

/// [`candidates`], also recording in `passed_over` every snapshot file left
/// out, and why.
pub(crate) fn candidates_and_passed_over(
    database_path: &Path,
    chain_db: &dugite_storage::ChainDB,
    k: u64,
    pairing: &StorePairing,
    load: &mut dyn FnMut(&Path) -> Option<Loaded>,
    passed_over: &mut Vec<PassedOver>,
) -> Vec<Candidate> {
    let mut out = Vec::new();
    let files = match list_ledger_snapshots(database_path) {
        Ok(files) => files,
        Err(e) => {
            passed_over.push(PassedOver {
                path: database_path.to_path_buf(),
                slot: 0,
                reason: "the database folder cannot be read",
                unreadable: Some(UnreadableStoreSnapshot::new(database_path, &e)),
                damage: None,
            });
            return out;
        }
    };
    for file in files {
        let Some(slot) = file.slot else { continue };
        let not_whole = |reason: &'static str, damage: Option<Damage>| PassedOver {
            path: file.path.clone(),
            slot,
            reason,
            unreadable: None,
            damage,
        };
        let meta = match dugite_ledger::SnapshotMeta::examine(&file.path) {
            Ok(Sidecar::Own(meta)) => Some(meta),
            // An Origin snapshot: starting from genesis is the same thing.
            Ok(_) if slot == 0 => continue,
            Ok(Sidecar::Missing) => {
                passed_over.push(not_whole(NO_SIDECAR, None));
                continue;
            }
            Ok(Sidecar::OtherVersion) => {
                passed_over.push(not_whole("it has the format of another version", None));
                continue;
            }
            Ok(Sidecar::Damaged(what)) => {
                passed_over.push(not_whole(DAMAGED, Some(Damage::Ledger(what))));
                continue;
            }
            // cardano-node opens the tables before it compares the checksum
            // (ouroboros-consensus 5.5.0.0 `LedgerDB/V2/LSM.hs` L574-588), so damaged
            // ones decide.
            Ok(Sidecar::Foreign(what)) => {
                let store = match pairing {
                    StorePairing::Required { store_dir } => {
                        dugite_ledger::state::utxo_store_snapshot_tip(store_dir, slot).err()
                    }
                    StorePairing::NotNeeded => None,
                };
                passed_over.push(match store {
                    None => not_whole(DAMAGED, Some(Damage::Ledger(what))),
                    Some(e) if e.damaged => not_whole(DAMAGED, Some(Damage::Store(e))),
                    Some(e) => PassedOver {
                        path: file.path.clone(),
                        slot,
                        reason: "its UTxO store snapshot cannot be read",
                        unreadable: Some(e),
                        damage: None,
                    },
                });
                continue;
            }
            Err(e) => {
                warn!(snapshot = %file.path.display(), "Ledger snapshot passed over: {e}");
                passed_over.push(PassedOver {
                    path: file.path.clone(),
                    slot,
                    reason: "its sidecar cannot be read",
                    unreadable: Some(e),
                    damage: None,
                });
                continue;
            }
        };
        let sidecar_hash = sidecar_tip_hash(meta.as_ref());
        if slot == 0 && sidecar_hash.is_none() {
            // An Origin snapshot: starting from genesis is the same thing.
            continue;
        }
        let mut store_damage = None;
        let store_tip = match pairing {
            StorePairing::Required { store_dir } => {
                match dugite_ledger::state::utxo_store_snapshot_tip(store_dir, slot) {
                    Ok(tip) => tip.map(|(_, h)| h),
                    // One that holds its UTxOs itself has no use for it.
                    Err(e) if e.damaged && holds_its_utxos(meta.as_ref()) => None,
                    Err(e) if e.damaged => {
                        warn!(snapshot = %file.path.display(), "Its UTxO store snapshot is damaged: {e}");
                        store_damage = Some(e);
                        None
                    }
                    // Whatever its sidecar says: that can be wrong, and then the
                    // store would be wiped with the pair in it.
                    Err(e) => {
                        warn!(snapshot = %file.path.display(), "Ledger snapshot passed over: {e}");
                        passed_over.push(PassedOver {
                            path: file.path.clone(),
                            slot,
                            reason: "its UTxO store snapshot cannot be read",
                            unreadable: Some(e),
                            damage: None,
                        });
                        continue;
                    }
                }
            }
            StorePairing::NotNeeded => None,
        };
        let mut pass = |path: &Path, slot: u64, reason: &'static str| {
            passed_over.push(PassedOver {
                path: path.to_path_buf(),
                slot,
                reason,
                unreadable: None,
                damage: None,
            });
        };
        let mut loaded = None;
        let Some(hash) = sidecar_hash.or(store_tip).or_else(|| {
            loaded = load(&file.path);
            loaded.map(|l| l.hash)
        }) else {
            debug!(snapshot = %file.path.display(), "ledger snapshot tip unknown; not a candidate");
            pass(&file.path, slot, "its tip hash is unknown");
            continue;
        };
        let unpaired = matches!(pairing, StorePairing::Required { .. }) && store_tip != Some(hash);
        // A file without a sidecar was loaded for its hash: its content says.
        if unpaired
            && store_damage.is_none()
            && !holds_its_utxos(meta.as_ref())
            && !loaded.is_some_and(|l: Loaded| l.carries_utxos)
        {
            debug!(
                snapshot = %file.path.display(),
                "ledger snapshot has no UTxO store snapshot saved at its tip; not a candidate"
            );
            pass(&file.path, slot, NO_PAIR);
            continue;
        }
        let depth = match place_on_chain(database_path, chain_db, k, slot, &hash) {
            Ok(Ok(depth)) => depth,
            Ok(Err(reason)) => {
                debug!(
                    snapshot = %file.path.display(),
                    "ledger snapshot tip is not on the selected chain"
                );
                pass(&file.path, slot, reason);
                continue;
            }
            // Every snapshot at or below the immutable tip is looked up there.
            // The ChainDB has noted the failure: the next start checks the chunks.
            Err(e) => {
                warn!(snapshot = %file.path.display(), "Ledger snapshot passed over: {e}");
                passed_over.push(PassedOver {
                    path: file.path.clone(),
                    slot,
                    reason: "whether its tip is on the selected chain cannot be read",
                    unreadable: Some(e),
                    damage: None,
                });
                continue;
            }
        };
        if let Some(e) = store_damage {
            // Not one that this start would try: only the rollback target is lost.
            let tried = depth != Depth::Shallow;
            passed_over.push(PassedOver {
                path: file.path,
                slot,
                reason: "its UTxO store snapshot is damaged",
                unreadable: None,
                damage: tried.then_some(Damage::Store(e)),
            });
            continue;
        }
        out.push(Candidate {
            path: file.path,
            slot,
            hash,
            depth,
            must_carry_utxos: unpaired,
        });
    }
    out
}

/// The start points among `candidates`, in the order to try them: the
/// k-deep ones newest first, then the ones on the immutable chain newest
/// first. With none, the node starts from genesis.
pub(crate) fn start_points(candidates: &[Candidate]) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = candidates
        .iter()
        .filter(|c| c.depth == Depth::KDeep)
        .cloned()
        .collect();
    out.extend(
        candidates
            .iter()
            .filter(|c| c.depth == Depth::Immutable)
            .cloned(),
    );
    out
}

/// What the pruner keeps, besides the newest `--snapshot-max-retained`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Keep {
    /// The slot of the start point the next restart would use: it and everything
    /// newer stay.
    pub floor: u64,
    /// The slots of the snapshots kept for a start that cannot use that one: the
    /// newest one at or below each of two points, and the oldest one above it.
    ///
    /// - The ImmutableDB tip, for a chain switch at the start. Every stored chain
    ///   connects at or above that tip, so the newest one at or below it is below any
    ///   branch point, as in cardano-node, whose ledger never starts above the
    ///   immutable tip (`snapshotTooRecent`, ouroboros-consensus 5.5.0.0
    ///   `LedgerDB/API.hs`).
    /// - One chunk below it, for a start that cuts the last chunk at damage. Without
    ///   it the ledger would be replayed from genesis. cardano-node keeps no snapshot
    ///   for that, but the older of its two is about a day back
    ///   (`LedgerDB/Snapshots.hs` L645-647).
    ///
    /// The oldest one above takes the place of the other once the point has passed it.
    /// Without it every snapshot would be pruned before a point, which trails the
    /// start point, reached it, and the older one would stay where it is for good.
    pub older: Vec<u64>,
}

impl Keep {
    fn keeps(&self, slot: u64) -> bool {
        slot >= self.floor || self.older.contains(&slot)
    }
}

/// `None` without a start point: nothing may be pruned then. `points` are the slots of
/// [`Keep::older`].
pub(crate) fn keep(candidates: &[Candidate], points: &[u64]) -> Option<Keep> {
    let floor = start_points(candidates).first()?.slot;
    let slots = || candidates.iter().map(|c| c.slot);
    let mut older = Vec::new();
    for point in points {
        older.extend(slots().filter(|slot| slot <= point).max());
        older.extend(slots().filter(|slot| slot > point).min());
    }
    Some(Keep { floor, older })
}

/// The points of [`Keep::older`] for this ImmutableDB tip and `chunk` slots a chunk.
fn points(immutable_tip: Option<SlotNo>, chunk: u64) -> Vec<u64> {
    let tip = immutable_tip.map(|tip| tip.0);
    tip.into_iter()
        .chain(tip.and_then(|tip| tip.checked_sub(chunk)))
        .collect()
}

/// [`keep`] for the database as it is now, without loading any snapshot (a file
/// whose tip hash is unknown is ignored).
pub(crate) fn current_keep(
    database_path: &Path,
    chain_db: &dugite_storage::ChainDB,
    k: u64,
    lsm: bool,
) -> Option<Keep> {
    let pairing = StorePairing::for_backend(lsm, &database_path.join("utxo-store"));
    let candidates = candidates(database_path, chain_db, k, &pairing, &mut |_| None);
    let immutable_tip = chain_db.get_immutable_tip_point().and_then(|p| p.slot());
    keep(
        &candidates,
        &points(immutable_tip, chain_db.immutable_chunk_slots()),
    )
}

/// Remove the ledger snapshots, and the UTxO store snapshots, that `keep` does not
/// name (see [`Keep`]), except the `keep_newest` newest ledger snapshots and
/// their store snapshots. Nothing is removed without a start point: until a
/// snapshot is final enough to start from, every newer one may become it.
///
/// `keep_newest` is therefore a minimum, not a cap: every snapshot at or
/// above the start point is kept too. A snapshot becomes the start point once it is
/// k blocks deep. Keeping only the newest N would delete one before that if N others
/// were taken in the meantime, and the start point would never advance.
///
/// The periodic snapshots are 40k slots apart, and k blocks take about 20k slots at
/// nominal density (f = 1/20). So there is at most one of them above the start point,
/// which is between k blocks and k blocks and one interval (and its delay) old, as in
/// cardano-node. Up to four older ones are kept ([`Keep::older`]), each with its
/// UTxO store snapshot. Restarts, epoch boundaries off the interval, shutdown
/// snapshots, and a chain below nominal density add to it; k + 1 is the only hard
/// bound.
///
/// Each ledger file goes before its store snapshot, so a crash part-way
/// leaves at most a store snapshot without its ledger file, which is not a
/// start point and is removed by the next prune. `ledger-snapshot.bin`
/// links to the newest file and is never removed.
pub(crate) fn prune_snapshots(database_path: &Path, keep: Option<&Keep>, keep_newest: usize) {
    let Some(keep) = keep else {
        return;
    };
    // With an empty list instead, the store snapshots of the newest ledger
    // snapshots would be deleted.
    let files = match list_ledger_snapshots(database_path) {
        Ok(files) => files,
        Err(e) => {
            warn!(path = %database_path.display(), "Old snapshots are not pruned: {e}");
            return;
        }
    };
    let mut kept_slots: Vec<u64> = Vec::new();
    for (i, file) in files.into_iter().enumerate() {
        if i < keep_newest || file.slot.is_some_and(|s| keep.keeps(s)) {
            kept_slots.extend(file.slot);
            continue;
        }
        #[cfg(test)]
        {
            if tests_killed_prune::now() {
                return;
            }
        }
        match std::fs::remove_file(&file.path) {
            Ok(()) => debug!(snapshot = %file.path.display(), "Pruned old ledger snapshot"),
            Err(e) => {
                warn!(snapshot = %file.path.display(), "Failed to remove old snapshot: {e}");
                continue;
            }
        }
        let meta = dugite_ledger::SnapshotMeta::sidecar_path(&file.path);
        #[cfg(test)]
        {
            if tests_killed_prune::now() {
                return;
            }
        }
        match std::fs::remove_file(&meta) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!(sidecar = %meta.display(), "Failed to remove snapshot sidecar: {e}"),
        }
    }
    remove_sidecars_without_a_snapshot(database_path);
    let store_dir = database_path.join("utxo-store");
    let snapshots_dir = store_dir.join("snapshots");
    for entry in std::fs::read_dir(&snapshots_dir)
        .into_iter()
        .flatten()
        .flatten()
    {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let base = name
            .strip_suffix(dugite_ledger::state::UTXO_SNAPSHOT_REPLACED_SUFFIX)
            .or_else(|| name.strip_suffix(dugite_ledger::state::UTXO_SNAPSHOT_STAGING_SUFFIX))
            .unwrap_or(&name);
        let stale = match dugite_ledger::state::parse_utxo_store_snapshot_name(base) {
            Some(slot) => !keep.keeps(slot) && !kept_slots.contains(&slot),
            // The fixed-name snapshots of an earlier build: a start point
            // with its own store snapshot exists now, so they pair with
            // nothing anyone will use.
            None => {
                base == dugite_ledger::state::LEGACY_UTXO_SNAPSHOT
                    || base == dugite_ledger::state::LEGACY_UTXO_SNAPSHOT_PREV
            }
        };
        if !stale {
            continue;
        }
        #[cfg(test)]
        {
            if tests_killed_prune::in_folder(&entry.path()) {
                return;
            }
        }
        match std::fs::remove_dir_all(entry.path()) {
            Ok(()) => debug!(snapshot = %name, "Pruned old UTxO store snapshot"),
            Err(e) => warn!(snapshot = %name, "Failed to remove old UTxO store snapshot: {e}"),
        }
    }
}

/// Remove the sidecars a prune left that ended between a ledger file and its sidecar.
/// A save writes the file first, so one without its file is never about to get it.
fn remove_sidecars_without_a_snapshot(database_path: &Path) {
    let entries = match std::fs::read_dir(database_path) {
        Ok(entries) => entries,
        Err(e) => {
            warn!(path = %database_path.display(), "Old sidecars are not pruned: {e}");
            return;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(file) = name
            .to_str()
            .filter(|name| name.starts_with(FILE_PREFIX) && name.ends_with(".bin.meta.json"))
            .and_then(|name| name.strip_suffix(".meta.json"))
        else {
            continue;
        };
        let file = database_path.join(file);
        // Whether the file is there may be unknown: then its sidecar stays.
        if !matches!(file.try_exists(), Ok(false)) {
            continue;
        }
        #[cfg(test)]
        {
            if tests_killed_prune::now() {
                return;
            }
        }
        if let Err(e) = dugite_ledger::SnapshotMeta::remove(&file) {
            warn!(snapshot = %file.display(), "Failed to remove a sidecar without its snapshot: {e}");
        }
    }
}

/// Ends [`prune_snapshots`] before one of its removals, as a kill does. Per thread.
#[cfg(test)]
pub(crate) mod tests_killed_prune {
    use std::path::Path;

    #[derive(Clone, Copy)]
    struct Kill {
        /// The removals that are still made.
        left: usize,
        /// Each file of a folder is a removal of its own, and then the folder.
        in_folders: bool,
        met: bool,
    }

    thread_local! {
        static KILL: std::cell::Cell<Option<Kill>> = const { std::cell::Cell::new(None) };
    }

    pub(crate) fn arm(left: usize, in_folders: bool) {
        KILL.set(Some(Kill {
            left,
            in_folders,
            met: false,
        }));
    }

    /// Whether the kill was met. Disarms it.
    pub(crate) fn disarm() -> bool {
        KILL.take().is_some_and(|kill| kill.met)
    }

    pub(super) fn now() -> bool {
        let Some(mut kill) = KILL.get() else {
            return false;
        };
        match kill.left.checked_sub(1) {
            Some(left) => kill.left = left,
            None => kill.met = true,
        }
        KILL.set(Some(kill));
        kill.met
    }

    /// `remove_dir_all` of `folder` begins: it empties it file by file.
    pub(super) fn in_folder(folder: &Path) -> bool {
        if KILL.get().is_some_and(|kill| kill.in_folders) {
            for file in std::fs::read_dir(folder).expect("read").flatten() {
                assert!(file.file_type().expect("type").is_file(), "a flat folder");
                if now() {
                    return true;
                }
                std::fs::remove_file(file.path()).expect("remove");
            }
        }
        now()
    }
}

/// Why [`adopt_standalone_latest`] failed.
#[derive(Debug)]
pub(crate) enum AdoptFailure {
    Unreadable(UnreadableStoreSnapshot),
    /// The snapshot `latest` could not be linked to the name `named`.
    NotNamed {
        latest: PathBuf,
        named: PathBuf,
        error: std::io::Error,
    },
    /// The snapshot `named` has no sidecar, and it could not be given one.
    NoSidecar {
        named: PathBuf,
        error: std::io::Error,
    },
}

impl From<UnreadableStoreSnapshot> for AdoptFailure {
    fn from(e: UnreadableStoreSnapshot) -> Self {
        Self::Unreadable(e)
    }
}

/// Give a `ledger-snapshot.bin` that links to no `ledger-snapshot-epoch*`
/// file (one written by `mithril-import`, `snapshot-convert` or an earlier
/// build) the epoch file name of its tip, so it is a candidate and the
/// pruner sees it. Reads the tip from the sidecar, or by loading the file
/// when there is none of its own. A failure is an error: without its name the snapshot is
/// no candidate, and the start would begin at genesis.
///
/// The named file gets its sidecar first, as one without is passed over. So does a named
/// file that holds the same state and has none: `ledger-snapshot.bin` is made only of a
/// snapshot that was saved to the end.
///
/// Returns whether the file was set aside: its load does that with a snapshot of
/// another version.
pub(crate) fn adopt_standalone_latest(database_path: &Path) -> Result<bool, AdoptFailure> {
    let latest = database_path.join(LATEST_SNAPSHOT);
    let latest_meta = match std::fs::metadata(&latest) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(UnreadableStoreSnapshot::new(&latest, &e).into()),
    };
    let has_sidecar = |named: &Path| {
        let sidecar = dugite_ledger::SnapshotMeta::sidecar_path(named);
        sidecar
            .try_exists()
            .map_err(|e| UnreadableStoreSnapshot::new(&sidecar, &e))
    };
    let twin = list_ledger_snapshots(database_path)
        .map_err(|e| UnreadableStoreSnapshot::new(database_path, &e))?
        .into_iter()
        .map(|f| f.path)
        .find(|path| same_file(path, &latest, &latest_meta));
    if let Some(twin) = &twin {
        // Of another version it is dealt with as every named one.
        if has_sidecar(twin)? || !dugite_ledger::LedgerState::has_loadable_format(twin)? {
            return Ok(false);
        }
    }
    let meta = match dugite_ledger::SnapshotMeta::read_own(&latest)? {
        Some(own) => own,
        None => match dugite_ledger::LedgerState::load_snapshot(&latest) {
            Ok(state) => dugite_ledger::SnapshotMeta::of_loaded(&latest, &state)?,
            Err(dugite_ledger::state::LedgerError::UnreadableSnapshot(e)) => return Err(e.into()),
            Err(e) => {
                warn!(snapshot = %latest.display(), "Cannot use the ledger snapshot: {e}");
                return Ok(!latest.exists());
            }
        },
    };
    let named = twin.unwrap_or_else(|| ledger_snapshot_path(database_path, meta.epoch, meta.slot));
    if named.exists() {
        // The same file, a copy of the database (a copy breaks hard links), or a latest
        // file rewritten at the same tip. The named file is a candidate in
        // its own right; the latest file is only its convenience alias.
        if !has_sidecar(&named)? && meta.describes(&named)? {
            if let Err(error) = meta.write_atomic(&named) {
                return Err(AdoptFailure::NoSidecar { named, error });
            }
            info!(snapshot = %named.display(), "Wrote the missing sidecar of a ledger snapshot");
        }
        return Ok(false);
    }
    let link = || {
        #[cfg(test)]
        tests_failed_read::check(&named)?;
        // In place of one that a pruned file has left. It is on the disk before the name
        // is, so the name is never there without it.
        meta.write_atomic(&named)?;
        std::fs::hard_link(&latest, &named)?;
        dugite_lsm::fsync::sync_dir(database_path)
    };
    if let Err(error) = link() {
        return Err(AdoptFailure::NotNamed {
            latest,
            named,
            error,
        });
    }
    info!(snapshot = %named.display(), "Named ledger-snapshot.bin by its tip");
    Ok(false)
}

#[cfg(unix)]
pub(crate) fn same_file(a: &Path, _b: &Path, b_meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(a).is_ok_and(|m| m.dev() == b_meta.dev() && m.ino() == b_meta.ino())
}

#[cfg(not(unix))]
pub(crate) fn same_file(a: &Path, b: &Path, _b_meta: &std::fs::Metadata) -> bool {
    std::fs::read(a).ok() == std::fs::read(b).ok()
}

/// The slot of the newest ledger snapshot in the folder that this version can load, and its
/// file. Also one that is only `ledger-snapshot.bin` so far (see [`adopt_standalone_latest`]).
/// One in the format of another version is no progress of this node: it starts from none.
pub(crate) fn newest_ledger_snapshot(
    database_path: &Path,
) -> Result<Option<(u64, PathBuf)>, UnreadableStoreSnapshot> {
    use dugite_ledger::LedgerState;
    let mut named = None;
    // The newest first, and those without a slot last.
    for file in list_ledger_snapshots(database_path)
        .map_err(|e| UnreadableStoreSnapshot::new(database_path, &e))?
    {
        let Some(slot) = file.slot else { break };
        if LedgerState::has_loadable_format(&file.path)? {
            named = Some((slot, file.path));
            break;
        }
    }
    let latest = database_path.join(LATEST_SNAPSHOT);
    if !latest
        .try_exists()
        .map_err(|e| UnreadableStoreSnapshot::new(&latest, &e))?
        || !LedgerState::has_loadable_format(&latest)?
    {
        return Ok(named);
    }
    let latest = match dugite_ledger::SnapshotMeta::read_own(&latest)? {
        Some(meta) => Some((meta.slot, latest)),
        // Which one it is takes a load, and beside others it is a link to the newest.
        None if named.is_some() => None,
        None => match LedgerState::load_snapshot(&latest) {
            Ok(state) => state.tip.point.slot().map(|slot| (slot.0, latest)),
            Err(dugite_ledger::state::LedgerError::UnreadableSnapshot(e)) => return Err(e),
            Err(_) => None,
        },
    };
    Ok(named
        .into_iter()
        .chain(latest)
        .max_by_key(|(slot, _)| *slot))
}

/// Rename a folder in the database folder, durably.
fn rename_folder(database_path: &Path, from: &str, to: &str) -> std::io::Result<()> {
    let (from, to) = (database_path.join(from), database_path.join(to));
    let (old, new) = (from.display(), to.display());
    let rename = || {
        #[cfg(test)]
        tests_failed_read::check(&to)?;
        std::fs::rename(&from, &to)
    };
    rename()
        .map_err(|e| std::io::Error::new(e.kind(), format!("cannot rename {old} to {new}: {e}")))?;
    dugite_lsm::fsync::sync_dir(database_path).map_err(|e| {
        let what = format!("{old} is renamed to {new}, but the disk did not confirm it: {e}");
        std::io::Error::new(e.kind(), what)
    })
}

/// Before anything looks for [`MITHRIL_STATE`]: give it back its name if a start was killed
/// in [`try_to_rename_mithril_state`], and delete one that is imported.
pub(crate) fn tidy_mithril_state(database_path: &Path) -> std::io::Result<()> {
    let done = database_path.join(MITHRIL_STATE_DONE);
    if let Err(e) = remove_path_if_exists(&done) {
        warn!(
            path = %done.display(),
            "Failed to delete the imported Mithril ledger state, which is not needed any more: \
             {e}. The next start tries again"
        );
    }
    if database_path.join(MITHRIL_STATE_TRIED).try_exists()?
        && !database_path.join(MITHRIL_STATE).try_exists()?
    {
        rename_folder(database_path, MITHRIL_STATE_TRIED, MITHRIL_STATE)?;
    }
    Ok(())
}

/// Whether [`finish_mithril_state`] will be able to rename the folder, found out by renaming
/// it and back: permissions alone do not tell (a mount point, for one, cannot be renamed).
pub(crate) fn try_to_rename_mithril_state(database_path: &Path) -> std::io::Result<()> {
    let done = database_path.join(MITHRIL_STATE_DONE);
    if done.try_exists()? {
        return Err(std::io::Error::other(format!(
            "{} is in the way and cannot be deleted",
            done.display()
        )));
    }
    rename_folder(database_path, MITHRIL_STATE, MITHRIL_STATE_TRIED)?;
    rename_folder(database_path, MITHRIL_STATE_TRIED, MITHRIL_STATE)
}

/// [`MITHRIL_STATE`] is imported: no later start may import it again. It is renamed, which
/// is one step, and then deleted. That it cannot be deleted is no error. After one the folder
/// may be gone all the same: the rename came first.
pub(crate) fn finish_mithril_state(database_path: &Path) -> std::io::Result<()> {
    rename_folder(database_path, MITHRIL_STATE, MITHRIL_STATE_DONE)?;
    tidy_mithril_state(database_path)
}

/// What a stale UTxO store is renamed to while it is deleted.
pub(crate) const WIPE_TOMBSTONE: &str = "utxo-store.wiping";

/// Delete a UTxO store so that no start can see half of one (#1285).
///
/// `remove_dir_all` removes the store's files one by one. A crash part-way
/// leaves a store with its labelled snapshots gone and its schema marker and
/// runs still there, which the next start reads as a store written before
/// snapshots carried labels and then uses as it is. So the store is renamed
/// to [`WIPE_TOMBSTONE`] first (one atomic step; the parent is synced so the
/// rename is durable) and only then deleted; a tombstone left by a crash is
/// deleted at the next start by [`remove_wipe_leftovers`].
///
/// A store that cannot be renamed because it is a mount point (`EBUSY`) or on
/// another device (`EXDEV`) is emptied in place instead, its labelled
/// snapshots last. Anything else that stops the store from being gone is an
/// error: the caller must not go on with the stale one.
pub(crate) fn wipe_utxo_store(store: &Path) -> Result<(), WipeError> {
    // Taken here, immediately before the rename, and held until the store is
    // gone, not only checked at start-up: the ledger snapshot loads between
    // the two take minutes, and a tool that takes the store in that time must
    // not have it moved or emptied from under it. Anything but a free store
    // fails closed.
    let _held = dugite_ledger::utxo_store::UtxoStore::hold_lock(store).map_err(WipeError::Lock)?;
    wipe_utxo_store_with(store, |from, to| std::fs::rename(from, to)).map_err(WipeError::Io)
}

/// Why [`wipe_utxo_store`] did not wipe.
#[derive(Debug)]
pub(crate) enum WipeError {
    /// Another process holds the store, or whether it does cannot be told.
    /// Nothing was moved or deleted.
    Lock(dugite_ledger::utxo_store::UtxoStoreError),
    Io(std::io::Error),
}

impl std::fmt::Display for WipeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WipeError::Lock(e) => write!(f, "{e}"),
            WipeError::Io(e) => write!(f, "{e}"),
        }
    }
}

fn wipe_utxo_store_with(
    store: &Path,
    rename: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::io::ErrorKind;
    let parent = store.parent().unwrap_or(Path::new("."));
    let tombstone = parent.join(WIPE_TOMBSTONE);
    // A leftover tombstone that cannot be deleted blocks the rename; say which
    // path it is, since it is not the store the operator was told about.
    remove_path_if_exists(&tombstone).map_err(|e| {
        std::io::Error::new(
            e.kind(),
            format!(
                "cannot delete the leftover tombstone {}: {e}",
                tombstone.display()
            ),
        )
    })?;
    match rename(store, &tombstone) {
        Ok(()) => {
            dugite_lsm::fsync::sync_dir(parent)?;
            if let Err(e) = remove_path_if_exists(&tombstone) {
                // The store is gone under its own name; this only leaks disk
                // until the next start deletes the tombstone.
                warn!(path = %tombstone.display(), "Failed to delete the wiped UTxO store: {e}");
            }
            Ok(())
        }
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::ResourceBusy | ErrorKind::CrossesDevices
            ) =>
        {
            empty_dir(store)
        }
        Err(e) => Err(e),
    }
}

/// Delete a tombstone a crashed wipe left in `database_path`.
pub(crate) fn remove_wipe_leftovers(database_path: &Path) {
    let tombstone = database_path.join(WIPE_TOMBSTONE);
    if let Err(e) = remove_path_if_exists(&tombstone) {
        warn!(path = %tombstone.display(), "Failed to delete a wiped UTxO store's leftovers: {e}");
    }
}

fn remove_path_if_exists(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Empty `dir` and keep it, in the order a crash part-way must survive: the
/// schema marker first, the `snapshots` directory last.
///
/// Without the marker a store that still has files reads as a store written
/// before the marker existed, which the next start wipes, so a half-emptied
/// store is never taken for a current one. The labelled snapshots go last so
/// that, whatever else is gone, the store still looks like one with labelled
/// snapshots (see [`StorePairing`]) until they are.
fn empty_dir(dir: &Path) -> std::io::Result<()> {
    empty_dir_with(dir, remove_path_if_exists)
}

fn empty_dir_with(
    dir: &Path,
    mut remove: impl FnMut(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| {
        let name = e.file_name();
        if name == dugite_ledger::utxo_store::SCHEMA_FILE {
            0
        } else if name == "snapshots" {
            2
        } else {
            1
        }
    });
    for entry in entries {
        remove(&entry.path())?;
    }
    Ok(())
}

#[cfg(test)]
mod wipe_tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    fn populated_store(dir: &Path) -> PathBuf {
        let store = dir.join("utxo-store");
        std::fs::create_dir_all(store.join("snapshots/utxo-1")).unwrap();
        std::fs::create_dir_all(store.join("runs")).unwrap();
        std::fs::write(store.join("schema"), b"v").unwrap();
        std::fs::write(store.join("runs/0"), b"run").unwrap();
        std::fs::write(store.join("snapshots/utxo-1/label"), b"l").unwrap();
        store
    }

    #[test]
    fn a_wipe_leaves_neither_the_store_nor_a_tombstone() {
        let dir = tempfile::tempdir().unwrap();
        let store = populated_store(dir.path());
        wipe_utxo_store(&store).unwrap();
        assert!(!store.exists());
        assert!(!dir.path().join(WIPE_TOMBSTONE).exists());
    }

    /// A crash after the rename leaves a half-deleted tombstone and no store
    /// under its own name; the next start deletes it.
    #[test]
    fn a_half_deleted_tombstone_is_removed_at_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let tomb = dir.path().join(WIPE_TOMBSTONE);
        std::fs::create_dir_all(tomb.join("runs")).unwrap();
        std::fs::write(tomb.join("schema"), b"v").unwrap();
        remove_wipe_leftovers(dir.path());
        assert!(!tomb.exists());
        // And a wipe over a leftover tombstone is not blocked by it.
        let store = populated_store(dir.path());
        std::fs::create_dir_all(&tomb).unwrap();
        std::fs::write(tomb.join("old"), b"x").unwrap();
        wipe_utxo_store(&store).unwrap();
        assert!(!store.exists() && !tomb.exists());
    }

    /// A mount point cannot be renamed (`EBUSY`): it is emptied in place.
    #[test]
    fn a_store_that_cannot_be_renamed_is_emptied_in_place() {
        for kind in [ErrorKind::ResourceBusy, ErrorKind::CrossesDevices] {
            let dir = tempfile::tempdir().unwrap();
            let store = populated_store(dir.path());
            wipe_utxo_store_with(&store, |_, _| Err(Error::from(kind))).unwrap();
            assert!(store.is_dir(), "the mount point itself stays");
            assert_eq!(std::fs::read_dir(&store).unwrap().count(), 0, "{kind:?}");
        }
    }

    /// The store is moved aside BEFORE any of it is deleted: at the moment of
    /// the rename every file is still there, so no crash can leave the store
    /// under its own name with part of it gone.
    #[test]
    fn the_store_is_renamed_before_anything_in_it_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let store = populated_store(dir.path());
        let seen = std::cell::RefCell::new(Vec::new());
        wipe_utxo_store_with(&store, |from, to| {
            for rel in ["schema", "runs/0", "snapshots/utxo-1/label"] {
                seen.borrow_mut().push((rel, from.join(rel).exists()));
            }
            std::fs::rename(from, to)
        })
        .unwrap();
        let seen = seen.into_inner();
        assert_eq!(seen.len(), 3, "the rename ran");
        assert!(
            seen.iter().all(|(_, there)| *there),
            "every file was still in the store when it was renamed: {seen:?}"
        );
        assert!(!store.exists());
    }

    /// A deletion that fails AFTER the rename leaves no store under its own
    /// name: the leftover is a tombstone the next start deletes.
    #[cfg(unix)]
    #[test]
    fn a_deletion_that_fails_after_the_rename_leaves_no_store() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = populated_store(dir.path());
        let locked = store.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("f"), b"x").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::write(locked.join("probe"), b"x").is_ok() {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(
                std::env::var_os("CI").is_none(),
                "CI must not run this test as root: it would check nothing"
            );
            eprintln!("skipped: running as a user that ignores directory permissions");
            return;
        }
        let r = wipe_utxo_store(&store);
        let tomb = dir.path().join(WIPE_TOMBSTONE);
        let still_there = tomb.join("locked").exists();
        std::fs::set_permissions(tomb.join("locked"), std::fs::Permissions::from_mode(0o755)).ok();
        assert!(r.is_ok(), "the store is gone under its own name: {r:?}");
        assert!(!store.exists(), "no store under its own name");
        assert!(still_there, "control: the deletion really failed");
        remove_wipe_leftovers(dir.path());
        assert!(!tomb.exists(), "the next start deletes the leftover");
    }

    /// A leftover tombstone that cannot be deleted is named in the error:
    /// it is not the store the operator would look at.
    #[cfg(unix)]
    #[test]
    fn an_undeletable_tombstone_is_named_in_the_error() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = populated_store(dir.path());
        let tomb = dir.path().join(WIPE_TOMBSTONE);
        let locked = tomb.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("f"), b"x").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::write(locked.join("probe"), b"x").is_ok() {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(
                std::env::var_os("CI").is_none(),
                "CI must not run this test as root: it would check nothing"
            );
            eprintln!("skipped: running as a user that ignores directory permissions");
            return;
        }
        let err = wipe_utxo_store(&store).unwrap_err();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            err.to_string().contains(&tomb.display().to_string()),
            "the error names the tombstone: {err}"
        );
        assert!(store.join("schema").exists(), "the store was not touched");
    }

    /// Emptying in place removes the schema marker first and the snapshots
    /// last, so a store half-emptied by a crash never reads as a current one
    /// and keeps looking like one with labelled snapshots until they go.
    #[test]
    fn emptying_in_place_removes_the_marker_first_and_the_snapshots_last() {
        let dir = tempfile::tempdir().unwrap();
        let store = populated_store(dir.path());
        std::fs::write(store.join(dugite_ledger::utxo_store::SCHEMA_FILE), b"3").unwrap();
        let order = std::cell::RefCell::new(Vec::new());
        empty_dir_with(&store, |p| {
            order
                .borrow_mut()
                .push(p.file_name().unwrap().to_string_lossy().into_owned());
            remove_path_if_exists(p)
        })
        .unwrap();
        let order = order.into_inner();
        assert_eq!(order.len(), 4, "{order:?}");
        assert_eq!(
            order.first().map(String::as_str),
            Some("UTXO_SCHEMA_VERSION")
        );
        assert_eq!(order.last().map(String::as_str), Some("snapshots"));
        assert_eq!(std::fs::read_dir(&store).unwrap().count(), 0);
    }

    /// Any other failure to move the store aside is an error, never a go-on.
    #[test]
    fn a_store_that_cannot_be_moved_or_emptied_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = populated_store(dir.path());
        let r = wipe_utxo_store_with(&store, |_, _| Err(Error::from(ErrorKind::PermissionDenied)));
        assert_eq!(r.unwrap_err().kind(), ErrorKind::PermissionDenied);
        assert!(store.join("schema").exists(), "nothing was touched");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(slot: u64, depth: Depth) -> Candidate {
        Candidate {
            path: PathBuf::from(format!("s{slot}")),
            slot,
            hash: Hash32::from_bytes([slot as u8; 32]),
            depth,
            must_carry_utxos: false,
        }
    }

    /// k-deep snapshots first, newest first; then the ones on the
    /// ImmutableDB, even when newer; never a shallow one.
    #[test]
    fn start_points_are_k_deep_first_then_immutable_never_shallow() {
        let all = vec![
            cand(50, Depth::Shallow),
            cand(40, Depth::Immutable),
            cand(30, Depth::KDeep),
            cand(20, Depth::Immutable),
            cand(10, Depth::KDeep),
        ];
        let order: Vec<u64> = start_points(&all).iter().map(|c| c.slot).collect();
        assert_eq!(order, vec![30, 10, 40, 20]);
        assert_eq!(keep(&all, &[]).map(|k| k.floor), Some(30));
        assert_eq!(keep(&[cand(50, Depth::Shallow)], &[7]), None);
        assert!(start_points(&[cand(50, Depth::Shallow)]).is_empty());
    }

    /// What `--snapshot-max-retained` bounds: a minimum, with disk use set by k.
    ///
    /// A snapshot becomes the restart point only once it is k blocks deep, so
    /// it has to survive the pruner until then. Keeping only the floor and the
    /// newest N would delete every snapshot long before it got that deep: the
    /// start point would stay at the first one ever written. The pruner keeps
    /// every snapshot at or above the start point (a fresher start point than
    /// a generational cap of floor + oldest-above-floor + newest N would give,
    /// at the price of more files), and `keep_newest` only adds
    /// to that.
    ///
    /// This drives the real `prune_snapshots` / `keep` over a long
    /// timeline (a snapshot every `CADENCE` slots, k-deep meaning `DEPTH`
    /// slots below the tip) with the default `keep_newest = 2`, and checks the
    /// three things that follow: the start point always exists, it keeps
    /// advancing (its age stays within `DEPTH + CADENCE`), and the number of
    /// files is bounded by `DEPTH / CADENCE` plus the extras, whatever the
    /// run length and `keep_newest`.
    #[test]
    fn prune_keeps_the_start_point_advancing_and_bounds_files_by_k() {
        const CADENCE: u64 = 100;
        const DEPTH: u64 = 1_000;
        for keep_newest in [0usize, 2, 5] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let mut max_files = 0usize;
            for n in 1..=200u64 {
                let tip = n * CADENCE;
                let path = ledger_snapshot_path(dir, n / 10, tip);
                std::fs::write(&path, b"x").unwrap();
                // Candidates as `candidates()` builds them: newest first, a
                // snapshot k-deep once the tip is `DEPTH` slots past it.
                let cands: Vec<Candidate> = ledger_snapshot_files(dir)
                    .into_iter()
                    .map(|f| {
                        let slot = f.slot.unwrap();
                        cand(
                            slot,
                            if tip - slot >= DEPTH {
                                Depth::KDeep
                            } else {
                                Depth::Shallow
                            },
                        )
                    })
                    .collect();
                let keep = keep(&cands, &[]);
                prune_snapshots(dir, keep.as_ref(), keep_newest);
                let floor = keep.map(|k| k.floor);
                let files = ledger_snapshot_files(dir);
                max_files = max_files.max(files.len());
                if let Some(floor) = floor {
                    assert!(
                        files.iter().any(|f| f.slot == Some(floor)),
                        "keep_newest={keep_newest}, tip {tip}: the start point {floor} was pruned"
                    );
                    assert!(
                        tip - floor <= DEPTH + CADENCE,
                        "keep_newest={keep_newest}, tip {tip}: the start point {floor} stopped advancing"
                    );
                }
            }
            let bound = (DEPTH / CADENCE) as usize + 1 + keep_newest;
            assert!(
                max_files <= bound,
                "keep_newest={keep_newest}: {max_files} files exceed the k-derived bound {bound}"
            );
        }
    }

    /// The ImmutableDB tip trails the start point. Once it has reached the oldest
    /// snapshot there was when the ImmutableDB got its first block, there is always a
    /// snapshot at or below it, and the same goes for the point a chunk further down.
    /// Both follow it, for at most four more files. (Below that oldest snapshot there
    /// is none to keep: a start that needs one replays the ledger from genesis.)
    #[test]
    fn pruning_keeps_a_snapshot_below_the_immutable_tip_and_one_below_the_last_chunk() {
        const CADENCE: u64 = 100;
        const DEPTH: u64 = 300;
        const LAG: u64 = 1_050;
        const CHUNK: u64 = 800;
        assert!(points(None, CHUNK).is_empty());
        assert_eq!(points(Some(SlotNo(CHUNK - 1)), CHUNK), [CHUNK - 1]);
        assert_eq!(points(Some(SlotNo(CHUNK)), CHUNK), [CHUNK, 0]);
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut oldest = None;
        for n in 1..=200u64 {
            let tip = n * CADENCE;
            std::fs::write(ledger_snapshot_path(dir, n / 10, tip), b"x").unwrap();
            let points = points(tip.checked_sub(LAG).map(SlotNo), CHUNK);
            let cands: Vec<Candidate> = ledger_snapshot_files(dir)
                .into_iter()
                .map(|f| {
                    let slot = f.slot.unwrap();
                    let depth = if tip - slot >= DEPTH {
                        Depth::KDeep
                    } else {
                        Depth::Shallow
                    };
                    cand(slot, depth)
                })
                .collect();
            prune_snapshots(dir, keep(&cands, &points).as_ref(), 0);
            let files = ledger_snapshot_files(dir);
            if !points.is_empty() && oldest.is_none() {
                oldest = files.iter().filter_map(|f| f.slot).min();
                // The start point before this one: it was still there, and is the oldest
                // one above the first point.
                assert_eq!(oldest, Some(tip - DEPTH - CADENCE), "control");
            }
            for point in points
                .into_iter()
                .filter(|p| oldest.is_some_and(|o| *p >= o))
            {
                let below = files
                    .iter()
                    .filter_map(|f| f.slot)
                    .find(|slot| *slot <= point)
                    .unwrap_or_else(|| panic!("tip {tip}: none at or below {point}"));
                assert!(
                    point - below <= LAG,
                    "tip {tip}: {below} does not follow {point}"
                );
            }
            let bound = (DEPTH / CADENCE) as usize + 1 + 4;
            assert!(files.len() <= bound, "tip {tip}: {files:?}");
        }
    }
}
