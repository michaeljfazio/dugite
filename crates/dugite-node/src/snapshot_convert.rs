//! Offline UTxO-backend snapshot converter — the dugite mirror of
//! cardano-node's `snapshot-converter` (`ouroboros-consensus-cardano/app/
//! snapshot-converter.hs`).
//!
//! Converts a ledger snapshot between the in-memory and LSM UTxO backends
//! WITHOUT a full chain replay. The non-UTxO ledger state is backend-agnostic
//! and is carried across verbatim; only the UTxO *tables* are re-encoded into
//! the target backend's representation:
//!
//! - **→ mem**: stream the source LSM store snapshot saved at the ledger
//!   snapshot's tip (`slot-<S>`) into an in-memory `UtxoSet` (the snapshot
//!   bincode then carries the UTxO inline).
//! - **→ lsm**: stream the source in-memory `UtxoSet` into a fresh target LSM
//!   store + `slot-<S>` snapshot (the bincode then carries an empty `utxo_set`).
//!
//! Because both backends hold the *identical* UTxO set, the converted snapshot
//! is observationally equivalent (same set → same ledger → same hashes).
//! Haskell asserts this via its `InMemV2 ≡ LSM` state-machine property tests;
//! dugite asserts it via the round-trip equivalence test
//! `convert_roundtrip_mem_lsm_mem_preserves_utxo_set` (below).
//!
//! The source is read through
//! `UtxoStore::open_from_snapshot_read_only(.., "slot-<S>")` (or the fixed-name
//! `ledger` snapshot of an earlier build), which reads the consistent
//! point-in-time LSM snapshot (hard-linked SSTs) where it lies. The source is
//! only READ: nothing under the source database is created, replaced, wiped or
//! written (the writable `open_from_snapshot` replaces the live store's state
//! with the snapshot's, which would leave a store a node resumes from at
//! another state). The open still takes the store's session lock, so it fails
//! with a locked-database error while a node holds the source.

use std::path::Path;

use anyhow::{anyhow, Result};
use dugite_ledger::{LedgerState, SnapshotBackend, UtxoSet, UtxoStore};
use dugite_primitives::transaction::{TransactionInput, TransactionOutput};
use tracing::info;

/// Outcome of a conversion — surfaced for logging and test assertions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConvertStats {
    pub source_backend: SnapshotBackend,
    pub target_backend: SnapshotBackend,
    pub utxo_count: u64,
    pub slot: u64,
}

/// Detect the backend a snapshot was written with: prefer the `.meta.json`
/// sidecar tag, falling back to inference from the loaded state + db layout
/// (back-compat for pre-meta snapshots, e.g. an existing `db-mainnet`).
pub fn detect_source_backend(
    snapshot_bin: &Path,
    state: &LedgerState,
    source_db: &Path,
) -> Option<SnapshotBackend> {
    let own = dugite_ledger::SnapshotMeta::read_own(snapshot_bin);
    if let Some(meta) = own.ok().flatten() {
        if let Some(b) = SnapshotBackend::from_tag(&meta.backend) {
            return Some(b);
        }
    }
    dugite_ledger::infer_backend_from_snapshot(state, source_db)
}

/// Open the source LSM store snapshot saved at `state`'s tip and stream
/// every `(TxIn, TxOut)` into `sink`. Returns the number of entries streamed.
///
/// The snapshot is the one named for the tip's slot, and its label must
/// name the tip: a store snapshot of another block cannot stand for this
/// ledger. A store of an earlier build has a single `ledger` snapshot
/// instead, whose label may not carry a tip; it is used when no slot-named
/// one exists, as that build's own start did.
fn stream_source_lsm<F: FnMut(TransactionInput, TransactionOutput)>(
    source_db: &Path,
    state: &LedgerState,
    mut sink: F,
) -> Result<u64> {
    let store_path = source_db.join("utxo-store");
    let slot = state.tip.point.slot().map(|s| s.0).unwrap_or(0);
    let slot_name = dugite_ledger::state::utxo_store_snapshot_name(slot);
    let tip_label = dugite_ledger::state::utxo_snapshot_label(&state.tip.point);
    let name = match dugite_ledger::state::utxo_store_snapshot_label(&store_path, &slot_name) {
        // The open below refuses it, and says so if the store is only of an older schema,
        // whose metadata has no checksum.
        Err(e) if e.damaged => slot_name,
        Err(e) => return Err(e.into()),
        Ok(Some(label)) if label == tip_label => slot_name,
        Ok(Some(label)) => {
            return Err(anyhow!(
                "the UTxO store snapshot `{slot_name}` in {} is at another tip \
                 ({label}) than the ledger snapshot ({tip_label})",
                store_path.display(),
            ))
        }
        Ok(None) => dugite_ledger::state::LEGACY_UTXO_SNAPSHOT.to_string(),
    };
    let store = UtxoStore::open_from_snapshot_read_only(&store_path, &name).map_err(|e| {
        anyhow!(
            "open source LSM store snapshot `{name}` at {}: {e} \
             (one is written with each ledger snapshot)",
            store_path.display()
        )
    })?;
    let mut n = 0u64;
    store.scan_all(|i, o| {
        sink(i, o);
        n += 1;
    });
    Ok(n)
}

/// Refuse a target the result cannot be written into as a whole. Reads only.
///
/// `utxo-store/` holds one table, and opening it goes on with what is in it: the
/// entries of an earlier ledger would stay beside the converted ones, under a
/// label that names the converted tip, and a node would take spent outputs for
/// unspent. A ledger snapshot already there would be overwritten, or, at a later
/// slot than the converted one, be the one a node starts from. Both are refused
/// for either target backend: an LSM ledger snapshot written over by a `mem` one
/// leaves its store without a ledger.
///
/// `haskell-ledger/` is the ledger state of a Mithril import. The next start of a
/// node reads it first and writes it over `ledger-snapshot.bin`, so the converted
/// ledger would be gone.
fn check_target(source_db: &Path, target_db: &Path) -> Result<()> {
    let unreadable =
        |e: std::io::Error| anyhow!("read the target database {}: {e}", target_db.display());

    // Nothing under the source is ever written. A target that does not exist yet
    // is where its nearest existing parent is.
    let source = source_db
        .canonicalize()
        .map_err(|e| anyhow!("read the source database {}: {e}", source_db.display()))?;
    let absolute = std::path::absolute(target_db).map_err(unreadable)?;
    let mut target_exists = true;
    for path in absolute.ancestors() {
        match path.canonicalize() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Creating the target would create the directory before the `..` too,
                // and the path could then lead into the source.
                anyhow::ensure!(
                    path.file_name().is_some(),
                    "the target {} has `..` behind a directory that does not exist. \
                     Nothing was changed. Give the path without it",
                    target_db.display(),
                );
                target_exists = false;
            }
            Err(e) => return Err(unreadable(e)),
            Ok(found) => {
                anyhow::ensure!(
                    !target_exists || found != source,
                    "the source and the target are the same database, {}. Nothing was \
                     changed. Give a new directory as --target-db",
                    source.display(),
                );
                anyhow::ensure!(
                    !found.starts_with(&source),
                    "the target {} is inside the source database {}. Nothing was changed. \
                     Give a new directory outside of it as --target-db",
                    target_db.display(),
                    source.display(),
                );
                break;
            }
        }
    }
    if !target_exists {
        // Nothing there yet, so there is nothing to mix with either.
        return Ok(());
    }

    let store_path = target_db.join("utxo-store");
    let is_new = UtxoStore::is_new_store_dir(&store_path)
        .map_err(|e| anyhow!("read the target UTxO store {}: {e}", store_path.display()))?;
    anyhow::ensure!(
        is_new,
        "the target database already has a UTxO store, {}, and its entries would be \
         mixed with the converted ones. Nothing was changed. Give a new directory as \
         --target-db, or move the store and every `ledger-snapshot*` file out of this one",
        store_path.display(),
    );

    for entry in std::fs::read_dir(target_db).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        let name = entry.file_name();
        anyhow::ensure!(
            // The second is what the first is called for a moment while a node starts.
            name != "haskell-ledger" && name != "haskell-ledger.renaming",
            "the target database has the ledger state of a Mithril import, {}, which the \
             next start of a node would use instead of the converted one. Nothing was \
             changed. Give a new directory as --target-db, or move that directory out of \
             this one",
            entry.path().display(),
        );
        anyhow::ensure!(
            !name.to_string_lossy().starts_with("ledger-snapshot"),
            "the target database already has a ledger snapshot, {}. Nothing was changed. \
             Give a new directory as --target-db, or move every `ledger-snapshot*` file \
             out of this one",
            entry.path().display(),
        );
    }
    Ok(())
}

/// Convert `source_db`'s `ledger-snapshot.bin` to `target_backend`, writing the
/// result (`ledger-snapshot.bin` + `.meta.json`, plus a `utxo-store/` for an
/// LSM target) into `target_db`. Nothing under `source_db` is modified.
///
/// `target_db` must be a directory outside of `source_db`, without a UTxO store,
/// a ledger snapshot and the ledger state of a Mithril import; otherwise the
/// conversion is refused before anything is written. No node may run on it
/// meanwhile: that is not checked.
pub fn convert_snapshot(
    source_db: &Path,
    target_db: &Path,
    target_backend: SnapshotBackend,
) -> Result<ConvertStats> {
    // First of all: loading the source takes minutes on a large ledger.
    check_target(source_db, target_db)?;

    let source_bin = source_db.join("ledger-snapshot.bin");
    let mut state = LedgerState::load_snapshot(&source_bin)
        .map_err(|e| anyhow!("load source snapshot {}: {e}", source_bin.display()))?;
    let source_backend =
        detect_source_backend(&source_bin, &state, source_db).ok_or_else(|| {
            anyhow!(
                "cannot determine the source backend of {} (no `.meta.json` sidecar \
             and the state is indeterminate)",
                source_bin.display()
            )
        })?;
    let slot = state.tip.point.slot().map(|s| s.0).unwrap_or(0);

    std::fs::create_dir_all(target_db)?;
    let target_bin = target_db.join("ledger-snapshot.bin");

    info!(
        source = ?source_backend,
        target = ?target_backend,
        slot,
        "snapshot-convert: starting"
    );

    let utxo_count = match target_backend {
        SnapshotBackend::DugiteMem => {
            // The target snapshot carries the UTxO inline in the bincode, so the
            // in-memory `utxo_set` must be populated.
            match source_backend {
                SnapshotBackend::DugiteLsm => {
                    let mut mem = UtxoSet::new();
                    let n = stream_source_lsm(source_db, &state, |i, o| mem.insert(i, o))?;
                    state.utxo.utxo_set = mem;
                    n
                }
                // Already in-memory: the loaded state already carries the UTxO.
                SnapshotBackend::DugiteMem => state.utxo.utxo_set.len() as u64,
            }
            // `save_snapshot` tags the output `dugite-mem` (no store attached).
        }
        SnapshotBackend::DugiteLsm => {
            let store_path = target_db.join("utxo-store");
            std::fs::create_dir_all(&store_path)?;
            let mut store = UtxoStore::open(&store_path)
                .map_err(|e| anyhow!("open target LSM store {}: {e}", store_path.display()))?;
            let n = match source_backend {
                SnapshotBackend::DugiteMem => {
                    let mut n = 0u64;
                    state.utxo.utxo_set.scan_all(|i, o| {
                        store.insert(i.clone(), o.clone());
                        n += 1;
                    });
                    n
                }
                SnapshotBackend::DugiteLsm => {
                    stream_source_lsm(source_db, &state, |i, o| store.insert(i, o))?
                }
            };
            // Flush the memtable to a consistent on-disk snapshot so the target
            // node finds the UTxO on startup. Named
            // for the tip's slot and labelled with the tip, so startup pairs it
            // with the ledger snapshot.
            store
                .save_snapshot_labeled(
                    &dugite_ledger::state::utxo_store_snapshot_name(slot),
                    &dugite_ledger::state::utxo_snapshot_label(&state.tip.point),
                )
                .map_err(|e| anyhow!("save target LSM store snapshot: {e}"))?;
            // Replace the in-memory `utxo_set` with an empty, store-attached one so
            // the bincode carries an empty UTxO and `save_snapshot` tags it
            // `dugite-lsm`.
            let mut empty = UtxoSet::new();
            empty.attach_store(store);
            state.utxo.utxo_set = empty;
            n
        }
    };

    state
        .save_snapshot(&target_bin)
        .map_err(|e| anyhow!("write target snapshot {}: {e}", target_bin.display()))?;

    info!(
        target = %target_bin.display(),
        utxo_count,
        "snapshot-convert: complete"
    );

    Ok(ConvertStats {
        source_backend,
        target_backend,
        utxo_count,
        slot,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_ledger::UtxoSet;
    use dugite_primitives::address::{Address, ByronAddress};
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::protocol_params::ProtocolParameters;
    use dugite_primitives::transaction::OutputDatum;
    use dugite_primitives::value::Value as TxValue;

    fn mk_input(b: u8, index: u32) -> TransactionInput {
        TransactionInput {
            transaction_id: Hash32::from_bytes([b; 32]),
            index,
        }
    }

    fn mk_output(lovelace: u64) -> TransactionOutput {
        TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: TxValue::lovelace(lovelace),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        }
    }

    /// Order-independent fingerprint of a UTxO set: (entry count, total lovelace).
    fn utxo_fingerprint(s: &UtxoSet) -> (usize, u64) {
        (s.len(), s.total_lovelace().0)
    }

    /// The Rust mirror of Haskell's `InMemV2 ≡ LSM` state-machine property:
    /// converting a snapshot mem → lsm → mem must preserve the UTxO set
    /// *exactly* (same count, same total lovelace, same per-entry mapping).
    /// This is the byte-exact cross-backend equivalence gate.
    #[test]
    fn convert_roundtrip_mem_lsm_mem_preserves_utxo_set() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();

        // 1. Build an in-memory LedgerState with N distinct UTxOs (index is
        //    unique per entry, so all keys are distinct; lovelace varies).
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let n = 500u32;
        for i in 0..n {
            state.utxo.utxo_set.insert(
                mk_input((i % 251) as u8 + 1, i),
                mk_output(1_000_000 + i as u64 * 7),
            );
        }
        let orig_fp = utxo_fingerprint(&state.utxo.utxo_set);
        assert_eq!(orig_fp.0, n as usize);
        state
            .save_snapshot(&src.join("ledger-snapshot.bin"))
            .unwrap();
        assert_eq!(
            dugite_ledger::SnapshotMeta::load(&src.join("ledger-snapshot.bin"))
                .unwrap()
                .backend,
            "dugite-mem"
        );

        // 2. mem → lsm: the bincode must now carry an empty in-mem set with a
        //    `dugite-lsm` tag, and the UTxO must live in a `utxo-store/`.
        let lsm = tmp.path().join("lsm");
        let s1 = convert_snapshot(&src, &lsm, SnapshotBackend::DugiteLsm).unwrap();
        assert_eq!(s1.source_backend, SnapshotBackend::DugiteMem);
        assert_eq!(s1.target_backend, SnapshotBackend::DugiteLsm);
        assert_eq!(s1.utxo_count, n as u64);
        let lsm_state = LedgerState::load_snapshot(&lsm.join("ledger-snapshot.bin")).unwrap();
        assert!(
            lsm_state.utxo.utxo_set.is_empty(),
            "an LSM snapshot's in-mem utxo_set must be empty"
        );
        assert!(lsm.join("utxo-store").exists());
        assert_eq!(
            dugite_ledger::state::utxo_store_snapshot_label(&lsm.join("utxo-store"), "slot-0")
                .expect("readable"),
            Some(dugite_ledger::state::utxo_snapshot_label(
                &lsm_state.tip.point
            )),
            "the store snapshot is named for the tip's slot and labelled with the tip"
        );
        assert_eq!(
            dugite_ledger::SnapshotMeta::load(&lsm.join("ledger-snapshot.bin"))
                .unwrap()
                .backend,
            "dugite-lsm"
        );

        // 3. lsm → mem.
        let mem2 = tmp.path().join("mem2");
        let s2 = convert_snapshot(&lsm, &mem2, SnapshotBackend::DugiteMem).unwrap();
        assert_eq!(s2.source_backend, SnapshotBackend::DugiteLsm);
        assert_eq!(s2.utxo_count, n as u64);

        // The same beside the sidecar of another file, which says `dugite-mem`: the
        // empty inline set is not taken for the snapshot's UTxOs.
        dugite_ledger::SnapshotMeta::load(&src.join("ledger-snapshot.bin"))
            .unwrap()
            .write_atomic(&lsm.join("ledger-snapshot.bin"))
            .unwrap();
        let s3 = convert_snapshot(&lsm, &tmp.path().join("mem3"), SnapshotBackend::DugiteMem);
        let s3 = s3.unwrap();
        assert_eq!(s3.source_backend, SnapshotBackend::DugiteLsm);
        assert_eq!(s3.utxo_count, n as u64);

        // 4. The round-tripped set must be identical to the original.
        let back = LedgerState::load_snapshot(&mem2.join("ledger-snapshot.bin")).unwrap();
        assert_eq!(
            utxo_fingerprint(&back.utxo.utxo_set),
            orig_fp,
            "count + total lovelace must be preserved across mem→lsm→mem"
        );
        state.utxo.utxo_set.scan_all(|i, o| {
            assert_eq!(
                back.utxo.utxo_set.lookup(i).as_ref(),
                Some(o),
                "every UTxO entry must round-trip identically"
            );
        });
        assert_eq!(
            dugite_ledger::SnapshotMeta::load(&mem2.join("ledger-snapshot.bin"))
                .unwrap()
                .backend,
            "dugite-mem"
        );
    }

    /// A source store of an earlier build keeps its UTxO set in a single
    /// snapshot named `ledger`: it is read when no slot-named one exists. A
    /// slot-named one at another tip is refused.
    #[test]
    fn convert_reads_a_legacy_store_snapshot_and_refuses_another_tip() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        for i in 0..20u32 {
            state
                .utxo
                .utxo_set
                .insert(mk_input(7, i), mk_output(2_000_000));
        }
        state
            .save_snapshot(&src.join("ledger-snapshot.bin"))
            .unwrap();
        let lsm = tmp.path().join("lsm");
        convert_snapshot(&src, &lsm, SnapshotBackend::DugiteLsm).unwrap();
        let store = lsm.join("utxo-store");
        let snaps = store.join("snapshots");
        std::fs::rename(snaps.join("slot-0"), snaps.join("ledger")).unwrap();
        let mem = tmp.path().join("mem");
        let s = convert_snapshot(&lsm, &mem, SnapshotBackend::DugiteMem).unwrap();
        assert_eq!(s.utxo_count, 20, "the legacy snapshot is read");

        // A slot-named snapshot whose label names another tip.
        {
            let mut st = UtxoStore::open(&store).unwrap();
            st.save_snapshot_labeled("slot-0", &format!("utxo tip=0:{}", "ab".repeat(32)))
                .unwrap();
        }
        let err = convert_snapshot(&lsm, &tmp.path().join("mem2"), SnapshotBackend::DugiteMem)
            .unwrap_err();
        assert!(err.to_string().contains("another tip"), "{err}");
    }

    /// Every file and directory under `dir` with its bytes, by relative path.
    fn dir_image(dir: &Path) -> std::collections::BTreeMap<std::path::PathBuf, Option<Vec<u8>>> {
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

    /// Converting an LSM source reads it only: the source database is
    /// byte-identical afterwards, even when its live store has moved on past the
    /// snapshot being read. Before, the source open replaced the live store's
    /// state with the snapshot's (restore marker, `active/` wiped and relinked,
    /// manifest rewritten).
    #[test]
    fn converting_an_lsm_source_leaves_the_source_database_byte_identical() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        for i in 0..40u32 {
            state
                .utxo
                .utxo_set
                .insert(mk_input(3, i), mk_output(1_000_000 + i as u64));
        }
        state
            .save_snapshot(&src.join("ledger-snapshot.bin"))
            .unwrap();
        let lsm = tmp.path().join("lsm");
        convert_snapshot(&src, &lsm, SnapshotBackend::DugiteLsm).unwrap();

        // The live store moves on past the `slot-0` snapshot the ledger
        // snapshot is paired with, as a running node's does.
        {
            let mut st = UtxoStore::open(lsm.join("utxo-store")).unwrap();
            for i in 100..130u32 {
                st.insert(mk_input(4, i), mk_output(5_000_000));
            }
            st.flush().unwrap();
            st.insert(mk_input(4, 999), mk_output(7_000_000));
        }
        let before = dir_image(&lsm);

        let mem = tmp.path().join("mem");
        let stats = convert_snapshot(&lsm, &mem, SnapshotBackend::DugiteMem).unwrap();
        assert_eq!(
            stats.utxo_count, 40,
            "the snapshot's set is converted, not the live store's"
        );
        assert_eq!(
            before,
            dir_image(&lsm),
            "converting must not change the source database"
        );
    }

    /// A database in `dir` whose ledger snapshot carries `n` UTxOs of transaction
    /// `tx` inline.
    fn mem_db(dir: &Path, tx: u8, n: u32) {
        std::fs::create_dir_all(dir).unwrap();
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        for i in 0..n {
            state
                .utxo
                .utxo_set
                .insert(mk_input(tx, i), mk_output(1_000_000 + i as u64));
        }
        state
            .save_snapshot(&dir.join("ledger-snapshot.bin"))
            .unwrap();
    }

    /// Converting `source` into `target` is refused with `why` for both backends,
    /// and `target` is left as it was.
    fn assert_refused(source: &Path, target: &Path, why: &str) {
        for backend in [SnapshotBackend::DugiteLsm, SnapshotBackend::DugiteMem] {
            let before = dir_image(target);
            let err = convert_snapshot(source, target, backend)
                .expect_err("the target must be refused")
                .to_string();
            assert!(err.contains(why), "{backend:?}: {err}");
            assert!(err.contains("Nothing was changed"), "{backend:?}: {err}");
            assert_eq!(
                before,
                dir_image(target),
                "{backend:?}: a refused target must not be touched"
            );
        }
    }

    /// A UTxO store that is already in the target keeps its entries when it is
    /// opened, so outputs of another ledger would count as unspent under the
    /// converted tip. Here the store alone is left, without a ledger snapshot.
    #[test]
    fn a_target_with_a_utxo_store_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("new"));
        mem_db(&old, 1, 30);
        mem_db(&new, 2, 20);
        let target = tmp.path().join("target");
        convert_snapshot(&old, &target, SnapshotBackend::DugiteLsm).unwrap();
        for entry in std::fs::read_dir(&target).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name() != "utxo-store" {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }

        assert_refused(&new, &target, "already has a UTxO store");
    }

    /// A ledger snapshot in the target would be overwritten, or be the later one
    /// that a node starts from: `ledger-snapshot.bin` and one named by its slot.
    #[test]
    fn a_target_with_a_ledger_snapshot_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, src) = (tmp.path().join("old"), tmp.path().join("src"));
        mem_db(&old, 1, 30);
        mem_db(&src, 2, 20);
        for name in ["ledger-snapshot.bin", "ledger-snapshot-epoch7-slot99.bin"] {
            let target = tmp.path().join(format!("target-{name}"));
            std::fs::create_dir(&target).unwrap();
            std::fs::copy(old.join("ledger-snapshot.bin"), target.join(name)).unwrap();
            assert_refused(&src, &target, "already has a ledger snapshot");
        }
    }

    /// The source is never its own target, also under another spelling.
    #[test]
    fn a_target_that_is_the_source_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        mem_db(&src, 2, 20);
        std::fs::create_dir(tmp.path().join("other")).unwrap();
        assert_refused(&src, &src, "are the same database");
        let spelled = tmp.path().join("other").join("..").join("src");
        assert_refused(&src, &spelled, "are the same database");
        #[cfg(unix)]
        {
            let link = tmp.path().join("link");
            std::os::unix::fs::symlink(&src, &link).unwrap();
            assert_refused(&src, &link, "are the same database");
        }
    }

    /// Nothing under the source is written: neither into its store nor into a
    /// directory that does not exist yet.
    #[test]
    fn a_target_inside_the_source_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let mem = tmp.path().join("mem");
        mem_db(&mem, 2, 20);
        let src = tmp.path().join("src");
        convert_snapshot(&mem, &src, SnapshotBackend::DugiteLsm).unwrap();
        let before = dir_image(&src);
        for inside in ["utxo-store", "new", "new/deeper"] {
            for backend in [SnapshotBackend::DugiteLsm, SnapshotBackend::DugiteMem] {
                let err = convert_snapshot(&src, &src.join(inside), backend)
                    .expect_err("a target inside the source must be refused")
                    .to_string();
                assert!(err.contains("is inside the source database"), "{err}");
                assert_eq!(before, dir_image(&src), "{inside}: the source was changed");
            }
        }

        // A neighbour whose name only begins like the source's is not inside it.
        let beside = tmp.path().join("src-converted");
        convert_snapshot(&src, &beside, SnapshotBackend::DugiteMem).unwrap();
    }

    /// Creating `missing/../src` creates `missing`, and the path is then the source.
    #[test]
    fn a_target_with_dotdot_behind_a_missing_directory_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        mem_db(&src, 2, 20);
        let missing = tmp.path().join("missing");
        let target = missing.join("..").join("src");
        let before = dir_image(tmp.path());
        for backend in [SnapshotBackend::DugiteLsm, SnapshotBackend::DugiteMem] {
            let err = convert_snapshot(&src, &target, backend)
                .expect_err("the target must be refused")
                .to_string();
            assert!(err.contains("`..` behind a directory"), "{err}");
            assert!(err.contains("Nothing was changed"), "{err}");
            assert!(!missing.exists(), "{backend:?}: `missing` was created");
            assert_eq!(before, dir_image(tmp.path()), "{backend:?}");
        }
    }

    /// The next start of a node imports `haskell-ledger/` and writes it over the
    /// converted `ledger-snapshot.bin`.
    #[test]
    fn a_target_with_an_imported_ledger_state_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        mem_db(&src, 2, 20);
        for name in ["haskell-ledger", "haskell-ledger.renaming"] {
            let target = tmp.path().join(format!("target of {name}"));
            std::fs::create_dir_all(target.join(name).join("99")).unwrap();
            assert_refused(&src, &target, "the ledger state of a Mithril import");
        }
    }

    /// What does not mix with the result does not stop it: an empty directory, an
    /// empty `utxo-store/`, and the chain a node is to go on with.
    #[test]
    fn a_target_with_only_a_chain_is_converted_into() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        mem_db(&src, 2, 20);
        let target = tmp.path().join("target");
        std::fs::create_dir_all(target.join("immutable")).unwrap();
        std::fs::write(target.join("immutable").join("00000.chunk"), b"chain").unwrap();
        std::fs::create_dir(target.join("utxo-store")).unwrap();

        let stats = convert_snapshot(&src, &target, SnapshotBackend::DugiteLsm).unwrap();
        assert_eq!(stats.utxo_count, 20);
        let back = tmp.path().join("back");
        let stats = convert_snapshot(&target, &back, SnapshotBackend::DugiteMem).unwrap();
        assert_eq!(stats.utxo_count, 20, "only the converted entries are there");
        assert_eq!(
            std::fs::read(target.join("immutable").join("00000.chunk")).unwrap(),
            b"chain"
        );
    }
}
