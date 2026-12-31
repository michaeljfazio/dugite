//! The import of a Mithril ledger state with the on-disk UTxO store: the outputs go from the
//! `tables` file straight into a new store.
//!
//! Each test starts nodes on a database with the blocks of the recorded chain up to the tip of
//! the state that is imported. Where it says "old", the database already has a store and a
//! ledger snapshot, made by the import of an earlier state.

use super::era_tag_tests::{close_node, try_build_node};
use super::haskell_snapshot_import_tests::{
    configuration, tables_file_with, tables_with_the_stake_of, write_snapshot, Snapshot, BLOCKS,
    DEBUG_CHAIN_DEP_STATE, GENESIS, REAL,
};
use super::pulser_wire_tests::{ask_node, DEBUG_NEW_EPOCH_STATE};
use super::startup_replay_tests::lsm_storage;
use super::tests_store_preflight::{ImportStep, AT_IMPORT};
use super::utxo_pairing_tests::{copy_image, sorted_utxo, store_paired};
use super::Node;
use dugite_ledger::utxo_store::{UtxoStore, UtxoStoreLock};
use dugite_primitives::transaction::{TransactionInput, TransactionOutput};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Not `REAL[0]`: its block is the parent of the first recorded one, so it is not stored, and
/// a state whose block is not on the stored chain is refused.
const OLD: Snapshot = REAL[1];
const NEW: Snapshot = REAL[2];

type Utxos = Vec<(TransactionInput, TransactionOutput)>;

/// A database with the chain up to the block of [`NEW`], and nothing else.
fn database() -> tempfile::TempDir {
    database_up_to(NEW.0)
}

/// As [`database`], with the blocks up to the one at `last`.
fn database_up_to(last: u64) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("shelley-genesis.json"), GENESIS).unwrap();
    std::fs::create_dir_all(dir.path().join("db/immutable")).unwrap();
    let mut blocks: Vec<Vec<u8>> = Vec::new();
    let mut d = minicbor::Decoder::new(BLOCKS);
    while blocks.last().is_none_or(|b| slot_of(b) < last) {
        let start = d.position();
        d.skip().unwrap();
        blocks.push(BLOCKS[start..d.position()].to_vec());
    }
    assert_eq!(slot_of(blocks.last().unwrap()), last);
    super::start_sequence_tests::append_to_the_immutable_db(dir.path(), &blocks);
    dir
}

fn slot_of(block: &[u8]) -> u64 {
    dugite_serialization::decode_block(block).unwrap().slot().0
}

fn store_of(dir: &Path) -> PathBuf {
    dir.join("db/utxo-store")
}

/// The files of the state at `slot`, as `mithril-import` leaves them.
fn files_at(dir: &Path, slot: u64) -> PathBuf {
    let files = dir.join("db/haskell-ledger").join(slot.to_string());
    std::fs::create_dir_all(&files).unwrap();
    files
}

/// Leave `NEW` in the database, with `tables` for its outputs.
fn to_import(dir: &Path, tables: &[u8]) -> PathBuf {
    let files = files_at(dir, NEW.0);
    write_snapshot(&files, NEW.2, tables);
    files
}

fn start(dir: &Path) -> anyhow::Result<Node> {
    try_build_node(dir, lsm_storage())
}

/// As [`start`], with every output on disk as soon as the next one comes. That is for what an
/// import leaves half done and for reading many runs: each output costs several disk syncs, over
/// 2,000 for the state of [`old_database`].
fn start_with_each_output_on_disk(dir: &Path) -> anyhow::Result<Node> {
    let mut storage = lsm_storage();
    storage.utxo.memtable_size_mb = 0;
    try_build_node(dir, storage)
}

/// The slot (0 for genesis) and the outputs that a start on `dir` begins with.
async fn start_of(dir: &Path) -> (u64, Utxos) {
    begun(start(dir)).await
}

async fn begun(node: anyhow::Result<Node>) -> (u64, Utxos) {
    let node = node.expect("the node starts");
    assert!(store_paired(&node).await);
    let slot = node.ledger_state.read().await.tip.point.slot();
    let utxos = sorted_utxo(&node).await;
    close_node(node).await;
    (slot.map_or(0, |s| s.0), utxos)
}

/// The slot of the newest ledger snapshot.
fn newest_snapshot(dir: &Path) -> Option<u64> {
    let newest = super::start_point::newest_ledger_snapshot(&dir.join("db")).unwrap();
    newest.map(|(slot, _)| slot)
}

/// A database whose node has started from [`OLD`], with those outputs. There are more than
/// the chain has, so that no start from another state has the same.
async fn old_database() -> (tempfile::TempDir, Utxos) {
    started_from_old(database()).await
}

async fn started_from_old(dir: tempfile::TempDir) -> (tempfile::TempDir, Utxos) {
    let (tables, entries) = tables_with_the_stake_of(OLD.3, 2);
    assert!(entries > 300, "{entries}");
    write_snapshot(&files_at(dir.path(), OLD.0), OLD.2, &tables);
    let (slot, utxos) = start_of(dir.path()).await;
    assert_eq!((slot, utxos.len()), (OLD.0, entries));
    assert!(
        !dir.path().join("db/haskell-ledger").exists(),
        "control: the state was imported"
    );
    (dir, utxos)
}

fn at_step(step: ImportStep, f: impl FnOnce() + 'static) {
    AT_IMPORT.with(|c| *c.borrow_mut() = Some((step, Box::new(f))));
}

/// The step was reached.
fn assert_step_was_met() {
    assert!(AT_IMPORT.with(|c| c.borrow_mut().take()).is_none());
}

/// The ledger is the same as when the outputs were collected in memory, saved in the ledger
/// snapshot and moved to the store by the start.
async fn the_ledger_is_the_one_of_an_import_by_way_of_memory(state: Snapshot, copies: u8) {
    let tables = match copies {
        0 => state.3.to_vec(),
        copies => tables_with_the_stake_of(state.3, copies).0,
    };
    let direct = database();
    write_snapshot(&files_at(direct.path(), state.0), state.2, &tables);
    let direct_node = start_with_each_output_on_disk(direct.path()).unwrap();

    let by_memory = database();
    let files = files_at(by_memory.path(), state.0);
    write_snapshot(&files, state.2, &tables);
    let db = by_memory.path().join("db");
    let (_, params, config) = configuration(super::era_tag_tests::triggers_up_to(
        dugite_primitives::era::Era::Conway,
    ));
    let latest = db.join(super::start_point::LATEST_SNAPSHOT);
    Node::import_haskell_ledger_snapshot(&files, &latest, &params, &config, None, &|_| Ok(()))
        .unwrap();
    assert!(!store_of(by_memory.path()).exists(), "control");
    std::fs::remove_dir_all(db.join("haskell-ledger")).unwrap();
    let memory_node = start(by_memory.path()).unwrap();

    let utxos = sorted_utxo(&memory_node).await;
    assert!(utxos.len() >= 8, "{}", utxos.len());
    assert_eq!(sorted_utxo(&direct_node).await, utxos);
    assert!(store_paired(&direct_node).await && store_paired(&memory_node).await);
    for query in [DEBUG_NEW_EPOCH_STATE, DEBUG_CHAIN_DEP_STATE] {
        let query = minicbor::to_vec([query]).unwrap();
        let want = ask_node(&memory_node, &query).await;
        assert!(want.len() > 100, "{}", want.len());
        assert!(ask_node(&direct_node, &query).await == want, "{query:?}");
    }
    {
        let a = direct_node.ledger_state.read().await;
        let b = memory_node.ledger_state.read().await;
        assert_eq!(a.tip, b.tip);
        assert_eq!(a.tip.point.slot().unwrap().0, state.0);
        let stake = |l: &dugite_ledger::LedgerState| {
            let mut stake: Vec<_> = l
                .certs
                .stake_distribution
                .stake_map
                .iter()
                .filter(|(_, coin)| coin.0 > 0)
                .map(|(key, coin)| (*key, coin.0))
                .collect();
            stake.sort();
            stake
        };
        assert_eq!(stake(&a), stake(&b));
        let pools = |l: &dugite_ledger::LedgerState| {
            let s = &l.epochs.snapshots;
            [&s.mark, &s.set, &s.go].map(|s| s.as_ref().map(|s| s.pool_stake.clone()))
        };
        assert_eq!(pools(&a), pools(&b));
        assert_eq!(a.epochs.ptr_stake, b.epochs.ptr_stake);
    }
    close_node(direct_node).await;
    close_node(memory_node).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_ledger_is_the_one_of_an_import_by_way_of_memory_while_the_reward_update_is_computed() {
    the_ledger_is_the_one_of_an_import_by_way_of_memory(OLD, 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_ledger_is_the_one_of_an_import_by_way_of_memory_while_the_reward_update_is_computed_with_more_outputs(
) {
    the_ledger_is_the_one_of_an_import_by_way_of_memory(OLD, 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_ledger_is_the_one_of_an_import_by_way_of_memory_with_a_complete_reward_update() {
    the_ledger_is_the_one_of_an_import_by_way_of_memory(NEW, 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_ledger_is_the_one_of_an_import_by_way_of_memory_with_a_complete_reward_update_and_more_outputs(
) {
    the_ledger_is_the_one_of_an_import_by_way_of_memory(NEW, 1).await;
}

/// The stake in the state is not that of the outputs that came with it. No start imports it,
/// with either backend, and it costs the node no store.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_state_with_another_stake_than_its_outputs_stops_every_start() {
    let (old, old_utxos) = old_database().await;
    let new = database();
    for (dir, backend) in [
        (&old, dugite_storage::UtxoBackend::Lsm),
        (&new, dugite_storage::UtxoBackend::Lsm),
        (&new, dugite_storage::UtxoBackend::InMemory),
    ] {
        let files = to_import(dir.path(), &tables_file_with(1).0);
        for _ in 0..2 {
            let mut storage = lsm_storage();
            storage.utxo.backend = backend;
            let error = try_build_node(dir.path(), storage);
            let error = error.err().expect("refused").to_string();
            for part in [
                "the stake is not that of the UTxO set",
                "credentials and 0 pointers differ",
                "`dugite-node mithril-import`",
                &files.display().to_string(),
            ] {
                assert!(error.contains(part), "no {part} in {error}");
            }
            assert!(files.join("tables").exists(), "the files stay");
        }
    }
    assert_eq!(newest_snapshot(new.path()), None);
    std::fs::remove_dir_all(old.path().join("db/haskell-ledger")).unwrap();
    let (slot, utxos) = start_of(old.path()).await;
    assert!(slot == OLD.0 && utxos == old_utxos, "slot {slot}");
}

/// A node that is killed during the import starts again with the whole import. Without the
/// files, it uses nothing of the store that was being filled: it begins with the old store as
/// long as that one is there, and with genesis after that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_killed_import_leaves_no_store_that_a_start_would_use() {
    let (old, old_utxos) = old_database().await;
    to_import(old.path(), NEW.3);
    let empty = database();
    let genesis = start_of(empty.path()).await;
    assert_eq!(genesis.0, 0);

    for step in [
        ImportStep::Verified,
        ImportStep::Wiped,
        ImportStep::Entry(4),
        ImportStep::BeforeStoreSnapshot,
        ImportStep::BeforeLedgerSnapshot,
    ] {
        let run = tempfile::tempdir().unwrap();
        copy_image(old.path(), run.path());
        let [killed, without_files, store] = [(); 3].map(|()| tempfile::tempdir().unwrap());
        {
            let from = run.path().to_path_buf();
            let to = [&killed, &without_files, &store].map(|d| d.path().to_path_buf());
            at_step(step, move || to.iter().for_each(|to| copy_image(&from, to)));
        }
        let imported = begun(start_with_each_output_on_disk(run.path())).await;
        assert_step_was_met();
        assert_eq!((imported.0, imported.1.len()), (NEW.0, 8), "control");

        let half_filled = store_of(store.path());
        assert_eq!(half_filled.exists(), step != ImportStep::Wiped, "{step:?}");
        // The snapshot of the store is saved before the ledger snapshot, never after it.
        let pair = dugite_ledger::state::utxo_store_snapshot_tip(&half_filled, NEW.0).unwrap();
        assert_eq!(
            pair.is_some(),
            step == ImportStep::BeforeLedgerSnapshot,
            "{step:?}"
        );
        assert_eq!(newest_snapshot(store.path()), Some(OLD.0), "{step:?}");
        if matches!(step, ImportStep::Entry(_) | ImportStep::BeforeStoreSnapshot) {
            assert!(
                UtxoStore::open(&half_filled).unwrap().holds_entries(),
                "control, {step:?}: outputs are on disk"
            );
        }

        assert!(start_of(killed.path()).await == imported, "{step:?}");

        std::fs::remove_dir_all(without_files.path().join("db/haskell-ledger")).unwrap();
        let (slot, utxos) = start_of(without_files.path()).await;
        if step == ImportStep::Verified {
            assert!(slot == OLD.0 && utxos == old_utxos, "{step:?}: slot {slot}");
        } else {
            assert!(slot == 0 && utxos == genesis.1, "{step:?}: slot {slot}");
        }
    }
}

/// Files that cannot be imported cost the node nothing: every start goes on from its own
/// ledger snapshot and store.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_that_cannot_be_imported_leave_the_old_store() {
    let (old, old_utxos) = old_database().await;
    let good = NEW.3;
    let mut changed = good.to_vec();
    changed[good.len() / 2] ^= 1;
    let mut no_header = good.to_vec();
    no_header[0] = 0x82;

    for (what, tables, right_checksum) in [
        ("a changed byte", &changed[..], false),
        ("cut short", &good[..good.len() - 10], false),
        (
            "cut short, with the checksum of that",
            &good[..good.len() - 10],
            true,
        ),
        (
            "another header, with the checksum of that",
            &no_header[..],
            true,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        copy_image(old.path(), dir.path());
        let files = to_import(dir.path(), if right_checksum { tables } else { good });
        std::fs::write(files.join("tables"), tables).unwrap();
        for _ in 0..2 {
            let (slot, utxos) = start_of(dir.path()).await;
            assert!(slot == OLD.0 && utxos == old_utxos, "{what}: slot {slot}");
        }
        // Control: with the right files it is imported.
        to_import(dir.path(), good);
        assert_eq!(start_of(dir.path()).await.0, NEW.0, "{what}");
    }

    let dir = tempfile::tempdir().unwrap();
    copy_image(old.path(), dir.path());
    let meta = to_import(dir.path(), good).join("meta");
    let text = std::fs::read_to_string(&meta).unwrap();
    let other = text.replace(r#""tablesCodecVersion":1"#, r#""tablesCodecVersion":2"#);
    assert_ne!(other, text);
    std::fs::write(&meta, other).unwrap();
    assert_eq!(start_of(dir.path()).await.0, OLD.0);
}

/// A store that someone holds, from before the start or from after the files were checked, is
/// not wiped. The start stops, and the next one imports.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_store_is_not_wiped_by_the_import() {
    let (old, old_utxos) = old_database().await;
    to_import(old.path(), NEW.3);
    for during in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        copy_image(old.path(), dir.path());
        let store = store_of(dir.path());
        // The copy has no lock file, and only one that is there can be held.
        drop(UtxoStore::open(&store).unwrap());

        let holder: Rc<RefCell<Option<UtxoStoreLock>>> = Rc::default();
        let hold = {
            let (holder, store) = (holder.clone(), store.clone());
            move || *holder.borrow_mut() = UtxoStore::hold_lock(&store).unwrap()
        };
        if during {
            at_step(ImportStep::Verified, hold);
        } else {
            hold();
        }
        let error = start(dir.path()).err().expect("refused").to_string();
        assert_step_was_met();
        assert!(holder.borrow().is_some(), "control: the store was held");
        assert!(error.contains("is locked by another process"), "{error}");
        assert!(error.contains("Nothing was changed"), "{error}");
        holder.borrow_mut().take();

        let kept = tempfile::tempdir().unwrap();
        copy_image(dir.path(), kept.path());
        std::fs::remove_dir_all(kept.path().join("db/haskell-ledger")).unwrap();
        let (slot, utxos) = start_of(kept.path()).await;
        assert!(slot == OLD.0 && utxos == old_utxos, "slot {slot}");
        assert_eq!(start_of(dir.path()).await.0, NEW.0);
    }
}

/// A state older than a ledger snapshot of the node is not imported: it would cost the node
/// what it has done since. The files stay. When no snapshot of the node can be used, the start
/// stops rather than replay from genesis, and without those snapshots the import is made.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_import_never_replaces_a_newer_ledger_snapshot() {
    let dir = database();
    to_import(dir.path(), NEW.3);
    let imported = start_of(dir.path()).await;
    assert_eq!(imported.0, NEW.0, "control");

    let (tables, entries) = tables_with_the_stake_of(OLD.3, 2);
    let files = files_at(dir.path(), OLD.0);
    write_snapshot(&files, OLD.2, &tables);
    for _ in 0..2 {
        assert!(start_of(dir.path()).await == imported);
        assert!(files.join("tables").exists());
    }

    // Its pair is gone. The start sets the snapshot aside, so that the next one has none.
    std::fs::remove_dir_all(store_of(dir.path())).unwrap();
    let error = start(dir.path()).err().expect("refused").to_string();
    assert!(error.contains("would replay from genesis"), "{error}");
    let folder = files.parent().unwrap().display().to_string();
    assert!(error.contains(&folder), "{error}");
    let (slot, utxos) = start_of(dir.path()).await;
    assert_eq!((slot, utxos.len()), (OLD.0, entries));
}

/// An operator comes from dugite 2.8.0 (snapshot version 38), whose import of the state failed:
/// it kept the files, replayed the blocks and saved ledger snapshots later than the state. This
/// version cannot load those, so they are no progress to keep, and the state is imported.
/// (`mithril-import` deletes the ledger snapshots, so after it there are none.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_later_snapshot_of_another_version_does_not_stop_the_import() {
    let dir = database();
    to_import(dir.path(), NEW.3);
    assert_eq!(start_of(dir.path()).await.0, NEW.0, "control");
    let db = dir.path().join("db");
    let (mut named, mut latest) = (0, 0);
    for entry in std::fs::read_dir(&db).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if !name.starts_with("ledger-snapshot") {
            continue;
        }
        if name.ends_with(".bin") {
            *(if name == super::start_point::LATEST_SNAPSHOT {
                &mut latest
            } else {
                &mut named
            }) += 1;
            let mut bytes = std::fs::read(&path).unwrap();
            bytes[4] = 38;
            std::fs::write(&path, bytes).unwrap();
        } else if name.ends_with(".meta.json") {
            let mut meta: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            meta["snapshot_version"] = 38.into();
            std::fs::write(&path, serde_json::to_vec(&meta).unwrap()).unwrap();
        }
    }
    assert!(named > 0 && latest == 1, "control: {named} and {latest}");

    let (tables, entries) = tables_with_the_stake_of(OLD.3, 2);
    write_snapshot(&files_at(dir.path(), OLD.0), OLD.2, &tables);
    // The first start imports, and the second one starts from what that saved.
    for _ in 0..2 {
        let (slot, utxos) = start_of(dir.path()).await;
        assert_eq!((slot, utxos.len()), (OLD.0, entries));
        assert!(!db.join("haskell-ledger").exists());
    }
}

/// A state whose block is not among the stored ones is refused before the store is wiped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_state_newer_than_the_stored_blocks_leaves_the_old_store() {
    let (dir, old_utxos) = started_from_old(database_up_to(OLD.0)).await;
    let files = to_import(dir.path(), NEW.3);
    for _ in 0..2 {
        let error = start(dir.path()).err().expect("refused").to_string();
        assert!(error.contains(&files.display().to_string()), "{error}");
        assert!(error.contains("The node cannot start from it"), "{error}");
    }
    std::fs::remove_dir_all(dir.path().join("db/haskell-ledger")).unwrap();
    let (slot, utxos) = start_of(dir.path()).await;
    assert!(slot == OLD.0 && utxos == old_utxos, "slot {slot}");
}

/// The folder cannot be renamed. Where the start sees it before the import, nothing is
/// imported or wiped; where only after it, the start stops all the same, and the imported
/// state is there once the folder is deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_that_cannot_be_renamed_stops_the_start() {
    use super::start_point::{tests_failed_read, MITHRIL_STATE_DONE, MITHRIL_STATE_TRIED};
    let (old, old_utxos) = old_database().await;
    to_import(old.path(), NEW.3);
    for (name, says, without) in [
        (MITHRIL_STATE_TRIED, "Nothing was imported", OLD.0),
        (MITHRIL_STATE_DONE, "Delete the folder", NEW.0),
    ] {
        let dir = tempfile::tempdir().unwrap();
        copy_image(old.path(), dir.path());
        let db = dir.path().join("db");
        let folder = db.join("haskell-ledger");
        tests_failed_read::arm(&db.join(name), libc::EBUSY, 0);
        let error = start(dir.path()).err().expect("refused").to_string();
        assert!(!tests_failed_read::disarm(), "control: {name}");
        assert!(error.contains(says), "{error}");
        assert!(error.contains(&folder.display().to_string()), "{error}");
        assert!(folder.exists(), "{name}");
        assert_eq!(newest_snapshot(dir.path()), Some(without), "{name}");

        // Once it can be renamed, the import is made, for the second time or not.
        let again = tempfile::tempdir().unwrap();
        copy_image(dir.path(), again.path());
        assert_eq!(start_of(again.path()).await.0, NEW.0, "{name}");
        assert!(!again.path().join("db/haskell-ledger").exists(), "{name}");

        std::fs::remove_dir_all(&folder).unwrap();
        let (slot, utxos) = start_of(dir.path()).await;
        assert_eq!(slot, without, "{name}");
        assert_eq!(utxos == old_utxos, without == OLD.0, "{name}");
    }
}

/// The names the folder has besides its own: a start gives it back its name where one was
/// killed while it tried to rename it, and never imports one that is done.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_left_under_another_name_is_restored_or_deleted() {
    use super::start_point::{MITHRIL_STATE_DONE, MITHRIL_STATE_TRIED};
    let (old, _) = old_database().await;
    to_import(old.path(), NEW.3);
    for (name, slot) in [(MITHRIL_STATE_TRIED, NEW.0), (MITHRIL_STATE_DONE, OLD.0)] {
        let dir = tempfile::tempdir().unwrap();
        copy_image(old.path(), dir.path());
        let db = dir.path().join("db");
        std::fs::rename(db.join("haskell-ledger"), db.join(name)).unwrap();
        assert_eq!(start_of(dir.path()).await.0, slot, "{name}");
        for name in ["haskell-ledger", MITHRIL_STATE_TRIED, MITHRIL_STATE_DONE] {
            assert!(!db.join(name).exists(), "{name}");
        }
    }
}

/// The tables file is cut short or changed after its checksum was compared. The start stops
/// with an error that names it. The next one sees that the checksum is wrong: it goes on from the
/// node's own ledger snapshot if that still has its store, and stops too if it does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tables_file_that_changes_while_it_is_read_stops_the_start() {
    use std::io::{Read, Seek, SeekFrom, Write};
    const READ_SIZE: u64 = dugite_serialization::mempack::reader::READ_SIZE as u64;
    let (old, _) = old_database().await;
    // Longer than what is read at once.
    let tables = tables_with_the_stake_of(NEW.3, 130).0;
    assert!(tables.len() as u64 > 3 * READ_SIZE, "{}", tables.len());
    to_import(old.path(), &tables);

    let cut: fn(PathBuf) = |path| {
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_len(3 * READ_SIZE / 2).unwrap();
    };
    let change: fn(PathBuf) = |path| {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        let mut byte = [0];
        file.seek(SeekFrom::Start(5 * READ_SIZE / 2)).unwrap();
        file.read_exact(&mut byte).unwrap();
        file.seek(SeekFrom::Start(5 * READ_SIZE / 2)).unwrap();
        file.write_all(&[byte[0] ^ 1]).unwrap();
    };
    let cases = [
        (ImportStep::Verified, cut, "become shorter", Some(OLD.0)),
        (ImportStep::Verified, change, "has changed", Some(OLD.0)),
        (ImportStep::Entry(10), cut, "become shorter", None),
        (ImportStep::Entry(10), change, "has changed", None),
    ];
    for (step, damage, says, next) in cases {
        let dir = tempfile::tempdir().unwrap();
        copy_image(old.path(), dir.path());
        let path = files_at(dir.path(), NEW.0).join("tables");
        {
            let path = path.clone();
            at_step(step, move || damage(path));
        }
        let mut storage = lsm_storage();
        storage.utxo.memtable_size_mb = 1;
        let error = try_build_node(dir.path(), storage);
        let error = error.err().expect("refused").to_string();
        assert_step_was_met();
        assert!(error.contains(says), "{step:?}: {error}");
        assert!(error.contains(&path.display().to_string()), "{error}");
        if let Some(own) = next {
            assert_eq!(start_of(dir.path()).await.0, own, "{step:?}, {says}");
        } else {
            for _ in 0..2 {
                assert_stops_at_the_files(dir.path(), "checksum mismatch");
            }
        }
    }
}

/// The start stops at the files of [`NEW`], says why and what to do, and leaves them there.
#[track_caller]
fn assert_stops_at_the_files(dir: &Path, reason: &str) {
    let folder = dir.join("db/haskell-ledger");
    let files = folder.join(NEW.0.to_string());
    let error = start(dir).err().expect("refused").to_string();
    for part in [
        reason,
        &files.display().to_string(),
        "`dugite-node mithril-import`",
        &format!("delete the folder {} and restart", folder.display()),
    ] {
        assert!(error.contains(part), "no {part} in {error}");
    }
    assert!(files.exists(), "{reason}");
}

/// Files of an import that were never whole stop every start of a node without a ledger snapshot
/// of its own. They never stop one that has such a snapshot, older than the import or newer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn damaged_files_stop_only_a_node_without_a_snapshot_of_its_own() {
    let (older, _) = old_database().await;
    let newer = database();
    to_import(newer.path(), NEW.3);
    assert_eq!(start_of(newer.path()).await.0, NEW.0, "control");

    fn change(file: PathBuf) {
        let mut bytes = std::fs::read(&file).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 1;
        std::fs::write(file, bytes).unwrap();
    }
    let change_state: fn(&Path) = |files| change(files.join("state"));
    let change_tables: fn(&Path) = |files| change(files.join("tables"));
    let no_checksum: fn(&Path) = |files| std::fs::remove_file(files.join("meta")).unwrap();
    let no_tables: fn(&Path) = |files| std::fs::remove_file(files.join("tables")).unwrap();
    let undecodable: fn(&Path) = |files| write_snapshot(files, b"\xff", NEW.3);
    for (damage, reason) in [
        (change_state, "checksum mismatch"),
        (change_tables, "checksum mismatch"),
        (no_checksum, "reading snapshot meta at"),
        (no_tables, "checksum mismatch"),
        (undecodable, "Failed to decode Haskell ExtLedgerState"),
    ] {
        let dir = database();
        damage(&to_import(dir.path(), NEW.3));
        for _ in 0..2 {
            assert_stops_at_the_files(dir.path(), reason);
        }
        assert_eq!(newest_snapshot(dir.path()), None, "{reason}");

        // Both ways out that the error names.
        let replay = tempfile::tempdir().unwrap();
        copy_image(dir.path(), replay.path());
        std::fs::remove_dir_all(replay.path().join("db/haskell-ledger")).unwrap();
        assert_eq!(start_of(replay.path()).await.0, 0, "{reason}");
        to_import(dir.path(), NEW.3);
        assert_eq!(start_of(dir.path()).await.0, NEW.0, "{reason}");

        for (own, files_of, slot) in [(&older, NEW, OLD.0), (&newer, OLD, NEW.0)] {
            let dir = tempfile::tempdir().unwrap();
            copy_image(own.path(), dir.path());
            let files = files_at(dir.path(), files_of.0);
            write_snapshot(&files, files_of.2, files_of.3);
            damage(&files);
            for _ in 0..2 {
                assert_eq!(start_of(dir.path()).await.0, slot, "{reason}");
            }
            assert!(files.exists(), "{reason}");
        }
    }
}

/// A folder without a ledger state in it is no import. The start goes on, and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_without_an_import_is_named_in_a_warning() {
    let _one = super::forge_clock_tests::one_log_test_at_a_time().await;
    let (logs, _guard) = super::forge_clock_tests::capture_logs();
    let dir = database();
    let folder = dir.path().join("db/haskell-ledger");
    let said = || logs.lines_with("holds no Mithril import");
    assert_eq!(start_of(dir.path()).await.0, 0);
    assert_eq!(said().len(), 0, "without the folder");
    std::fs::create_dir_all(folder.join("not-a-slot")).unwrap();
    assert_eq!(start_of(dir.path()).await.0, 0);
    let said = said();
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("WARN"), "{said:?}");
    let name = folder.display().to_string();
    assert!(said[0].contains(&name), "{said:?}");

    // An import leaves no folder behind that a later start would warn of.
    std::fs::remove_dir_all(&folder).unwrap();
    to_import(dir.path(), NEW.3);
    for _ in 0..2 {
        assert_eq!(start_of(dir.path()).await.0, NEW.0);
        assert!(!folder.exists());
    }
    assert_eq!(logs.lines_with("holds no Mithril import").len(), 1);
}

/// The disk fails after the folder of an imported state was renamed. The start stops, and does
/// not tell the operator to delete a folder that is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_error_after_the_import_does_not_name_a_folder_that_is_gone() {
    use super::start_point::{tests_failed_read, MITHRIL_STATE_TRIED};
    let dir = database();
    to_import(dir.path(), NEW.3);
    let db = dir.path().join("db");
    let folder = db.join("haskell-ledger");
    {
        // A folder of that name is renamed to `haskell-ledger` after the import.
        let (tried, folder) = (db.join(MITHRIL_STATE_TRIED), folder.clone());
        at_step(ImportStep::BeforeLedgerSnapshot, move || {
            std::fs::create_dir(&tried).unwrap();
            tests_failed_read::arm(&folder, libc::EIO, 0);
        });
    }
    let error = start(dir.path()).err().expect("refused").to_string();
    assert_step_was_met();
    assert!(!tests_failed_read::disarm(), "control");
    assert!(!folder.exists(), "control");
    assert!(error.contains("is imported and saved"), "{error}");
    assert!(error.contains("is gone already"), "{error}");
    assert!(!error.contains("Delete the folder"), "{error}");
    assert_eq!(start_of(dir.path()).await.0, NEW.0);
}
