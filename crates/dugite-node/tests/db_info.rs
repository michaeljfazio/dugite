//! `dugite-node db info` on a damaged database: it says what is damaged and leaves
//! every file as it is.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use dugite_primitives::hash::Hash32;
use dugite_storage::immutable_db::ImmutableDB;

fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.path().is_file())
        .map(|entry| {
            let name = entry.file_name().into_string().unwrap();
            (name, std::fs::read(entry.path()).unwrap())
        })
        .collect()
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

fn db_info(db: &Path) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_dugite-node"))
        .args(["db", "info", "--database-path"])
        .arg(db)
        .output()
        .expect("the node binary");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success(), "{text}");
    text
}

#[test]
fn db_info_reports_damage_and_changes_nothing() {
    let root = tempfile::tempdir().unwrap();
    let immutable = root.path().join("immutable");
    std::fs::create_dir(&immutable).unwrap();
    let mut db = ImmutableDB::open_for_writing(&immutable, 100).unwrap();
    for n in 1..=3u8 {
        let hash = Hash32::from_bytes([n; 32]);
        db.append_block(u64::from(n) * 10, n.into(), &hash, &[0x82, n, n, n], false)
            .unwrap();
    }
    db.flush().unwrap();
    drop(db);
    let text = db_info(root.path());
    assert!(!text.contains("Found:"), "control: {text}");
    assert!(text.contains("Tip slot:           30"), "{text}");
    // It does not read that store, so it gives no number.
    assert!(text.contains("Block count:        not read"), "{text}");
    assert!(text.contains("no lock file"), "{text}");
    std::fs::write(root.path().join("lock"), b"").unwrap();
    assert!(!db_info(root.path()).contains("no lock file"));

    // The last block has a wrong byte.
    let chunk = immutable.join("00000.chunk");
    let mut content = std::fs::read(&chunk).unwrap();
    *content.last_mut().unwrap() ^= 1;
    std::fs::write(&chunk, content).unwrap();
    let before = (files(root.path()), files(&immutable));

    let text = db_info(root.path());
    assert!(text.contains("Found:"), "{text}");
    assert!(text.contains("good up to its block 2"), "{text}");
    assert!(text.contains("Tip slot:           20"), "{text}");
    let none = Vec::<String>::new();
    assert_eq!(changed(&before.0, &files(root.path())), none);
    assert_eq!(changed(&before.1, &files(&immutable)), none);

    std::fs::remove_file(immutable.join("clean")).unwrap();
    let text = db_info(root.path());
    assert!(text.contains("was not closed cleanly"), "{text}");
}
