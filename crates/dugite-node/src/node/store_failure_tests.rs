//! A UTxO store that cannot be written or read stops the node, whatever used
//! it, and nothing is saved from then on.
use std::path::{Path, PathBuf};
use std::time::Duration;

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::transaction::TransactionInput;

use super::empty_topology_tests::{counted_clock, with_hang_guard};
use super::era_tag_tests::{build_node, close_node, Harness};
use super::utxo_pairing_tests::{
    assert_recovered, crash_n_ahead, crash_n_ahead_as, deliver_tx, key, lsm, out,
    restart_and_replay, sorted_utxo, spend, Kill, Variant,
};

const PV: u64 = 10;

fn active(h: &Harness) -> PathBuf {
    h.dir.path().join("db").join("utxo-store").join("active")
}

fn run_ids(active: &Path) -> std::collections::BTreeSet<u64> {
    std::fs::read_dir(active)
        .expect("active/")
        .filter_map(|e| {
            let name = e.expect("entry").file_name();
            let id = name.to_str()?.strip_prefix("run-")?.split('.').next()?;
            id.parse().ok()
        })
        .collect()
}

/// Make every flush of the store fail: a directory stands where each of its
/// next runs would be created. Returns the directories.
fn block_flushes(active: &Path) -> Vec<PathBuf> {
    let next = run_ids(active).last().map_or(0, |id| id + 1);
    let blocked: Vec<_> = (next..next + 50)
        .map(|id| active.join(format!("run-{id:06}.data")))
        .collect();
    for path in &blocked {
        std::fs::create_dir(path).expect("mkdir");
    }
    blocked
}

/// Make every read of a run fail.
fn empty_the_run_files(active: &Path) {
    let mut emptied = 0;
    for id in run_ids(active) {
        let path = active.join(format!("run-{id:06}.data"));
        std::fs::File::create(path).expect("truncate");
        emptied += 1;
    }
    assert!(emptied > 0, "control: the store has runs");
}

fn input(n: u8) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([n; 32]),
        index: 0,
    }
}

async fn add_output(h: &Harness, n: u8) {
    let mut ls = h.node.ledger_state.write().await;
    ls.utxo.utxo_set.insert(input(n), out(&key(), 5_000_000));
}

fn saved(h: &Harness) -> Vec<PathBuf> {
    let db = h.dir.path().join("db");
    let mut all: Vec<_> = super::start_point::ledger_snapshot_files(&db)
        .into_iter()
        .map(|s| s.path)
        .collect();
    for e in std::fs::read_dir(db.join("utxo-store").join("snapshots")).expect("snapshots/") {
        all.push(e.expect("entry").path());
    }
    all.sort();
    all
}

#[derive(Clone, Copy, Debug)]
enum Save {
    Shutdown,
    Periodic,
    Replay,
}

async fn save(h: &mut Harness, how: Save) {
    match how {
        Save::Shutdown => h.node.save_ledger_snapshot().await,
        Save::Periodic => {
            let (tx, worker) = super::snapshot_worker::spawn_snapshot_worker(
                h.node.database_path.clone(),
                10,
                h.node.metrics.clone(),
            );
            h.node.snapshot_tx = Some(tx);
            let _ = h.node.try_snapshot_async().await;
            // The worker ends once it has written what it was given.
            h.node.snapshot_tx = None;
            worker.await.expect("snapshot worker");
        }
        Save::Replay => {
            let mut ls = h.node.ledger_state.write().await;
            let _ = super::epoch::save_snapshot_files(&mut ls, &h.node.database_path);
        }
    }
}

/// The flush of a snapshot fails. No ledger snapshot is written for it, the
/// node is told to stop with the reason, and when the cause has passed the
/// store is still not saved. Before the fix the ledger snapshot was written, the
/// node went on without the changes the flush had dropped, and the next
/// snapshot saved that store as the UTxO set at the ledger tip.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_store_snapshot_stops_the_node_and_nothing_is_saved_again() {
    for how in [Save::Shutdown, Save::Periodic, Save::Replay] {
        let mut h = Harness::new_with(PV, 40, lsm()).await;
        let tip = h.bootstrap(Era::Conway, PV).await;
        add_output(&h, 1).await;
        save(&mut h, how).await;
        let before = saved(&h);
        assert_eq!(
            before.len(),
            2,
            "{how:?}: control: a ledger and a store file"
        );
        assert_eq!(h.node.ledger_halted(), None);

        let (slot, cbor) = h
            .honest_leader_block(Era::Conway, PV, tip.0 + 1, tip.0 + 200, 2, tip.1)
            .await;
        h.deliver(&cbor).await;
        assert_eq!(h.ledger_tip_point().await.slot().map(|s| s.0), Some(slot));
        add_output(&h, 2).await;
        let blocked = block_flushes(&active(&h));
        save(&mut h, how).await;
        assert_eq!(saved(&h), before, "{how:?}: nothing is written");
        let reason = h.node.ledger_halted().expect("the node is told to stop");
        assert!(
            reason.starts_with("UTxO store snapshot failed: "),
            "{reason}"
        );

        for path in blocked {
            std::fs::remove_dir(path).expect("rmdir");
        }
        save(&mut h, how).await;
        assert_eq!(saved(&h), before, "{how:?}: nor afterwards");
        // Not even past the halt, straight from the ledger.
        let mut ls = h.node.ledger_state.write().await;
        assert!(ls.save_utxo_snapshot().is_err(), "{how:?}");
        assert!(ls.save_snapshot(&h.dir.path().join("x.bin")).is_err());
    }
}

/// After such a stop the next start has everything: it uses the snapshot pair
/// saved before the failure and applies the blocks after it again.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_after_a_failed_flush_has_the_whole_utxo_set() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let mut node = build_node(c.image.path(), c.storage.clone());
    let (_tx, rx) = tokio::sync::watch::channel(false);
    let active = c.image.path().join("db").join("utxo-store").join("active");
    let blocked = block_flushes(&active);
    // The replay's own snapshot at its end fails.
    node.replay_ledger_from_storage(rx).await;
    let reason = node.ledger_halted().expect("halted");
    assert!(reason.contains("UTxO store snapshot failed"), "{reason}");
    close_node(node).await;
    for path in blocked {
        std::fs::remove_dir(path).expect("rmdir");
    }
    let o = restart_and_replay(&c).await;
    assert_eq!(o.tip, c.final_tip);
    assert!(o.utxo_matches);
}

/// The startup replay meets the failure, in its own task: `run` returns it.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_that_cannot_be_read_ends_the_startup_with_the_reason() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let mut node = build_node(c.image.path(), c.storage.clone());
    empty_the_run_files(&c.image.path().join("db").join("utxo-store").join("active"));
    node.stop_run_after_replay_for_test = true;
    let e = node.run().await.expect_err("the node must stop");
    let e = e.to_string();
    let reason = "halted during startup replay: UTxO store ";
    assert!(e.starts_with(reason), "{e}");
}

/// The run loop itself meets the failure, as it does when it applies a block.
/// The panic becomes the error `run` returns, with the reason. Any other panic
/// is passed on.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_read_in_the_run_loop_is_returned_with_the_reason() {
    use futures::FutureExt;
    let mut h = Harness::new_with(PV, 40, lsm()).await;
    h.bootstrap(Era::Conway, PV).await;
    add_output(&h, 1).await;
    h.node.save_ledger_snapshot().await;
    let (ledger, active) = (h.node.ledger_state.clone(), active(&h));
    h.node.in_run_for_test = Some(Box::new(move || {
        empty_the_run_files(&active);
        let ledger = ledger.try_read().expect("nothing else runs yet");
        let _ = ledger.utxo.utxo_set.lookup(&input(1));
    }));
    let e = h.node.run().await.expect_err("the node must stop");
    let e = e.to_string();
    let reason = "UTxO store lookup get failed: ";
    assert!(e.starts_with(reason), "{e}");

    let mut h = Harness::new_with(PV, 40, lsm()).await;
    h.bootstrap(Era::Conway, PV).await;
    h.node.in_run_for_test = Some(Box::new(|| panic!("not the store")));
    let ran = std::panic::AssertUnwindSafe(h.node.run());
    let panic = ran.catch_unwind().await.expect_err("a panic");
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"not the store"));
}

/// A client's query meets the failure. Its panic ends the client's session only;
/// the node stops all the same.
#[test]
fn a_failed_read_for_a_client_stops_a_running_node() {
    with_hang_guard("a_failed_read_for_a_client", || async {
        let mut storage = lsm();
        // A cached page would answer the second query, and rightly.
        storage.utxo.block_cache_size_mb = 0;
        let mut h = Harness::new_with(PV, 40, storage).await;
        let (tip, _) = h.bootstrap(Era::Conway, PV).await;
        add_output(&h, 1).await;
        h.node.save_ledger_snapshot().await;
        let path = h.dir.path().join("topology.json");
        std::fs::write(&path, r#"{ "localRoots": [], "publicRoots": [] }"#).unwrap();
        h.node.topology = crate::topology::Topology::load(&path).unwrap();
        h.node.topology_path = path;
        let (clock, _) = counted_clock(&h, tip + 1, 1_000_000).await;
        h.node.slot_clock_now_for_test = Some(clock);
        let socket = h.node.socket_path.clone();
        let active = active(&h);
        let client = tokio::spawn(async move {
            // A real client: `query utxo --tx-in`, answered and then not.
            let mut client = loop {
                match dugite_network::N2CClient::connect(&socket, 42).await {
                    Ok(client) => break client,
                    Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            };
            let wanted = [(input(1).transaction_id.as_bytes().to_vec(), 0)];
            client.acquire().await.expect("acquire");
            let answer = client.query_utxo_by_txin(&wanted).await.expect("answer");
            let id = input(1).transaction_id;
            assert!(
                answer.windows(32).any(|w| w == id.as_bytes()),
                "control: the output is in the answer"
            );
            empty_the_run_files(&active);
            client.query_utxo_by_txin(&wanted).await
        });
        let stopped = tokio::time::timeout(Duration::from_secs(60), h.node.run()).await;
        let answer = tokio::time::timeout(Duration::from_secs(20), client).await;
        let answer = answer.expect("the session ends").expect("no panic");
        assert!(answer.is_err(), "no answer that the output is not there");
        let e = stopped.expect("the node goes on").expect_err("an error");
        let e = e.to_string();
        assert!(e.contains("UTxO store lookup get failed"), "{e}");
        assert_ne!(h.ledger_tip_point().await, Point::Origin);
    });
}

/// The other two UTxO queries, by address and for the whole set: each is answered from a read
/// view of the store after the ledger's lock is released, and its failed read stops the node
/// like one of the store itself.
#[test]
fn a_failed_read_in_any_utxo_query_stops_a_running_node() {
    for (whole, operation) in [(false, "lookup get"), (true, "scan range")] {
        with_hang_guard("a_failed_read_in_any_utxo_query", move || async move {
            let mut storage = lsm();
            storage.utxo.block_cache_size_mb = 0;
            let mut h = Harness::new_with(PV, 40, storage).await;
            let (tip, _) = h.bootstrap(Era::Conway, PV).await;
            add_output(&h, 1).await;
            h.node.save_ledger_snapshot().await;
            let path = h.dir.path().join("topology.json");
            std::fs::write(&path, r#"{ "localRoots": [], "publicRoots": [] }"#).unwrap();
            h.node.topology = crate::topology::Topology::load(&path).unwrap();
            h.node.topology_path = path;
            let (clock, _) = counted_clock(&h, tip + 1, 1_000_000).await;
            h.node.slot_clock_now_for_test = Some(clock);
            let socket = h.node.socket_path.clone();
            let active = active(&h);
            let client = tokio::spawn(async move {
                let mut client = loop {
                    match dugite_network::N2CClient::connect(&socket, 42).await {
                        Ok(client) => break client,
                        Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                    }
                };
                client.acquire().await.expect("acquire");
                let addresses = [out(&key(), 1).address.to_bytes()].into();
                for failing in [false, true] {
                    if failing {
                        empty_the_run_files(&active);
                    }
                    let answer = if whole {
                        client.query_utxo_whole().await
                    } else {
                        client.query_utxo_by_addresses(&addresses).await
                    };
                    if failing {
                        assert!(
                            answer.is_err(),
                            "whole {whole}: an answer without the output"
                        );
                    } else {
                        let (answer, id) = (answer.expect("answer"), input(1).transaction_id);
                        let found = answer.windows(32).any(|w| w == id.as_bytes());
                        assert!(found, "control: the output is in the answer");
                    }
                }
            });
            let stopped = tokio::time::timeout(Duration::from_secs(60), h.node.run()).await;
            let asked = tokio::time::timeout(Duration::from_secs(20), client).await;
            asked.expect("the session ends").expect("no panic");
            let e = stopped.expect("the node goes on").expect_err("an error");
            let e = e.to_string();
            let reason = format!("UTxO store {operation} failed");
            assert!(e.contains(&reason), "whole {whole}: {e}");
        });
    }
}

/// The reason `run` returns names the cause and its remedy, and a later halt
/// does not replace it.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_reason_to_halt_is_kept_and_names_the_cause() {
    let failure = |disk_full, out_of_file_handles| dugite_ledger::UtxoStoreFailure {
        operation: "flush",
        error: "refused".into(),
        disk_full,
        out_of_file_handles,
    };
    for (failure, advice) in [
        (failure(true, false), "free some space"),
        (failure(false, true), "LimitNOFILE="),
        (failure(false, false), "Check the disk"),
    ] {
        let h = Harness::new_with(PV, 40, lsm()).await;
        super::halt_for_store_failure(&h.node.ledger_halt, &failure);
        let first = h.node.ledger_halted().expect("halted");
        assert!(first.starts_with("UTxO store flush failed: refused. "));
        assert!(first.contains(advice), "{first}");
        h.node.halt_ledger("something else.", "Wait.");
        assert_eq!(h.node.ledger_halted(), Some(first));
    }
    // Whatever halts first: the ledger, the UTxO store or the ImmutableDB.
    let store = failure(true, false);
    let block = dugite_storage::StorageFailure {
        chunk: 3,
        first_slot: 60,
        last_slot: 79,
        reason: "refused".into(),
        os_error: None,
    };
    type Halt = tokio::sync::watch::Sender<Option<String>>;
    type HaltFor<'a> = Box<dyn Fn(&Halt) + 'a>;
    let halts: [(&str, HaltFor); 3] = [
        (
            "ledger halted: something else. Wait.",
            Box::new(|h| super::halt_for_ledger(h, "something else.", "Wait.")),
        ),
        (
            "UTxO store flush failed: ",
            Box::new(|h| super::halt_for_store_failure(h, &store)),
        ),
        (
            "storage failure: ",
            Box::new(|h| super::halt_for_storage_failure(h, &block)),
        ),
    ];
    for (i, (expected, first)) in halts.iter().enumerate() {
        let halt = Halt::new(None);
        first(&halt);
        let kept = halt.borrow().clone().expect("halted");
        assert!(kept.starts_with(expected), "{kept}");
        for (j, (_, later)) in halts.iter().enumerate() {
            if i != j {
                later(&halt);
                assert_eq!(*halt.borrow(), Some(kept.clone()));
            }
        }
    }
}

/// A block at the tip cannot be written. Nothing takes the half-applied ledger
/// for the state after the block: the node halts and saves nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_write_of_a_block_at_the_tip_halts() {
    use futures::FutureExt;
    let mut storage = lsm();
    // The memtable is flushed before each write.
    storage.utxo.memtable_size_mb = 0;
    let mut h = Harness::new_with(PV, 40, storage).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    add_output(&h, 1).await;
    h.node.save_ledger_snapshot().await;
    let tx = spend(&key(), input(1), 5_000_000);
    let next = TransactionInput {
        transaction_id: tx.hash,
        index: 0,
    };
    let tip = deliver_tx(&mut h, tip, 2, tx).await;
    let before = saved(&h);

    block_flushes(&active(&h));
    let tx = spend(&key(), next, 4_600_000);
    let applied = std::panic::AssertUnwindSafe(deliver_tx(&mut h, tip, 3, tx));
    assert!(applied.catch_unwind().await.is_err(), "control: it fails");
    let reason = h.node.ledger_halted().expect("halted");
    // The spent input is the first write of the block.
    let expected = "UTxO store delete failed: ";
    assert!(reason.starts_with(expected), "{reason}");
    for how in [Save::Shutdown, Save::Periodic, Save::Replay] {
        save(&mut h, how).await;
    }
    assert_eq!(saved(&h), before);
}

/// The last snapshot of an orderly stop fails: `run` returns the reason, so the
/// process does not exit as after a clean stop. The clock moving back is what
/// stops this node.
#[test]
fn a_failed_snapshot_at_shutdown_is_not_a_clean_stop() {
    with_hang_guard("a_failed_snapshot_at_shutdown", || async {
        let mut h = Harness::new_with(PV, 40, lsm()).await;
        let (tip, _) = h.bootstrap(Era::Conway, PV).await;
        let path = h.dir.path().join("topology.json");
        std::fs::write(&path, r#"{ "localRoots": [], "publicRoots": [] }"#).unwrap();
        h.node.topology = crate::topology::Topology::load(&path).unwrap();
        h.node.topology_path = path;
        // Late enough that a minute earlier is still after the system start: a
        // time before it has no slot, and the clock would only wait.
        let (clock, readings) = counted_clock(&h, tip + 100, 1_000_000).await;
        h.node.slot_clock_now_for_test = Some(Box::new(move || {
            let now = clock();
            if readings.load(std::sync::atomic::Ordering::SeqCst) > 5 {
                now - chrono::Duration::seconds(60)
            } else {
                now
            }
        }));
        let (ledger, active) = (h.node.ledger_state.clone(), active(&h));
        h.node.in_run_for_test = Some(Box::new(move || {
            let mut ledger = ledger.try_write().expect("nothing else runs yet");
            let utxo = &mut ledger.utxo.utxo_set;
            utxo.insert(input(1), out(&key(), 5_000_000));
            block_flushes(&active);
        }));
        let e = h
            .node
            .run()
            .await
            .expect_err("not a clean stop")
            .to_string();
        let expected = "UTxO store snapshot failed: ";
        assert!(e.starts_with(expected), "{e}");
    });
}

fn store_of(image: &Path) -> dugite_lsm::LsmTree {
    let config = dugite_lsm::LsmConfig::default();
    dugite_lsm::LsmTree::open(image.join("db").join("utxo-store"), config).unwrap()
}

/// An entry whose value does not decode.
fn undecodable() -> (dugite_lsm::Key, dugite_lsm::Value) {
    let mut key = Hash32::from_bytes([2; 32]).as_bytes().to_vec();
    key.extend([0; 4]);
    (key.into(), vec![0xDE_u8, 0xAD].into())
}

/// A copy to start from: the lock of an earlier start may be held for a moment.
fn copy_of(image: &Path) -> tempfile::TempDir {
    let to = tempfile::tempdir().unwrap();
    super::utxo_pairing_tests::copy_image(image, to.path());
    to
}

/// The start of a node on `image` fails, and says why and what to do.
fn assert_start_names_the_remedy(image: &Path) {
    let image = copy_of(image);
    let (logs, _guard) = super::forge_clock_tests::capture_logs();
    let started = std::panic::AssertUnwindSafe(|| build_node(image.path(), lsm()));
    assert!(std::panic::catch_unwind(started).is_err());
    let halts = logs.lines_with("UTXO STORE HALT");
    assert_eq!(halts.len(), 1, "{halts:?}");
    assert!(halts[0].contains("does not decode"), "{halts:?}");
    assert!(halts[0].contains("mithril-import"), "{halts:?}");
}

/// The snapshot the start restores holds a value that does not decode, so the
/// store fails while `Node::new` builds the index from it. The reason and the
/// remedy are logged there too. (Only the snapshot: what is in the live state
/// is thrown away, see
/// [`what_a_crash_left_in_the_live_store_does_not_stop_the_start`].)
#[tokio::test(flavor = "multi_thread")]
async fn a_failure_while_the_store_is_opened_names_the_remedy() {
    let _serial = super::forge_clock_tests::one_log_test_at_a_time().await;
    // Three blocks after the snapshot: a start only uses one that is k = 2 deep.
    let crash = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let sound = copy_of(crash.image.path());
    let node = build_node(sound.path(), lsm());
    let tip = node.ledger_state.read().await.tip.point.clone();
    assert_ne!(tip, Point::Origin, "control: it starts from the snapshot");
    drop(node);

    let (key, garbage) = undecodable();
    {
        let mut tree = store_of(crash.image.path());
        tree.insert(&key, &garbage).unwrap();
        let names = tree.list_snapshots();
        assert!(!names.is_empty(), "control: a store snapshot");
        for name in names {
            let label = tree.snapshot_label(&name).unwrap();
            tree.save_snapshot(&name, &label).unwrap();
        }
        tree.delete(&key).unwrap();
    }
    assert_start_names_the_remedy(crash.image.path());
}

/// A store without labels is wiped, not read: a value in it that does not decode is
/// not in the way of the start from genesis.
#[tokio::test(flavor = "multi_thread")]
async fn what_an_unlabelled_store_holds_does_not_stop_the_start() {
    let crash = crash_n_ahead(lsm(), 3, Variant::NoLsmSnapshot).await;
    let (key, garbage) = undecodable();
    store_of(crash.image.path()).insert(&key, &garbage).unwrap();
    let node = build_node(crash.image.path(), lsm());
    assert_eq!(node.ledger_state.read().await.tip.point, Point::Origin);
    assert_eq!(node.ledger_halted(), None);
    assert!(sorted_utxo(&node).await.is_empty());
}

/// A start restores the snapshot saved with the ledger snapshot before it reads
/// the store. What a crash left in the live state, in the log or in a run, is
/// not in the way: the node starts at the snapshot and catches up from there.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_crash_left_in_the_live_store_does_not_stop_the_start() {
    what_a_crash_left_is_thrown_away(Kill::default(), &[false, true]).await;
}

/// The same for a store without a log, which can only leave runs.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_crash_left_without_a_log_does_not_stop_the_start() {
    let kill = Kill {
        log: false,
        flushed_after: Some(2),
    };
    what_a_crash_left_is_thrown_away(kill, &[true]).await;
}

async fn what_a_crash_left_is_thrown_away(kill: Kill, in_runs: &[bool]) {
    let none = dugite_primitives::transaction::OutputDatum::None;
    let mut crash = crash_n_ahead_as(lsm(), 3, Variant::Paired, none, kill).await;
    let sound = copy_of(crash.image.path());
    let node = build_node(sound.path(), lsm());
    let tip = node.ledger_state.read().await.tip.point.clone();
    assert_ne!(tip, Point::Origin, "control: it starts from the snapshot");
    let at_the_snapshot = sorted_utxo(&node).await;
    assert_ne!(at_the_snapshot, crash.live_utxo, "control");
    drop(node);

    let (key, garbage) = undecodable();
    let image = copy_of(crash.image.path());
    for &in_a_run in in_runs {
        crash.image = copy_of(image.path());
        {
            let mut tree = store_of(crash.image.path());
            tree.insert(&key, &garbage).unwrap();
            if in_a_run {
                tree.flush().unwrap();
            }
        }
        let opened = copy_of(crash.image.path());
        let left = store_of(opened.path());
        assert_eq!(left.get(&key).unwrap(), Some(garbage.clone()), "control");

        let started = copy_of(crash.image.path());
        let node = build_node(started.path(), lsm());
        assert_eq!(node.ledger_state.read().await.tip.point, tip);
        assert_eq!(sorted_utxo(&node).await, at_the_snapshot, "run {in_a_run}");
        assert_eq!(node.ledger_halted(), None);
        assert!(super::utxo_pairing_tests::store_paired(&node).await);
        drop(node);
        assert_recovered(&crash, &restart_and_replay(&crash).await);
    }
}

/// A block creates an output that takes 6 KB in the block and more than 64 KiB
/// in the store, and the node is killed. The log gives the output back whole,
/// and the next start succeeds. (The log used to give back the start of it,
/// and every later start failed on it.)
#[tokio::test(flavor = "multi_thread")]
async fn a_kill_after_a_block_with_a_large_output_does_not_stop_the_start() {
    a_kill_after_a_large_output(Kill::default()).await;
}

/// The same for a store without a log, with the output in a run.
#[tokio::test(flavor = "multi_thread")]
async fn a_kill_after_a_large_output_without_a_log_does_not_stop_the_start() {
    let kill = Kill {
        log: false,
        flushed_after: Some(3),
    };
    a_kill_after_a_large_output(kill).await;
}

async fn a_kill_after_a_large_output(kill: Kill) {
    use dugite_primitives::transaction::{OutputDatum, PlutusData};
    let data = PlutusData::List(vec![PlutusData::List(vec![]); 5_500]);
    let raw_cbor = Some(dugite_serialization::encode_plutus_data(&data));
    let datum = OutputDatum::InlineDatum { data, raw_cbor };
    let crash = crash_n_ahead_as(lsm(), 3, Variant::Paired, datum.clone(), kill).await;
    let mut utxo = crash.live_utxo.iter();
    let (created, _) = utxo
        .find(|(_, o)| o.datum == datum)
        .expect("control: the block created it");

    // What the killed node left, as the next start opens it.
    let opened = copy_of(crash.image.path());
    let left = store_of(opened.path());
    let mut key = created.transaction_id.as_bytes().to_vec();
    key.extend(created.index.to_be_bytes());
    let stored = left.get(&key.into()).unwrap().expect("in the store");
    drop(left);

    let outcome = restart_and_replay(&crash).await;
    assert_recovered(&crash, &outcome);
    println!("the output takes {} bytes in the store", stored.len());
    assert!(stored.len() >= 65_536, "{} bytes", stored.len());
}

const STUCK_CHILD: &str = "DUGITE_TEST_STUCK_CHILD";

/// A halt ends the process also when the run loop never gets to see it, as a
/// signal does: a halt that is set, and one by a task that dies. The node runs in
/// a child process, which must exit by itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_halt_ends_a_node_whose_run_loop_is_stuck() {
    if let Ok(halted_by) = std::env::var(STUCK_CHILD) {
        let mut h = Harness::new_with(PV, 40, lsm()).await;
        h.bootstrap(Era::Conway, PV).await;
        let (halt, panics) = (h.node.ledger_halt.clone(), h.node.panic_for_test.clone());
        h.node.in_run_for_test = Some(Box::new(move || {
            if halted_by == "dead task" {
                panics.block_runner.notify_one();
            } else {
                super::halt_node(&halt, "a test".into());
            }
            std::thread::sleep(Duration::from_secs(600));
        }));
        let _ = h.node.run().await;
        return;
    }
    let name = "node::store_failure_tests::a_halt_ends_a_node_whose_run_loop_is_stuck";
    for halted_by in ["a halt", "dead task"] {
        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([name, "--exact", "--test-threads=1", "--nocapture"])
            .env(STUCK_CHILD, halted_by)
            .env("DUGITE_SHUTDOWN_DEADLINE_SECS", "1")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("start the child test process");
        let started = std::time::Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().expect("wait") {
                break Some(status);
            }
            if started.elapsed() > Duration::from_secs(60) {
                child.kill().expect("kill");
                child.wait().expect("wait");
                break None;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let status = status.expect("the child was still running after 60 s");
        let mut out = String::new();
        let mut pipe = child.stdout.take().expect("piped");
        std::io::Read::read_to_string(&mut pipe, &mut out).expect("output");
        assert_eq!(status.code(), Some(1), "{halted_by}: {out}");
        assert!(out.contains("run loop did not break"), "{halted_by}: {out}");
    }
}
