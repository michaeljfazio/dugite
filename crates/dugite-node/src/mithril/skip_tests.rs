//! `--skip-if-present`: which database counts as present, and what an interrupted import leaves.

use super::tests::{first_preprod_blocks, unknown_network};
use super::*;

/// The network of [`unknown_network`].
const MAGIC: u64 = 0xdead;

/// An import that is not skipped gets this far, and ends before any network access.
const GOES_ON: &str = "No Mithril genesis verification key";

async fn import(database_path: &Path, skip_if_present: bool, temp_dir: Option<&Path>) -> String {
    let import = import_snapshot(Import {
        skip_if_present,
        temp_dir,
        ..unknown_network(database_path)
    });
    match import.await {
        Ok(()) => "skipped".to_string(),
        Err(e) => format!("{e:#}"),
    }
}

fn write(path: &Path, data: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}

/// A database that a node has used, of the network `MAGIC`.
fn used_database(db: &Path) {
    let first = &first_preprod_blocks()[0];
    write(&db.join("protocolMagicId"), MAGIC.to_string().as_bytes());
    write(&db.join("immutable/00000.chunk"), first);
    write(&db.join("immutable/00007.chunk"), b"old");
    write(&db.join("immutable/clean"), b"old");
    write(&db.join("ledger-snapshot.bin"), b"old");
    write(&db.join("utxo-store/active/run"), b"old");
    write(&db.join("haskell-ledger/10/state"), b"old");
}

/// The unpacked files of a download.
fn download(target: &Path) {
    write(
        &target.join("immutable/00000.chunk"),
        &first_preprod_blocks()[0],
    );
    write(&target.join("immutable/00001.chunk"), b"new");
    write(&target.join("ledger/20/state"), b"new");
}

fn replace(db: &Path, target: &Path, rename_works: bool) -> Result<()> {
    put_in_place(db, MAGIC, target, true, false, true, |from, to| {
        if rename_works {
            fs::rename(from, to)
        } else {
            Err(std::io::Error::from(std::io::ErrorKind::CrossesDevices))
        }
    })
}

/// The files below `dir`, but not the lock file.
fn files(dir: &Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path));
        } else if path.file_name().unwrap() != "lock" {
            let data = fs::read(&path).unwrap();
            found.push((path, data));
        }
    }
    found.sort();
    found
}

#[tokio::test]
async fn a_database_without_blocks_is_imported() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    let marked = dir.path().join("marked");
    write(&marked.join("protocolMagicId"), b"57005");
    let no_block_yet = dir.path().join("no-block-yet");
    write(&no_block_yet.join("immutable/00000.chunk"), b"");
    for db in [&missing, &marked, &no_block_yet] {
        for skip in [true, false] {
            let end = import(db, skip, None).await;
            assert!(end.contains(GOES_ON), "{}, {skip}: {end}", db.display());
        }
    }
}

/// A database with blocks is left as it is, whoever wrote them: every one from before there was
/// a mark is without it. Without the option the import goes on, as it always did.
#[tokio::test]
async fn a_database_with_blocks_is_skipped_only_with_the_option() {
    let dir = tempfile::tempdir().unwrap();
    let synced = dir.path().join("synced");
    used_database(&synced);
    // As after a kill: there is no clean marker.
    let killed = dir.path().join("killed");
    used_database(&killed);
    fs::remove_file(killed.join("immutable/clean")).unwrap();
    // The node has to say what is wrong with these.
    let damaged = dir.path().join("damaged");
    used_database(&damaged);
    write(&damaged.join("immutable/00000.chunk"), b"\xff");
    let first_chunk_missing = dir.path().join("first-chunk-missing");
    used_database(&first_chunk_missing);
    fs::remove_file(first_chunk_missing.join("immutable/00000.chunk")).unwrap();
    let imported = dir.path().join("imported");
    fs::create_dir(&imported).unwrap();
    let target = dir.path().join("target");
    download(&target);
    replace(&imported, &target, true).unwrap();

    for db in [&synced, &killed, &damaged, &first_chunk_missing, &imported] {
        let before = files(db);
        assert_eq!(import(db, true, None).await, "skipped", "{}", db.display());
        assert!(files(db) == before, "{} was changed", db.display());
        let end = import(db, false, None).await;
        assert!(end.contains(GOES_ON), "{}: {end}", db.display());
        assert!(files(db) == before, "{} was changed", db.display());
    }
}

/// Killed at any point of the replacement, the database is not taken for a whole one: the next
/// import does not skip it, no node starts on it, and that import makes it whole.
#[tokio::test]
async fn an_interrupted_import_is_done_again() {
    for (old_database, rename_works, points) in [
        (true, true, 7),
        (false, true, 7),
        // The two chunk files are copied one by one.
        (true, false, 9),
        (false, false, 9),
    ] {
        let mut looked_whole = 0;
        for n in 0..=points {
            let what = format!("{old_database}, {rename_works}, point {n}");
            let dir = tempfile::tempdir().unwrap();
            let (db, target) = (dir.path().join("db"), dir.path().join("target"));
            fs::create_dir(&db).unwrap();
            if old_database {
                used_database(&db);
            }
            download(&target);
            tests_kill::arm(n);
            let end = replace(&db, &target, rename_works);
            let whole = tests_kill::disarm();
            assert_eq!(whole, n == points, "{what}: {end:?}");
            assert_eq!(whole, end.is_ok(), "{what}: {end:?}");
            assert_eq!(refuse_unfinished_import(&db).is_ok(), whole, "{what}");
            if !whole {
                looked_whole += usize::from(holds_blocks(&db).unwrap());
                let end = import(&db, true, None).await;
                assert!(end.contains(GOES_ON), "{what}: {end}");
                assert!(
                    !db.join("immutable").exists(),
                    "{what}: there is room for the next download"
                );
                refuse_unfinished_import(&db).expect_err("until an import has ended");
                fs::remove_dir_all(&target).unwrap();
                download(&target);
                replace(&db, &target, rename_works).unwrap();
            }

            refuse_unfinished_import(&db).unwrap();
            assert_eq!(import(&db, true, None).await, "skipped", "{what}");
            let mut expected = vec!["haskell-ledger/20/state"];
            if rename_works {
                expected.push("immutable/clean");
            }
            expected.extend([
                "immutable/00000.chunk",
                "immutable/00001.chunk",
                "protocolMagicId",
            ]);
            expected.sort();
            let found = files(&db);
            let found: Vec<_> = found
                .iter()
                .map(|(path, _)| path.strip_prefix(&db).unwrap().to_str().unwrap())
                .collect();
            assert_eq!(found, expected, "{what}");
        }
        assert!(
            looked_whole >= 4,
            "control: without the mark, {looked_whole}"
        );
    }
}

/// The database of another network is refused, not skipped, with blocks or after an import
/// that was interrupted.
#[tokio::test]
async fn the_database_of_another_network_is_not_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let marked = dir.path().join("marked");
    used_database(&marked);
    write(&marked.join("protocolMagicId"), b"1");
    // Its first block, a Byron one, names network magic 1.
    let unmarked = dir.path().join("unmarked");
    used_database(&unmarked);
    fs::remove_file(unmarked.join("protocolMagicId")).unwrap();
    // Killed before the blocks were moved to a directory that was empty: only the marker of the
    // network tells.
    let interrupted = dir.path().join("interrupted");
    fs::create_dir(&interrupted).unwrap();
    let target = dir.path().join("target");
    download(&target);
    tests_kill::arm(1);
    let end = put_in_place(&interrupted, 1, &target, true, false, true, |from, to| {
        fs::rename(from, to)
    });
    assert!(end.is_err() && !tests_kill::disarm(), "control");

    for db in [&marked, &unmarked, &interrupted] {
        let before = files(db);
        for skip in [true, false] {
            let end = import(db, skip, None).await;
            assert!(
                end.contains("network magic 1") && end.contains("57005"),
                "{}, {skip}: {end}",
                db.display()
            );
        }
        assert!(files(db) == before, "{} was changed", db.display());
    }
}

/// An import that is killed while it cleans up is not repeated, and its download goes at the
/// next start, if it is in the database directory. Another folder may be in use elsewhere.
#[tokio::test]
async fn the_download_of_a_killed_import_goes_from_the_database_directory() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    used_database(&db);
    let inside = db.join("mithril-tmp");
    let outside = dir.path().join("mithril-tmp");
    for temp_dir in [inside.as_path(), outside.as_path()] {
        download(&temp_dir.join("cardano-database"));
        write(&temp_dir.join("another-file"), b"kept");
        assert_eq!(import(&db, true, Some(temp_dir)).await, "skipped");
        assert_eq!(
            temp_dir.join("cardano-database").exists(),
            temp_dir == outside
        );
        assert!(temp_dir.join("another-file").exists());
    }
}

/// An archive that should have a ledger state and has none ends the import before the database
/// is changed: its blocks stay, and the next start does not download the chain again.
#[test]
fn an_import_without_the_ledger_state_leaves_the_database_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    used_database(&db);
    let target = dir.path().join("target");
    download(&target);
    fs::remove_dir_all(target.join("ledger")).unwrap();
    let before = files(&db);
    let end = format!("{:#}", replace(&db, &target, true).unwrap_err());
    assert!(end.contains("no ledger/ directory was unpacked"), "{end}");
    assert!(files(&db) == before, "the database was changed");
    refuse_unfinished_import(&db).unwrap();
}

/// Without the marker of the network an interrupted import would not name it. So the import ends
/// there, with nothing replaced, and is done again.
#[test]
fn an_import_that_cannot_mark_the_network_replaces_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    used_database(&db);
    fs::remove_file(db.join("protocolMagicId")).unwrap();
    let target = dir.path().join("target");
    download(&target);
    // The marker is written to this file first.
    let in_the_way = db.join("protocolMagicId.tmp");
    fs::create_dir(&in_the_way).unwrap();
    let before = files(&db);
    let end = put_in_place(&db, 1, &target, true, false, true, |from, to| {
        fs::rename(from, to)
    });
    let end = format!("{:#}", end.unwrap_err());
    assert!(
        end.contains("marking the database for its network"),
        "{end}"
    );
    refuse_unfinished_import(&db).expect_err("the import has to be done again");
    fs::remove_file(db.join(import_marker::UNFINISHED_IMPORT)).unwrap();
    assert!(files(&db) == before, "the database was changed");
    assert!(target.join("immutable/00001.chunk").exists());

    fs::remove_dir(&in_the_way).unwrap();
    put_in_place(&db, 1, &target, true, false, true, |from, to| {
        fs::rename(from, to)
    })
    .expect("control");
    refuse_unfinished_import(&db).unwrap();
}

/// A snapshot that goes on in an era this program does not support does not replace the
/// database, and the import does not end with success.
#[test]
fn an_import_of_an_unsupported_era_replaces_nothing() {
    let _support = dugite_serialization::supported::for_tests::support_up_to_conway();
    let dijkstra = include_bytes!(
        "../../../dugite-serialization/tests/fixtures/preview_dijkstra_block_5003366.cbor"
    );
    for (crc_is_right, refused) in [(true, true), (false, false)] {
        let dir = tempfile::tempdir().unwrap();
        let (db, target) = (dir.path().join("db"), dir.path().join("target"));
        used_database(&db);
        download(&target);
        let crc = |_: usize, block: &[u8]| crc32fast::hash(block) ^ u32::from(!crc_is_right);
        let blocks = [(131_763_848, dijkstra.to_vec())];
        write_test_chunk_with_crc(&target.join("immutable"), 2, &blocks, true, crc);
        let before = (files(&db), files(&target));
        let result = replace(&db, &target, true);
        assert_eq!(result.is_err(), refused, "{result:?}");
        let Err(e) = result else { continue };
        let text = format!("{e:#}");
        for part in [
            "slot 131763848",
            "era tag 8",
            "protocol version 12",
            "was not replaced",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!((files(&db), files(&target)) == before, "a file was changed");
    }
}
