//! Dumps of refused blocks: what a peer can make them use of the disk is limited, and
//! the node does not depend on them.

use super::body_binding_tests::{honest_and_substituted, point};
use super::client_error_tests::Log;
use super::era_tag_tests::Harness;
use super::failure_dump::{
    dump, dump_if_requested, report, wait_until_idle, NotDumped, Refused, DISK_HANGS, MAX_DUMPS,
    MAX_DUMP_BYTES,
};
use super::fetch_test_net::{chain, Net, OUR_LEN, SOON, US};
use crate::child_test;
use dugite_network::protocol::blockfetch::BlockFetchMessage::{
    MsgBatchDone, MsgBlock, MsgStartBatch,
};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash32};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

const KINDS: [Refused; 2] = [Refused::Undecodable, Refused::BodyMismatch];

fn hash_of(i: usize) -> Hash32 {
    blake2b_256(&i.to_be_bytes())
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn fill(dir: &Path, prefix: &str, count: usize) {
    std::fs::create_dir_all(dir).unwrap();
    for i in 0..count {
        std::fs::write(dir.join(format!("{prefix}{i}.cbor")), b"earlier").unwrap();
    }
}

/// Each kind has its places, and the files of an earlier run take them too, whatever
/// their version called them.
#[test]
fn files_of_earlier_runs_count_and_only_for_their_kind() {
    let dir = tempfile::tempdir().unwrap();
    fill(dir.path(), "decode_fail_17000000000_", MAX_DUMPS);
    let undecodable = |i| dump(dir.path(), Refused::Undecodable, &hash_of(i), &[1]);
    assert!(matches!(undecodable(0), Err(NotDumped::Full)));
    for i in 0..MAX_DUMPS {
        dump(dir.path(), Refused::BodyMismatch, &hash_of(i), &[1]).unwrap();
    }
    assert_eq!(names(dir.path()).len(), 2 * MAX_DUMPS);

    // The operator makes room for one.
    std::fs::remove_file(dir.path().join("decode_fail_17000000000_3.cbor")).unwrap();
    undecodable(1).unwrap();
    assert!(matches!(undecodable(2), Err(NotDumped::Full)));
}

/// The largest dump is written, one byte more is not, and nothing stays of it.
#[test]
fn no_dump_is_larger_than_a_block_can_be() {
    for kind in KINDS {
        let dir = tempfile::tempdir().unwrap();
        let mut raw = vec![7; MAX_DUMP_BYTES + 1];
        let refused = dump(dir.path(), kind, &hash_of(0), &raw);
        assert!(matches!(refused, Err(NotDumped::TooLarge(_))));
        assert!(names(dir.path()).is_empty());
        raw.pop();
        let path = dump(dir.path(), kind, &hash_of(0), &raw).unwrap();
        assert!(std::fs::read(path).unwrap() == raw);
    }
}

/// A dump that cannot be finished leaves no file, and what a crash left of one takes no
/// place.
#[test]
fn an_unfinished_dump_takes_no_place() {
    let dir = tempfile::tempdir().unwrap();
    let kind = Refused::BodyMismatch;
    let taken = format!("body_mismatch_{}.cbor", hash_of(0).to_hex());
    std::fs::create_dir(dir.path().join(&taken)).unwrap();
    let failed = dump(dir.path(), kind, &hash_of(0), &[1]);
    assert!(matches!(failed, Err(NotDumped::Io(_))));
    assert_eq!(names(dir.path()), [taken]);

    std::fs::write(dir.path().join("unfinished_dump.tmp"), [9; 100]).unwrap();
    let path = dump(dir.path(), kind, &hash_of(1), &[1, 2]).unwrap();
    assert_eq!(std::fs::read(path).unwrap(), [1, 2]);
    assert_eq!(names(dir.path()).len(), 2);
}

/// Somebody else who can write to the folder cannot make the node write elsewhere.
#[cfg(unix)]
#[test]
fn no_symbolic_link_in_the_folder_is_followed() {
    let outside = tempfile::tempdir().unwrap();
    let victim = outside.path().join("victim");
    std::fs::write(&victim, b"mine").unwrap();
    for kind in KINDS {
        let dir = tempfile::tempdir().unwrap();
        let path = dump(dir.path(), kind, &hash_of(0), &[1]).unwrap();
        std::fs::remove_file(&path).unwrap();
        for link in [path.clone(), dir.path().join("unfinished_dump.tmp")] {
            std::os::unix::fs::symlink(&victim, link).unwrap();
        }
        assert_eq!(dump(dir.path(), kind, &hash_of(0), &[1]).unwrap(), path);
        assert!(!std::fs::symlink_metadata(&path).unwrap().is_symlink());
        assert_eq!(std::fs::read(&path).unwrap(), [1]);
    }
    assert_eq!(std::fs::read(&victim).unwrap(), b"mine");
}

#[test]
fn a_full_folder_is_logged_once() {
    let (log, _guard) = Log::capture();
    for _ in 0..5 {
        report(Refused::Undecodable, 1, &Err(NotDumped::Full));
    }
    assert_eq!(log.lines_with("the dump folder is full").len(), 1);
}

/// A disk that fails does so for every block a peer sends.
#[test]
fn a_repeated_error_is_logged_once() {
    let (log, _guard) = Log::capture();
    for kind in [KINDS, KINDS].concat() {
        let full = std::io::Error::from(std::io::ErrorKind::StorageFull);
        report(kind, 1, &Err(NotDumped::Io(full)));
    }
    assert_eq!(log.lines_with("refused block not dumped").len(), 1);
}

/// The same undecodable bytes are not written or logged again. A block hash does not say
/// which wrong body came with it, so there the last one is kept.
#[test]
fn a_repeated_undecodable_block_is_not_written_again() {
    let (log, _guard) = Log::capture();
    let dir = tempfile::tempdir().unwrap();
    for i in 0..MAX_DUMPS {
        dump(dir.path(), Refused::Undecodable, &hash_of(i), &[1]).unwrap();
    }
    let again = dump(dir.path(), Refused::Undecodable, &hash_of(0), &[2]);
    assert!(matches!(again, Err(NotDumped::Known)), "{again:?}");
    report(Refused::Undecodable, 1, &again);
    assert!(log.lines_with("refused block").is_empty());

    for body in [[1], [2]] {
        let path = dump(dir.path(), Refused::BodyMismatch, &hash_of(0), &body).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), body);
    }
}

/// Run the test `name` in a process of its own, where the variable names a folder:
/// `None` in the parent, when that is done.
fn with_the_variable(name: &str) -> Option<PathBuf> {
    let Some(dir) = child_test::child_dir() else {
        let dir = tempfile::tempdir().unwrap();
        let name = format!("node::failure_dump_tests::{name}");
        child_test::finish(child_test::start(&name, dir.path()));
        return None;
    };
    let dir = dir.join("dumps");
    // No other thread of this process runs a test.
    std::env::set_var("DUGITE_DECODE_FAIL_DUMP", &dir);
    Some(dir)
}

fn run(test: impl std::future::Future<Output = ()>) {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
        .block_on(test);
}

/// Announce a block and answer the request for it with `bytes`. The connection ends.
async fn send_undecodable(net: &mut Net, bytes: Vec<u8>) {
    let tip = net.ours[OUR_LEN as usize - 1].clone();
    net.announce(&chain(Some(&tip), 1, US)[0]).await;
    assert!(net.asked_for(SOON).await.is_some());
    net.answer(&[MsgStartBatch, MsgBlock(bytes)]).await;
    // The node may have ended the connection over the block already.
    net.answer_if_open(&MsgBatchDone).await;
    let closed = async {
        while net.peer().await.0 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(SOON, closed)
        .await
        .expect("the connection is closed");
    wait_until_idle();
}

/// The real BlockFetch client with peers that send undecodable blocks, and one place
/// left in the folder.
#[test]
fn peers_cannot_fill_the_disk_with_undecodable_blocks() {
    let Some(dir) = with_the_variable("peers_cannot_fill_the_disk_with_undecodable_blocks") else {
        return;
    };
    fill(&dir, "decode_fail_17000000000_", MAX_DUMPS - 1);
    run(async {
        let mut net = Net::new(OUR_LEN).await;
        let bad = |n: u8| vec![0x82, 6, 0xff, n];
        send_undecodable(&mut net, bad(1)).await;
        let kept = dir.join(format!(
            "decode_fail_{}.cbor",
            blake2b_256(&bad(1)).to_hex()
        ));
        assert_eq!(std::fs::read(&kept).unwrap(), bad(1));
        // The same bytes again, then others.
        for n in [1, 2, 3] {
            net.next_peer(OUR_LEN).await;
            send_undecodable(&mut net, bad(n)).await;
        }
        assert_eq!(names(&dir).len(), MAX_DUMPS);
        assert_eq!(std::fs::read(&kept).unwrap(), bad(1));
    });
}

/// A block with the body of another is kept too. The node neither waits for the disk nor
/// needs it.
#[test]
fn a_block_with_a_wrong_body_is_dumped_and_the_node_goes_on() {
    let name = "a_block_with_a_wrong_body_is_dumped_and_the_node_goes_on";
    let Some(dir) = with_the_variable(name) else {
        return;
    };
    run(async {
        const PV: u64 = 10;
        let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
        let parent = h.bootstrap(Era::Conway, PV).await;
        let (slot, honest, bad) = honest_and_substituted(&mut h, parent, 2).await;

        // The disk hangs in the first dump, and more blocks are refused meanwhile. None of
        // them waits, and none is dumped afterwards. It is logged once.
        let (log, guard) = Log::capture();
        DISK_HANGS.store(true, Ordering::Release);
        for i in 0..50 {
            dump_if_requested(Refused::Undecodable, hash_of(i), &[1]);
        }
        h.deliver(&bad).await;
        let busy = log.lines_with("another dump is being written");
        assert_eq!(busy.len(), 1, "{busy:?}");
        drop(guard);
        DISK_HANGS.store(false, Ordering::Release);
        wait_until_idle();
        let first = format!("decode_fail_{}.cbor", hash_of(0).to_hex());
        assert_eq!(names(&dir), [first]);
        std::fs::remove_dir_all(&dir).unwrap();

        // The folder cannot be made.
        std::fs::write(&dir, b"a file").unwrap();
        h.deliver(&bad).await;
        wait_until_idle();
        std::fs::remove_file(&dir).unwrap();

        let refused = h.deliver(&bad).await;
        wait_until_idle();
        let file = format!("body_mismatch_{}.cbor", refused.hash().to_hex());
        assert_eq!(names(&dir), [file.as_str()]);
        assert!(std::fs::read(dir.join(file)).unwrap() == bad);

        let applied = h.deliver(&honest).await;
        assert_eq!(h.ledger_tip_point().await, point((slot, *applied.hash())));
    });
}
