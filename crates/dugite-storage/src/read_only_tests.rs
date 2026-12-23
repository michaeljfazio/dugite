//! A read-only open changes no file, and shows what a repairing open would keep.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use dugite_primitives::hash::Hash32;

use crate::config::{BlockIndexType, ImmutableConfig};
use crate::immutable_db::ImmutableDB;
use crate::immutable_validation::shelley_body_check;
use crate::praos_fixtures::numbered_at;
use crate::ChainDB;

const CHUNK_SIZE: u64 = 100;
/// The size of an index entry; its CRC32 is at byte 12, the hash at 16.
const ENTRY: usize = 56;
/// Chunk 2 has no blocks.
const SLOTS: [u32; 6] = [10, 20, 110, 120, 310, 320];

fn open(root: &Path) -> Result<ChainDB, crate::chain_db::ChainDBError> {
    ChainDB::open_read_only(root, shelley_body_check)
}

fn mmap() -> ImmutableConfig {
    ImmutableConfig {
        index_type: BlockIndexType::Mmap,
        ..ImmutableConfig::default()
    }
}

/// A database after a clean stop, with a hash index on disk. Its blocks are real and
/// each names the one before, except the one at `detached`.
fn database(detached: Option<usize>) -> (tempfile::TempDir, Vec<Hash32>) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("immutable");
    fs::create_dir(&dir).unwrap();
    let mut db = ImmutableDB::open_for_writing_with_config(&dir, &mmap(), CHUNK_SIZE).unwrap();
    let mut hashes = Vec::new();
    let mut parent = Hash32::from_bytes([0x11; 32]);
    for (i, slot) in SLOTS.into_iter().enumerate() {
        let number = u32::try_from(i).unwrap() + 1;
        if detached == Some(i) {
            parent = Hash32::from_bytes([0x77; 32]);
        }
        let block = numbered_at(number, slot, parent);
        db.append_block(slot.into(), number.into(), &block.hash, &block.cbor, false)
            .unwrap();
        parent = block.hash;
        hashes.push(block.hash);
    }
    db.flush().unwrap();
    drop(db);
    (root, hashes)
}

/// Every file under `dir` with its content.
fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut found = BTreeMap::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        if path.is_dir() {
            for (inner, content) in files(&path) {
                found.insert(format!("{name}/{inner}"), content);
            }
        } else {
            found.insert(name, fs::read(&path).unwrap());
        }
    }
    found
}

/// The names of the files that are not the same in both.
fn changed(before: &BTreeMap<String, Vec<u8>>, after: &BTreeMap<String, Vec<u8>>) -> Vec<String> {
    let names: std::collections::BTreeSet<_> = before.keys().chain(after.keys()).collect();
    names
        .into_iter()
        .filter(|name| before.get(*name) != after.get(*name))
        .cloned()
        .collect()
}

fn change(path: &Path, f: impl FnOnce(&mut Vec<u8>)) {
    let mut content = fs::read(path).unwrap();
    f(&mut content);
    fs::write(path, content).unwrap();
}

type Damage = fn(&Path);

/// The damage, whether the chain has a finding for it, and the blocks that are left.
const DAMAGES: [(&str, Damage, bool, usize); 14] = [
    ("none", |_| {}, false, 6),
    (
        "the last block has a wrong byte",
        |d| change(&d.join("00003.chunk"), |c| *c.last_mut().unwrap() ^= 1),
        true,
        5,
    ),
    (
        "bytes after the last block",
        |d| change(&d.join("00003.chunk"), |c| c.extend([0x82; 40])),
        true,
        6,
    ),
    (
        "a torn index entry",
        |d| change(&d.join("00003.secondary"), |c| c.extend([0; 20])),
        true,
        6,
    ),
    (
        "no index of the last chunk",
        |d| fs::remove_file(d.join("00003.secondary")).unwrap(),
        true,
        4,
    ),
    (
        "an empty data file under an index",
        |d| fs::write(d.join("00003.chunk"), b"").unwrap(),
        true,
        4,
    ),
    (
        "an empty chunk at the end",
        |d| fs::write(d.join("00004.chunk"), b"").unwrap(),
        true,
        6,
    ),
    (
        "an old tip.meta",
        |d| change(&d.join("tip.meta"), |c| c[7] ^= 1),
        true,
        6,
    ),
    (
        "no tip.meta",
        |d| fs::remove_file(d.join("tip.meta")).unwrap(),
        false,
        6,
    ),
    (
        "no hash index",
        |d| fs::remove_file(d.join("hash_index.dat")).unwrap(),
        false,
        6,
    ),
    (
        "an unclean stop and a damaged hash index",
        |d| {
            fs::remove_file(d.join("clean")).unwrap();
            change(&d.join("hash_index.dat"), |c| c.truncate(100));
        },
        true,
        6,
    ),
    (
        "no CRC32 of the last blocks",
        |d| {
            change(&d.join("00003.secondary"), |c| {
                c[12..16].fill(0);
                c[ENTRY + 12..ENTRY + 16].fill(0);
            })
        },
        true,
        6,
    ),
    (
        "a good block without a CRC32 before a damaged one",
        |d| {
            change(&d.join("00003.secondary"), |c| c[12..16].fill(0));
            change(&d.join("00003.chunk"), |c| *c.last_mut().unwrap() ^= 1);
        },
        true,
        5,
    ),
    (
        "no record of the slots per chunk",
        |d| fs::remove_file(d.join("chunk_size")).unwrap(),
        true,
        6,
    ),
];

/// Look at the database in `root`, and compare with a repairing open of a copy.
fn look(what: &str, root: &Path, hashes: &[Hash32]) -> (usize, Vec<String>) {
    let copy = tempfile::tempdir().unwrap();
    for (name, content) in files(&root.join("immutable")) {
        fs::write(copy.path().join(name), content).unwrap();
    }
    let before = files(root);
    let db = open(root).unwrap();
    let findings = db.immutable_findings().to_vec();
    let seen: Vec<_> = hashes.iter().map(|h| db.get_block(h).unwrap()).collect();
    let tip = db.get_tip();
    drop(db);
    assert_eq!(
        changed(&before, &files(root)),
        Vec::<String>::new(),
        "{what}"
    );

    let kept = ImmutableDB::open_with_config(copy.path(), &mmap()).unwrap();
    let repaired: Vec<_> = hashes.iter().map(|h| kept.get_block(h)).collect();
    assert!(seen == repaired, "{what}: other blocks than after a repair");
    assert_eq!(
        tip.point.slot().map(|s| s.0),
        Some(kept.tip_slot()),
        "{what}"
    );
    assert_eq!(tip.point.hash(), Some(&kept.tip_hash()), "{what}");
    assert_eq!(tip.block_number.0, kept.tip_block_no(), "{what}");
    (seen.iter().flatten().count(), findings)
}

#[test]
fn a_read_only_open_changes_nothing() {
    for (what, damage, found, blocks) in DAMAGES {
        for with_lock_file in [false, true] {
            let (root, hashes) = database(None);
            if with_lock_file {
                fs::write(root.path().join("lock"), b"4242").unwrap();
            }
            damage(&root.path().join("immutable"));
            let (left, findings) = look(what, root.path(), &hashes);
            assert_eq!(left, blocks, "{what}");
            assert_eq!(!findings.is_empty(), found, "{what}: {findings:?}");
        }
    }
}

/// The last chunk is whole, but its first block does not follow the chain.
#[test]
fn a_read_only_open_leaves_a_detached_last_chunk_in_place() {
    let (root, hashes) = database(Some(4));
    let (left, findings) = look("a detached last chunk", root.path(), &hashes);
    assert_eq!(left, 4);
    assert!(
        findings[0].contains("does not follow the chain"),
        "{findings:?}"
    );
}

#[test]
fn a_fault_below_the_last_chunk_is_an_error_and_changes_nothing() {
    let (detached, _) = database(Some(2));
    let (no_index, _) = database(None);
    fs::remove_file(no_index.path().join("immutable/00001.secondary")).unwrap();
    for root in [detached, no_index] {
        let before = files(root.path());
        assert!(open(root.path()).is_err());
        assert_eq!(changed(&before, &files(root.path())), Vec::<String>::new());
    }
}

/// The tip after the next start of a node, on a copy.
fn tip_after_a_start(root: &Path) -> u64 {
    let copy = tempfile::tempdir().unwrap();
    for (name, content) in files(&root.join("immutable")) {
        fs::write(copy.path().join(name), content).unwrap();
    }
    ImmutableDB::open_for_writing(copy.path(), CHUNK_SIZE)
        .unwrap()
        .tip_slot()
}

/// A node was killed, and a block below the last chunk is damaged where its index does
/// not show it. The next start cuts the chain there.
#[test]
fn a_database_that_was_not_closed_is_a_finding() {
    let (root, _) = database(None);
    let immutable = root.path().join("immutable");
    // In the issuer's key: a wrong parent hash would show without that check.
    change(&immutable.join("00001.chunk"), |c| c[60] ^= 1);
    fs::remove_file(immutable.join("clean")).unwrap();

    let db = open(root.path()).unwrap();
    let tip = db.get_tip().point.slot().unwrap().0;
    let [finding] = db.immutable_findings() else {
        panic!("{:?}", db.immutable_findings());
    };
    assert!(finding.contains("was not closed cleanly"), "{finding}");
    assert!(finding.contains("the tip may change"), "{finding}");
    assert_eq!((tip, tip_after_a_start(root.path())), (320, 20));

    // The marker of an older version does not count either.
    fs::write(immutable.join("clean"), b"1").unwrap();
    drop(db);
    let db = open(root.path()).unwrap();
    assert_eq!(db.immutable_findings().len(), 1);
}

/// After a clean stop, a node compares the index of the last chunk with its blocks, and
/// checks them all when it differs.
#[test]
fn a_wrong_index_entry_of_the_last_chunk_is_a_finding() {
    let (root, _) = database(None);
    let index = root.path().join("immutable/00003.secondary");
    assert!(open(root.path()).unwrap().immutable_findings().is_empty());
    // The hash of the first block: its bytes and their CRC32 are right.
    change(&index, |c| c[16] ^= 1);
    let before = files(root.path());
    let db = open(root.path()).unwrap();
    let [finding] = db.immutable_findings() else {
        panic!("{:?}", db.immutable_findings());
    };
    assert!(finding.contains("index of the last chunk"), "{finding}");
    drop(db);
    assert_eq!(changed(&before, &files(root.path())), Vec::<String>::new());
}

/// The last chunk is left out, and then the one before it is the last: that is the one
/// a node compares.
#[test]
fn the_chunk_that_becomes_the_last_is_compared() {
    let (root, _) = database(None);
    let immutable = root.path().join("immutable");
    fs::remove_file(immutable.join("00003.secondary")).unwrap();
    let findings = |root: &Path| open(root).unwrap().immutable_findings().to_vec();
    // The chunk without an index, the empty one before it, and the tip that was left out.
    let before = findings(root.path());
    assert_eq!(before.len(), 3, "{before:?}");
    assert!(
        !before.iter().any(|f| f.contains("index of the last chunk")),
        "{before:?}"
    );
    change(&immutable.join("00001.secondary"), |c| c[16] ^= 1);
    let mut found = findings(root.path());
    found.retain(|f| !before.contains(f));
    let [finding] = &found[..] else {
        panic!("{found:?}");
    };
    assert!(finding.contains("index of the last chunk"), "{finding}");
}

/// The lock file names the last node. A tool that only reads has the lock as well, and
/// that pid may be anybody's by then.
#[test]
fn a_refused_open_does_not_call_the_pid_the_holder() {
    let (root, _) = database(None);
    fs::write(root.path().join("lock"), b"4242").unwrap();
    let looking = open(root.path()).unwrap();
    assert!(looking.is_locked());
    let refused = crate::db_lock::DbDirLock::acquire(root.path())
        .err()
        .expect("a node is refused")
        .to_string();
    for part in ["last node started there (pid 4242)", "db info", "unrelated"] {
        assert!(refused.contains(part), "{part}: {refused}");
    }
    // Two that only read do not disturb each other.
    assert!(open(root.path()).unwrap().is_locked());
}

/// While a node has the database, it is not opened, and while it is looked at, no
/// node opens it.
#[test]
fn a_read_only_open_respects_the_lock_and_holds_it() {
    let (root, _) = database(None);
    let node = crate::db_lock::DbDirLock::acquire(root.path()).unwrap();
    assert!(open(root.path()).is_err());
    drop(node);
    let looking = open(root.path()).unwrap();
    assert!(crate::db_lock::DbDirLock::acquire(root.path()).is_err());
    drop(looking);
    crate::db_lock::DbDirLock::acquire(root.path()).unwrap();
}
