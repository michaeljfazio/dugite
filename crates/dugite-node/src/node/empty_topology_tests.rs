//! A node with an empty topology runs; a block producer with one forges.
//!
//! cardano-node 11.2.4 accepts `{"localRoots": [], "publicRoots": []}`
//! (`networkTopologyFromJSON`, ouroboros-network 2.1.1.0: both keys are lists,
//! empty is fine) and starts with no length check (`Run.hs` `handleSimpleNode`:
//! `producerAddresses nt` into the root-peer TVars). Its forging thread
//! (`NodeKernel.forkBlockForging`, ouroboros-consensus 5.5.0.0) is
//! `knownSlotWatcher btime $ \currentSlot -> forge ... chainDB mempool bf currentSlot`:
//! no peer input. dugite's `Node::run` used to return before the slot clock
//! started when the topology had no peer, so a producer never forged and a relay
//! exited.
//!
//! These tests drive the real `Node::run`. The block apply uses `block_in_place`,
//! so the runtime is multi-threaded and tokio time cannot be paused; instead the
//! slot clock reads a clock of the test (`slot_clock_now_for_test`). The producer's
//! goes on to the next slot only when the node has checked the one before, so a slow
//! machine cannot make it miss one. The tests wait for what the node does, never for a
//! time to pass; a real-time hang guard only catches a hang.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::time::{SlotNo, SystemStart};

use super::era_tag_tests::Harness;
use crate::topology::Topology;

const PV: u64 = 10;

/// Slots the producer gets to forge in. The pool holds all the stake at f = 1/2,
/// so it leads about every other slot; 200 is below the harness's 3k/f = 240, so
/// every one of these slots is inside the forecast range of the bootstrap tip.
const FORGE_SLOTS: u64 = 200;

/// Real time a test may take before it is declared hung. Only a hang reaches it:
/// every wait in these tests is for something the node does.
const HANG_GUARD: Duration = Duration::from_secs(120);

/// How often the observer looks at the node. A polling cadence, not a bound.
const POLL: Duration = Duration::from_millis(5);

/// Run `body` on its own multi-threaded runtime and thread, and fail if it has not
/// finished within [`HANG_GUARD`] of real time.
pub(super) fn with_hang_guard<F, Fut>(name: &'static str, body: F)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()>,
{
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(body());
        // The node's tasks are still spawned; do not wait for them.
        rt.shutdown_background();
        let _ = done_tx.send(());
    });
    match done_rx.recv_timeout(HANG_GUARD) {
        Ok(()) => thread.join().expect("test thread"),
        Err(RecvTimeoutError::Disconnected) => match thread.join() {
            Err(panic) => std::panic::resume_unwind(panic),
            Ok(()) => panic!("{name}: the test thread ended without finishing"),
        },
        Err(RecvTimeoutError::Timeout) => {
            panic!("{name}: hang guard ({HANG_GUARD:?} of real time) expired")
        }
    }
}

/// Held by a test while it sends SIGHUP. The signal goes to the whole process,
/// so where tests share one (`cargo test`) it would reach every other test's
/// running node.
pub(super) fn only_sighup_test() -> std::sync::MutexGuard<'static, ()> {
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    ONE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The topology file an operator writes for a node with no configured peers,
/// written where the node's `topology_path` points and loaded as `main` loads it.
pub(super) fn empty_topology(h: &Harness) -> Topology {
    let path = h.dir.path().join("topology.json");
    std::fs::write(&path, r#"{ "localRoots": [], "publicRoots": [] }"#).expect("write");
    let topology = Topology::load(&path).expect("an empty topology is a valid topology");
    assert!(topology.detailed_peers().is_empty());
    topology
}

/// The time 1 ms before the end of `slot` (slots of 1 s).
async fn just_before_the_end_of(h: &Harness, slot: u64) -> DateTime<Utc> {
    let start = SystemStart {
        utc_time: DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z")
            .expect("the harness genesis system start")
            .with_timezone(&Utc),
    };
    h.node
        .era_history
        .read()
        .await
        .slot_to_wallclock(SlotNo(slot), &start)
        .expect("slot inside the era history")
        + chrono::Duration::milliseconds(999)
}

/// A wall clock whose n-th reading (n = 0, 1, ...) is 1 ms before the end of slot
/// `first + n`, for `slots` readings; after that every reading is the last one.
/// Returns the clock and the count of readings taken.
pub(super) async fn counted_clock(
    h: &Harness,
    first: u64,
    slots: u64,
) -> (super::forge_clock::WallClock, Arc<AtomicU64>) {
    let origin = just_before_the_end_of(h, first).await;
    let readings = Arc::new(AtomicU64::new(0));
    let counter = readings.clone();
    let clock: super::forge_clock::WallClock = Box::new(move || {
        let n = counter.fetch_add(1, Ordering::SeqCst).min(slots - 1);
        origin + chrono::Duration::seconds(n as i64)
    });
    (clock, readings)
}

/// A block producer whose topology has no peer at all starts its slot clock and
/// forges in a leader slot, as cardano-node does.
#[test]
fn a_producer_with_an_empty_topology_forges() {
    // Another test's SIGHUP would switch this producer's forging off.
    let _one = only_sighup_test();
    with_hang_guard("a_producer_with_an_empty_topology_forges", || async {
        let mut h = Harness::new(PV).await;
        let (tip, _) = h.bootstrap(Era::Conway, PV).await;
        h.enable_forging().await;
        h.node.topology = empty_topology(&h);
        let metrics = h.node.metrics.clone();
        let forged_before = metrics.blocks_forged.load(Ordering::Relaxed);
        let checks_before = metrics.leader_checks_total.load(Ordering::Relaxed);
        // The clock stands in the first slot the leadership check has not run for.
        let origin = just_before_the_end_of(&h, tip + 1).await;
        let checks = {
            let metrics = metrics.clone();
            move || metrics.leader_checks_total.load(Ordering::Relaxed) - checks_before
        };
        h.node.wall_clock_slot_for_test = Some(tip + 1);
        let steps = Arc::new(AtomicU64::new(0));
        h.node.slot_clock_now_for_test = Some(Box::new({
            let steps = steps.clone();
            move || origin + chrono::Duration::seconds(steps.load(Ordering::SeqCst) as i64)
        }));
        let rx = h.node.ledger_tip_slot_tx.subscribe();

        // The first tip past the bootstrap block, or None once the leadership
        // check has run for every slot without one. The node publishes the tip
        // before it counts the block as forged, and `run` is dropped when this
        // returns, so wait for both.
        //
        // The clock moves on when its slot has been checked. The slot in which the node finds
        // itself at its start is not: until the first check it moves on after a while, and what
        // a slow start takes of it does not count.
        let observe = async {
            let (mut before, mut moved) = (0, std::time::Instant::now());
            loop {
                let waited = before == 0 && moved.elapsed() > Duration::from_secs(1);
                if checks() > before || waited {
                    (before, moved) = (checks(), std::time::Instant::now());
                    steps.fetch_add(1, Ordering::SeqCst);
                    if before >= FORGE_SLOTS {
                        return None;
                    }
                }
                let now = rx.borrow().map_or(0, |slot| slot.0);
                if now > tip && metrics.blocks_forged.load(Ordering::Relaxed) > forged_before {
                    return Some(now);
                }
                tokio::time::sleep(POLL).await;
            }
        };
        let forged = tokio::select! {
            biased;
            r = h.node.run() => panic!(
                "Node::run returned before the producer forged a block: {r:?}"
            ),
            slot = observe => slot,
        };

        let slot = forged.unwrap_or_else(|| {
            panic!("no block forged in {FORGE_SLOTS} slots with an empty topology")
        });
        let newest = tip + 1 + steps.load(Ordering::SeqCst);
        assert!(slot > tip && slot <= newest);
        assert_eq!(
            h.node.peer_manager.read().await.hot_peer_count(),
            0,
            "the producer has no peer"
        );
        // `run` was dropped when the observer returned, possibly in the middle of
        // forging a LATER block (stored, not yet applied), so neither the ChainDB
        // tip nor the exact ledger tip is pinned here: the ledger tip is this
        // node's block at or after the observed slot, and it is stored.
        let Point::Specific(s, hash) = h.ledger_tip_point().await else {
            panic!("the ledger tip is a block");
        };
        assert!(s.0 >= slot && s.0 <= newest);
        let cbor = h
            .node
            .chain_db
            .read()
            .await
            .get_block(&hash)
            .expect("ChainDB read")
            .expect("the forged block is stored");
        let block = h.decode(&cbor).expect("the forged block decodes");
        assert_eq!(block.header.issuer_vkey, h.creds.cold_vkey);
    });
}

/// A non-producing node with an empty topology starts and keeps running, as
/// cardano-node does: its slot clock runs, and still does after the peer governor
/// has looked at a node without any peer.
#[test]
fn a_non_producing_node_with_an_empty_topology_keeps_running() {
    with_hang_guard(
        "a_non_producing_node_with_an_empty_topology_keeps_running",
        || async {
            let mut h = Harness::new(PV).await;
            let (tip, _) = h.bootstrap(Era::Conway, PV).await;
            assert!(!h.node.forging.is_enabled());
            h.node.topology = empty_topology(&h);
            // One slot per second, as on a real node: the governor's first tick is due
            // 2 s after the start.
            let origin = just_before_the_end_of(&h, tip + 1).await;
            let started = std::time::Instant::now();
            let readings = Arc::new(AtomicU64::new(0));
            h.node.slot_clock_now_for_test = Some(Box::new({
                let readings = readings.clone();
                move || {
                    readings.fetch_add(1, Ordering::SeqCst);
                    origin + chrono::Duration::from_std(started.elapsed()).expect("in range")
                }
            }));
            // The last thing a governor tick does is to write the peer gauges. Without a
            // connection nothing else writes them.
            let metrics = h.node.metrics.clone();
            metrics.peers_connected.store(u64::MAX, Ordering::Relaxed);

            let observe = async {
                while metrics.peers_connected.load(Ordering::Relaxed) == u64::MAX {
                    tokio::time::sleep(POLL).await;
                }
                let at_the_tick = readings.load(Ordering::SeqCst);
                while readings.load(Ordering::SeqCst) == at_the_tick {
                    tokio::time::sleep(POLL).await;
                }
            };
            tokio::select! {
                biased;
                r = h.node.run() => panic!(
                    "Node::run of a non-producing node with an empty topology returned: {r:?}"
                ),
                () = observe => {}
            }

            assert_eq!(metrics.peers_connected.load(Ordering::Relaxed), 0);
            assert_eq!(
                h.node.metrics.leader_checks_total.load(Ordering::Relaxed),
                0,
                "a non-producing node runs no leadership check"
            );
            assert_eq!(h.ledger_tip_point().await.slot(), Some(SlotNo(tip)));
        },
    );
}
