//! A UTxO store that cannot be written or read stops the node, whatever used
//! it, and nothing is saved from then on.
use std::path::{Path, PathBuf};
use std::time::Duration;

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::transaction::TransactionInput;

use super::empty_topology_tests::{counted_clock, with_hang_guard};
use super::era_tag_tests::{build_node, Harness};
use super::utxo_pairing_tests::{crash_n_ahead, key, lsm, out, restart_and_replay, Variant};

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
    drop(node);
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

/// A task beside the run loop, as a client's query is, meets the failure. Its
/// panic ends that task only; the node stops all the same.
#[test]
fn a_failed_read_in_another_task_stops_a_running_node() {
    with_hang_guard("a_failed_read_in_another_task", || async {
        let mut h = Harness::new_with(PV, 40, lsm()).await;
        let (tip, _) = h.bootstrap(Era::Conway, PV).await;
        add_output(&h, 1).await;
        h.node.save_ledger_snapshot().await;
        let path = h.dir.path().join("topology.json");
        std::fs::write(&path, r#"{ "localRoots": [], "publicRoots": [] }"#).unwrap();
        h.node.topology = crate::topology::Topology::load(&path).unwrap();
        h.node.topology_path = path;
        let (clock, _) = counted_clock(&h, tip + 1, 1_000_000).await;
        h.node.slot_clock_now_for_test = Some(clock);
        let ledger = h.node.ledger_state.clone();
        let socket = h.node.socket_path.clone();
        let active = active(&h);
        let query = tokio::spawn(async move {
            // The node is up once it answers its clients.
            while tokio::net::UnixStream::connect(&socket).await.is_err() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            empty_the_run_files(&active);
            let _ = ledger.read().await.utxo.utxo_set.lookup(&input(1));
        });
        let stopped = tokio::time::timeout(Duration::from_secs(60), h.node.run()).await;
        assert!(query.await.expect_err("the lookup fails").is_panic());
        let e = stopped.expect("the node goes on").expect_err("an error");
        let e = e.to_string();
        assert!(e.contains("UTxO store lookup get failed"), "{e}");
        assert_ne!(h.ledger_tip_point().await, Point::Origin);
    });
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
    let h = Harness::new_with(PV, 40, lsm()).await;
    h.node.halt_ledger("something else.", "Wait.");
    super::halt_for_store_failure(&h.node.ledger_halt, &failure(true, false));
    let kept = h.node.ledger_halted();
    assert_eq!(
        kept.as_deref(),
        Some("ledger halted: something else. Wait.")
    );
}
