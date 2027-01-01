//! A process that is killed in the middle of its merges, again and again, and what
//! the store then holds.

#![cfg(unix)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use dugite_lsm::{Key, LsmConfig, LsmTree, Value};

const DB: &str = "DUGITE_LSM_KILL_TEST_DB";
/// What it says after each batch.
const WRITTEN: &str = "written";
/// Holds the number of the last batch. It is in the batch, so a flush has both.
const COUNTER: [u8; 5] = [0xff; 5];

type Contents = BTreeMap<Vec<u8>, Vec<u8>>;
type Batch = (Vec<(Key, Value)>, Vec<Key>);

fn config() -> LsmConfig {
    LsmConfig {
        // Many flushes, so that there are three levels and more: the merges of the upper
        // ones must keep the tombstones of keys that the last one holds.
        memtable_size: 6_000,
        block_cache_size: 1024 * 1024,
        page_size: 4096,
        // So that a merge is hardly ever done when the next flush comes.
        merge_work_per_write: 1,
        ..LsmConfig::default()
    }
}

fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Batch `n`: always the same one. Keys are written, replaced and deleted.
fn batch(n: u32) -> Batch {
    let at = |i: u64| mix(u64::from(n) * 64 + i);
    let key = |r: u64| Key::from(((r % 6_000) as u32).to_be_bytes());
    let mut inserts: Vec<_> = (0..12)
        .map(|i| {
            let size = (at(i) >> 40) as usize % 200;
            (key(at(i)), Value::new(vec![n as u8; size]))
        })
        .collect();
    inserts.push((Key::from(COUNTER), Value::from(n.to_be_bytes())));
    (inserts, (20..28).map(|i| key(at(i))).collect())
}

fn apply(model: &mut Contents, n: u32) {
    let (inserts, deletes) = batch(n);
    for (key, value) in inserts {
        model.insert(key.as_ref().to_vec(), value.as_ref().to_vec());
    }
    for key in deletes {
        model.remove(key.as_ref());
    }
}

fn contents(tree: &LsmTree) -> Contents {
    tree.range(&Key::from([]), &Key::from([0xff; 6]))
        .unwrap()
        .map(|(k, v)| (k.as_ref().to_vec(), v.as_ref().to_vec()))
        .collect()
}

fn last_batch(contents: &Contents) -> u32 {
    contents
        .get(COUNTER.as_slice())
        .map_or(0, |n| u32::from_be_bytes(n[..].try_into().unwrap()))
}

/// What the killed process does; nothing when this is run as a test.
#[test]
fn write_until_killed() {
    let Some(db) = std::env::var_os(DB) else {
        return;
    };
    let mut tree = LsmTree::open(&db, config()).unwrap();
    let last = last_batch(&contents(&tree));
    for n in last + 1.. {
        let (inserts, deletes) = batch(n);
        tree.apply_batch(&inserts, &deletes).unwrap();
        println!("{WRITTEN}");
        if n % 40 == 0 {
            tree.save_snapshot("s", &n.to_string()).unwrap();
        }
    }
}

fn run_ids(dir: &Path) -> BTreeSet<String> {
    let names = std::fs::read_dir(dir).unwrap();
    names
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter_map(|name| name.strip_suffix(".data").map(str::to_string))
        .collect()
}

#[test]
fn a_store_killed_in_its_merges_is_whole() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    let (mut model, mut done) = (Contents::new(), 0);
    let (mut unfinished, mut restored) = (0, 0);
    for kill in 0..40u64 {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "write_until_killed", "--nocapture"])
            .env(DB, &db)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // After so many batches, and not after a time: how far it gets must not depend
        // on how busy the machine is.
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let batches = 1 + mix(kill) as usize % 60;
        let written = lines
            .by_ref()
            .filter(|line| line.as_ref().unwrap().ends_with(WRITTEN))
            .take(batches)
            .count();
        assert_eq!(written, batches);
        std::thread::sleep(Duration::from_micros(mix(kill + 100) % 20_000));
        // SIGKILL.
        child.kill().unwrap();
        let status = child.wait().unwrap();
        assert!(status.code().is_none(), "it ended by itself: {status}");

        let before = run_ids(&db.join("active"));
        let mut tree = LsmTree::open(&db, config()).unwrap();
        // Runs no manifest names: what a merge or a flush had written so far, or had
        // not deleted yet.
        unfinished += usize::from(run_ids(&db.join("active")) != before);
        let now = contents(&tree);
        let last = last_batch(&now);
        assert!(
            last >= done,
            "kill {kill}: back from batch {done} to {last}"
        );
        while done < last {
            done += 1;
            apply(&mut model, done);
        }
        assert!(now == model, "kill {kill}: not the store of batch {last}");

        if kill % 4 == 3 && tree.list_snapshots() == ["s"] {
            let at: u32 = tree.snapshot_label("s").unwrap().parse().unwrap();
            tree.restore_from_snapshot("s").unwrap();
            let mut then = Contents::new();
            (1..=at).for_each(|n| apply(&mut then, n));
            assert!(contents(&tree) == then, "kill {kill}: not snapshot {at}");
            (model, done) = (then, at);
            restored += 1;
        }
    }
    println!("{done} batches, {unfinished} kills left runs without a name, {restored} restores");
    assert!(
        unfinished >= 5,
        "only {unfinished} kills hit a merge or a flush"
    );
    assert!(restored >= 3, "only {restored} snapshots were restored");
    // Enough for merges above the last level, which must keep their tombstones, to be
    // completed: with half as many batches between two kills one that drops them was
    // noticed in 3 of 8 runs, with these in each.
    assert!(done >= 400, "only {done} batches");
}
