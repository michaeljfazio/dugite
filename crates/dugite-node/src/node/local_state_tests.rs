//! The state a local client acquires: whose block it is, how often it is built, and what it
//! keeps the node from meanwhile (nothing).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use dugite_network::protocol::local_state_query::server::{FAILED_QUERY, REFUSED_QUERY};
use dugite_network::protocol::local_state_query::AcquireTarget;
use dugite_network::QueryHandler as _;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;

use super::era_tag_tests::{Harness, EPOCH_LENGTH};
use super::serve::COHERENCE_WAIT;
use super::PerQueryHandler;

const PV: u64 = 10;
/// Only bounds a test that hangs.
const LONG: Duration = Duration::from_secs(120);

/// A node at the tip with one block, and the state of that block built.
async fn node_at_tip() -> (Harness, (u64, Hash32)) {
    let mut h = Harness::new(PV).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    at_tip(&h, true);
    h.node.update_query_state().await;
    (h, tip)
}

fn at_tip(h: &Harness, at_tip: bool) {
    let flag = &h.node.volatile_wal_sync_at_tip;
    flag.store(at_tip, Ordering::Relaxed);
}

fn point((slot, hash): (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(slot), hash)
}

/// The node adopts a block on `parent`. Whether it thinks it is at the tip stays as it was.
async fn next_block(h: &mut Harness, parent: (u64, Hash32), block_no: u64) -> (u64, Hash32) {
    let was_at_tip = h.node.volatile_wal_sync_at_tip.load(Ordering::Relaxed);
    let (from, to) = (parent.0 + 1, parent.0 + 200);
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, PV, from, to, block_no, parent.1)
        .await;
    let block = h.deliver(&cbor).await;
    let tip = (slot, *block.hash());
    assert_eq!(h.ledger_tip_point().await, point(tip), "control: adopted");
    at_tip(h, was_at_tip);
    tip
}

fn on_build(h: &Harness, f: impl Fn() + Send + Sync + 'static) {
    *h.node.local_states.before_walk.lock().unwrap() = Some(Arc::new(f));
}

fn count_builds(h: &Harness) -> Arc<AtomicUsize> {
    let builds = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&builds);
    on_build(h, move || {
        count.fetch_add(1, Ordering::SeqCst);
    });
    builds
}

/// Each build says that it has begun, and goes on when it is told to.
fn hold_builds(h: &Harness) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (begun_tx, begun_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (begun_tx, release_rx) = (Mutex::new(begun_tx), Mutex::new(release_rx));
    on_build(h, move || {
        begun_tx.lock().unwrap().send(()).unwrap();
        let _ = release_rx.lock().unwrap().recv_timeout(LONG);
    });
    (begun_rx, release_tx)
}

/// The tip of the state that a client which acquires now is given.
async fn acquired_tip(h: &Harness) -> Point {
    let connection = PerQueryHandler::new(h.node.local_states.clone());
    let state = connection.run_acquire(&AcquireTarget::VolatileTip).await;
    let state = state.expect("a state").expect("the tip can be acquired");
    state.tip.point.clone()
}

/// Blocks build nothing. The first client after one gets that block's state, and one that
/// asks again and again does not make the node build it again.
#[tokio::test(flavor = "multi_thread")]
async fn an_acquire_right_after_a_block_gives_that_block() {
    let (mut h, genesis) = node_at_tip().await;
    let builds = count_builds(&h);
    let counted = |h: &Harness| {
        let metrics = &h.node.metrics;
        metrics.query_state_builds_total.load(Ordering::Relaxed)
    };
    let before = counted(&h);
    let mut tip = genesis;
    for block_no in 2..=3 {
        tip = next_block(&mut h, tip, block_no).await;
    }
    assert_eq!(builds.load(Ordering::SeqCst), 0, "a block built a state");
    for _ in 0..5 {
        assert_eq!(acquired_tip(&h).await, point(tip));
    }
    assert_eq!(builds.load(Ordering::SeqCst), 1, "one tip, one build");

    let tip = next_block(&mut h, tip, 4).await;
    assert_eq!(acquired_tip(&h).await, point(tip));
    assert_eq!(builds.load(Ordering::SeqCst), 2);
    assert_eq!(counted(&h) - before, 2, "the metric");
}

/// The metrics tell the time under the ledger's lock from that of the whole build, and keep
/// the longest.
#[tokio::test(flavor = "multi_thread")]
async fn the_metrics_show_how_long_a_build_took_and_locked() {
    let (h, _) = node_at_tip().await;
    const WALK: Duration = Duration::from_millis(1500);
    on_build(&h, || std::thread::sleep(WALK));
    h.node.update_query_state().await;
    on_build(&h, || {});
    let metrics = &h.node.metrics;
    let last = metrics.query_state_build.last_ms.load(Ordering::Relaxed);
    assert!(last >= WALK.as_millis() as u64, "{last}");
    let locked = metrics.query_state_locked.max_ms.load(Ordering::Relaxed);
    assert!(locked < last, "{locked}: the walk is not under the lock");

    h.node.update_query_state().await;
    let max = metrics.query_state_build.max_ms.load(Ordering::Relaxed);
    assert!(max >= last);
    let text = metrics.to_prometheus();
    let max_line = format!("dugite_query_state_build_max_ms {max}\n");
    assert!(text.contains(&max_line), "{text}");
}

/// Clients that ask while a state is built wait for that one.
#[tokio::test(flavor = "multi_thread")]
async fn ten_clients_share_one_build() {
    let (mut h, genesis) = node_at_tip().await;
    let tip = next_block(&mut h, genesis, 2).await;
    let builds = count_builds(&h);
    let clients: Vec<_> = (0..10)
        .map(|_| {
            let states = h.node.local_states.clone();
            tokio::spawn(async move { states.current().await })
        })
        .collect();
    for client in clients {
        let handler = client.await.unwrap().expect("a state");
        assert_eq!(handler.state().tip.point, point(tip));
    }
    assert_eq!(builds.load(Ordering::SeqCst), 1);
}

/// While a client's state is built the node checks leadership, forges and applies its block.
/// Built under the ledger's lock, the state made all three wait.
#[tokio::test(flavor = "multi_thread")]
async fn a_build_does_not_hold_up_the_leadership_check() {
    let (mut h, genesis) = node_at_tip().await;
    h.enable_forging().await;
    h.node.local_states.forget().await;
    let (begun, release) = hold_builds(&h);
    let states = h.node.local_states.clone();
    let client = tokio::spawn(async move { states.current().await });
    tokio::task::block_in_place(|| begun.recv_timeout(LONG)).expect("the build has begun");

    let checks = h.node.metrics.leader_checks_total.load(Ordering::Relaxed);
    let forge = h.forge_first_block_in(genesis.0 + 1, genesis.0 + 100);
    let forged = tokio::time::timeout(LONG / 2, forge).await;
    let in_time = !client.is_finished();
    release.send(()).unwrap();
    let forged = forged.expect("the forge waited for the build");
    let forged = forged.expect("the pool leads some slot");
    assert!(in_time, "control: the build was held all the time");
    assert!(h.node.metrics.leader_checks_total.load(Ordering::Relaxed) > checks);

    let handler = client.await.unwrap().expect("a state");
    assert_eq!(
        handler.state().tip.point,
        point(genesis),
        "the client asked before the block"
    );
    release.send(()).unwrap();
    at_tip(&h, true);
    assert_eq!(acquired_tip(&h).await, point(forged));
}

/// During a fork switch no client is given the point the ledger is at, also not one whose
/// state is there already. It waits, and is refused in the end.
#[tokio::test(flavor = "multi_thread")]
async fn no_state_is_given_from_the_middle_of_a_switch() {
    let (h, genesis) = node_at_tip().await;
    h.node.switching_fork.store(true, Ordering::SeqCst);
    let started = Instant::now();
    let refused = h.node.local_states.current().await.err();
    let refused = refused.expect("refused");
    assert!(refused.starts_with(REFUSED_QUERY), "{refused}");
    assert!(started.elapsed() >= COHERENCE_WAIT);

    // Those behind one that gave up do not each wait the whole time again.
    let started = Instant::now();
    let clients: Vec<_> = (0..20)
        .map(|_| {
            let states = h.node.local_states.clone();
            tokio::spawn(async move { states.current().await })
        })
        .collect();
    for client in clients {
        assert!(client.await.unwrap().is_err());
    }
    let took = started.elapsed();
    assert!(took < 10 * COHERENCE_WAIT, "one after the other: {took:?}");

    // The switch ends while the client waits.
    let states = h.node.local_states.clone();
    let client = tokio::spawn(async move { states.current().await });
    tokio::time::sleep(COHERENCE_WAIT / 10).await;
    h.node.switching_fork.store(false, Ordering::SeqCst);
    let handler = client.await.unwrap().expect("a state");
    assert_eq!(handler.state().tip.point, point(genesis));
}

/// A node that halts may have a ledger that belongs to no chain. No client is given its
/// state, nor waits for one; also not during catch-up, where an older state would do.
#[tokio::test(flavor = "multi_thread")]
async fn a_halted_node_gives_no_state() {
    for tip in [true, false] {
        let (h, genesis) = node_at_tip().await;
        at_tip(&h, tip);
        assert_eq!(acquired_tip(&h).await, point(genesis), "control");
        h.node.halt_ledger("a test.", "None.");
        let started = Instant::now();
        let refused = h.node.local_states.current().await.err();
        let refused = refused.expect("refused");
        assert!(refused.starts_with(REFUSED_QUERY), "{refused}");
        assert!(started.elapsed() < COHERENCE_WAIT, "it waited");
    }
}

/// Nor while the ledger is ahead of its deltas, from which the UTxO view of the acquired
/// point is made.
#[tokio::test(flavor = "multi_thread")]
async fn no_state_is_given_while_the_ledger_and_its_deltas_differ() {
    let (h, _) = node_at_tip().await;
    let ahead = Point::Specific(SlotNo(9_000), Hash32::from_bytes([0xEE; 32]));
    h.node.ledger_state.write().await.tip.point = ahead.clone();
    assert!(h.node.local_states.current().await.is_err());

    h.node.reanchor_ledger_seq("test").await;
    assert_eq!(acquired_tip(&h).await, ahead);
}

/// During catch-up a state is given out for 30 s, unless it was forgotten.
#[tokio::test(flavor = "multi_thread")]
async fn a_state_may_lag_during_catch_up_only() {
    let (mut h, genesis) = node_at_tip().await;
    at_tip(&h, false);
    let tip = next_block(&mut h, genesis, 2).await;
    assert_eq!(acquired_tip(&h).await, point(genesis), "30 s old at most");
    h.node.local_states.forget().await;
    assert_eq!(acquired_tip(&h).await, point(tip), "forgotten");
    let tip = next_block(&mut h, tip, 3).await;
    at_tip(&h, true);
    assert_eq!(acquired_tip(&h).await, point(tip), "at the tip");
}

/// The first block of an epoch frees the state of the epoch before, whether or not a client
/// comes, and a build that was under way does not bring it back. A block inside the epoch
/// frees nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_epoch_frees_the_kept_state() {
    async fn kept(h: &Harness) -> std::sync::Weak<super::n2c_query::NodeStateSnapshot> {
        let handler = h.node.query_handler.read().await;
        Arc::downgrade(&handler.shared_state())
    }
    async fn freed(state: &std::sync::Weak<super::n2c_query::NodeStateSnapshot>) -> bool {
        // It is freed on another thread.
        let until = Instant::now() + LONG;
        while state.strong_count() > 0 && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        state.strong_count() == 0
    }
    let (mut h, genesis) = node_at_tip().await;
    let tip = next_block(&mut h, genesis, 2).await;
    assert!(tip.0 < EPOCH_LENGTH, "control: the same epoch");
    let old = kept(&h).await;
    assert_eq!(old.strong_count(), 1, "a block freed the state");

    // A client's build begins before the boundary and ends after it.
    let (begun, release) = hold_builds(&h);
    let states = h.node.local_states.clone();
    let client = tokio::spawn(async move { states.current().await });
    tokio::task::block_in_place(|| begun.recv_timeout(LONG)).expect("the build has begun");
    let (from, to) = (EPOCH_LENGTH, 2 * EPOCH_LENGTH);
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, PV, from, to, 3, tip.1)
        .await;
    let first = (slot, *h.deliver(&cbor).await.hash());
    assert_eq!(h.ledger_tip_point().await, point(first), "control: adopted");
    assert!(freed(&old).await, "the state of the epoch before is kept");

    release.send(()).unwrap();
    let given = client.await.unwrap().expect("a state");
    assert_eq!(
        given.state().tip.point,
        point(tip),
        "the client has its state"
    );
    let given_state = Arc::downgrade(&given.shared_state());
    drop(given);
    assert!(freed(&given_state).await, "the late build is kept");

    on_build(&h, || {});
    at_tip(&h, false);
    assert_eq!(acquired_tip(&h).await, point(first), "not an empty state");
    let next = next_block(&mut h, first, 4).await;
    assert!(next.0 < to, "control: the same epoch");
    assert_eq!(acquired_tip(&h).await, point(first), "kept in the epoch");
}

/// A client that leaves does not stop its build, which serves the next one.
#[tokio::test(flavor = "multi_thread")]
async fn the_state_of_a_client_that_left_is_kept() {
    let (mut h, genesis) = node_at_tip().await;
    let tip = next_block(&mut h, genesis, 2).await;
    let (begun, release) = hold_builds(&h);
    let states = h.node.local_states.clone();
    let client = tokio::spawn(async move { states.current().await });
    tokio::task::block_in_place(|| begun.recv_timeout(LONG)).expect("the build has begun");
    client.abort();
    assert!(client.await.err().expect("aborted").is_cancelled());
    release.send(()).unwrap();

    let next = tokio::time::timeout(LONG / 2, acquired_tip(&h)).await;
    assert_eq!(next.expect("the build let go"), point(tip));
    assert!(begun.try_recv().is_err(), "a second build");
}

/// A panic in a build is that client's error. The old state stays, and the next client
/// builds again.
#[tokio::test(flavor = "multi_thread")]
async fn a_build_that_panics_leaves_nothing_behind() {
    let (mut h, genesis) = node_at_tip().await;
    let tip = next_block(&mut h, genesis, 2).await;
    on_build(&h, || panic!("a bug in the walk"));
    let failed = h.node.local_states.current().await.err();
    let failed = failed.expect("failed");
    assert!(failed.starts_with(FAILED_QUERY), "{failed}");
    let kept = h.node.query_handler.read().await.state().tip.point.clone();
    assert_eq!(kept, point(genesis));

    let builds = count_builds(&h);
    let next = tokio::time::timeout(LONG / 2, acquired_tip(&h)).await;
    assert_eq!(next.expect("the build let go"), point(tip));
    assert_eq!(builds.load(Ordering::SeqCst), 1);
}

/// The state that is kept shares nothing with the ledger that a block changes: the next one
/// would have to copy it. (What it shares while the reward pulser runs is in
/// `the_reward_update_is_computed_by_the_first_query_that_asks`.)
#[tokio::test(flavor = "multi_thread")]
async fn a_kept_state_holds_no_part_of_the_ledger() {
    let (h, _) = node_at_tip().await;
    async fn holders(h: &Harness) -> Vec<usize> {
        let ls = h.node.ledger_state.read().await;
        let set = ls.epochs.snapshots.set.as_ref().expect("a set snapshot");
        vec![
            Arc::strong_count(&ls.gov.governance),
            Arc::strong_count(&ls.certs.pool_params),
            Arc::strong_count(&ls.consensus.epoch_blocks_by_pool),
            Arc::strong_count(&ls.epochs.snapshots.bprev_blocks_by_pool),
            Arc::strong_count(&set.delegations),
            Arc::strong_count(&set.stake_distribution),
            Arc::strong_count(&set.pool_params),
        ]
    }
    let before = holders(&h).await;
    h.node.local_states.forget().await;
    let builds = count_builds(&h);
    let state = h.node.local_states.current().await.expect("a state");
    assert_eq!(builds.load(Ordering::SeqCst), 1, "control: built");
    assert_eq!(holders(&h).await, before);
    drop(state);
}
