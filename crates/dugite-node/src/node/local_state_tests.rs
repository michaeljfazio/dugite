//! The state a local client acquires: whose block it is, how often it is built, and what it
//! keeps the node from meanwhile (nothing).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use dugite_network::codec::Point as CodecPoint;
use dugite_network::protocol::local_state_query::server::{FAILED_QUERY, REFUSED_QUERY};
use dugite_network::protocol::local_state_query::{AcquireFailure, AcquireTarget};
use dugite_network::QueryHandler as _;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::TransactionInput;

use super::announce_order_tests::{fund, input};
use super::body_binding_tests::forge_with;
use super::era_tag_tests::{Harness, EPOCH_LENGTH};
use super::local_state::{find, Found, NotFound};
use super::n2c_query::AcquiredState;
use super::serve::COHERENCE_WAIT;
use super::startup_replay_tests::{output_to, signed_spend, spender};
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
    let connection = PerQueryHandler::new(
        h.node.local_states.clone(),
        dugite_network::handshake::n2c::N2C_V24,
    );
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
        let state = client.await.unwrap().expect("a state");
        assert_eq!(state.tip.point, point(tip));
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

    let state = client.await.unwrap().expect("a state");
    assert_eq!(
        state.tip.point,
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
    let state = client.await.unwrap().expect("a state");
    assert_eq!(state.tip.point, point(genesis));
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
    assert_eq!(given.tip.point, point(tip), "the client has its state");
    let given_state = Arc::downgrade(&given.state);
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

/// A node on an empty chain whose window begins at the origin, with the harness's pool in it.
async fn node_at_the_origin(pv: u64) -> Harness {
    let h = Harness::new(pv).await;
    h.node.reanchor_ledger_seq("test setup").await;
    at_tip(&h, true);
    h
}

fn at(block: (u64, Hash32)) -> AcquireTarget {
    AcquireTarget::SpecificPoint(CodecPoint::Specific(block.0, block.1 .0))
}

async fn acquire(h: &Harness, target: &AcquireTarget) -> Result<AcquiredState, AcquireFailure> {
    let connection = PerQueryHandler::new(
        h.node.local_states.clone(),
        dugite_network::handshake::n2c::N2C_V24,
    );
    let acquired = connection.run_acquire(target).await;
    acquired.expect("not refused")
}

/// The replies from `state` to every ledger query without an argument, by tag, to the two
/// hard-fork queries (39: the era history, 40: the era), and to `GetEraStart` for each era
/// (41: Byron, to 48: Dijkstra).
async fn replies(h: &Harness, state: &AcquiredState) -> Vec<Result<Vec<u8>, String>> {
    let handler = h.node.query_handler.read().await.detached();
    let mut all: Vec<_> = (0..=38)
        .map(|tag| handler.handle_block_query(state, tag, &[]))
        .collect();
    // The protocol parameters, the whole NewEpochState, the consensus state.
    for tag in [3, 12, 13] {
        assert!(all[tag].is_ok(), "control: query {tag}: {:?}", all[tag]);
    }
    for tag in [0, 1] {
        let reply = handler.handle_query_hard_fork(state, &[0x81, tag]);
        assert!(reply.is_ok(), "control: hard-fork query {tag}");
        all.push(reply);
    }
    for era in 0..=7 {
        let reply = handler.handle_query_anytime(state, &[0x81, 0, era]);
        assert!(reply.is_ok(), "control: the start of era {era}");
        all.push(reply);
    }
    all
}

fn assert_same(then: &[Result<Vec<u8>, String>], now: &[Result<Vec<u8>, String>], what: &str) {
    assert_eq!(then.len(), now.len());
    for (query, (then, now)) in then.iter().zip(now).enumerate() {
        assert!(
            then == now,
            "{what}: query {query}: {then:02x?}, now {now:02x?}"
        );
    }
}

/// A block acquired when others have followed gives, byte for byte, the replies it gave while
/// it was the tip: within an epoch, in an epoch before, and the origin, which is the oldest
/// state of the window and so the immutable tip.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_block_gives_the_replies_it_gave_at_the_tip() {
    let mut h = node_at_the_origin(PV).await;
    let mut seen = Vec::new();
    let state = acquire(&h, &AcquireTarget::VolatileTip).await.unwrap();
    seen.push((
        AcquireTarget::SpecificPoint(CodecPoint::Origin),
        replies(&h, &state).await,
    ));
    drop(state);

    let mut parent = (0, Hash32::ZERO);
    let mut epochs = std::collections::BTreeSet::new();
    // Three blocks in each of two epochs. (The harness's pool has no stake in a third one.)
    for block_no in 1..=6 {
        let epoch = (block_no - 1) / 3;
        let from = (epoch * EPOCH_LENGTH).max(parent.0 + 1);
        let to = (epoch + 1) * EPOCH_LENGTH;
        let (slot, cbor) = h
            .honest_leader_block(Era::Conway, PV, from, to, block_no, parent.1)
            .await;
        parent = (slot, *h.deliver(&cbor).await.hash());
        assert_eq!(h.ledger_tip_point().await, point(parent), "control");
        epochs.insert(h.ledger_epoch().await);
        at_tip(&h, true);
        let state = acquire(&h, &at(parent)).await.unwrap();
        assert_eq!(state.tip.point, point(parent));
        seen.push((at(parent), replies(&h, &state).await));
    }
    assert_eq!(epochs.len(), 2, "control: {epochs:?}");
    // Not only the tip differs: the NewEpochState names no block, but counts each pool's.
    for (i, (target, then)) in seen.iter().enumerate() {
        for (other, its) in &seen[..i] {
            let differ = then[12] != its[12];
            assert!(differ, "control: {target:?} and {other:?} have one state");
        }
    }

    // None of the states above is given out again.
    h.node.local_states.forget().await;
    let builds = count_builds(&h);
    for (target, then) in &seen {
        let state = acquire(&h, target).await.expect("in the window");
        assert_same(then, &replies(&h, &state).await, &format!("{target:?}"));
    }
    assert_eq!(builds.load(Ordering::SeqCst), seen.len(), "control: built");

    let state = acquire(&h, &AcquireTarget::ImmutableTip).await.unwrap();
    assert_eq!(state.tip.point, Point::Origin, "not the tip");
    assert_same(&seen[0].1, &replies(&h, &state).await, "the immutable tip");
}

/// The same across a hard fork: the older block's era history does not know the new era.
///
/// The Babbage block knows of the fork, and so does its era history: with the tip's in its
/// place only `GetEraStart` for Conway (query 47) has another reply, none.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_of_the_era_before_gives_the_replies_it_gave_at_the_tip() {
    let mut h = node_at_the_origin(8).await;
    let first = h.bootstrap(Era::Babbage, 8).await;
    h.schedule_hard_fork(9).await;
    // The votes are in the live ledger alone.
    h.node.reanchor_ledger_seq("test setup").await;
    at_tip(&h, true);
    let state = acquire(&h, &at(first)).await.unwrap();
    let then = replies(&h, &state).await;
    drop(state);
    // Conway starts at the fork: `Just (Bound 100 s, slot 100, epoch 1, Peras round 0)`. Nothing
    // is known of the start of Dijkstra, two eras on: `Nothing`.
    let fork = "81841b00005af3107a400018640100";
    assert_eq!(then[47], Ok(hex::decode(fork).unwrap()), "Conway's start");
    assert_eq!(then[48], Ok(vec![0x80]), "Dijkstra's start");

    let (from, to) = (EPOCH_LENGTH, 2 * EPOCH_LENGTH);
    let (_, cbor) = h
        .honest_leader_block(Era::Conway, 9, from, to, 2, first.1)
        .await;
    h.deliver(&cbor).await;
    assert_eq!(h.ledger_era().await, Era::Conway, "control");
    at_tip(&h, true);
    let tip = acquire(&h, &AcquireTarget::VolatileTip).await.unwrap();
    let eras = |replies: &[Result<Vec<u8>, String>]| replies[39..].to_vec();
    assert_ne!(eras(&replies(&h, &tip).await), eras(&then), "control");

    let state = acquire(&h, &at(first)).await.expect("in the window");
    assert_same(&then, &replies(&h, &state).await, "the Babbage block");
}

/// A block of a fork the node has stored but not selected is not on the chain, though the
/// database has it.
#[tokio::test(flavor = "multi_thread")]
async fn a_stored_block_of_another_fork_is_not_on_the_chain() {
    let mut h = node_at_the_origin(PV).await;
    let first = h.bootstrap(Era::Conway, PV).await;
    let tip = next_block(&mut h, first, 2).await;
    // More than the 5 slots after the tip in which it could win.
    let (from, to) = (tip.0 + 20, tip.0 + 300);
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, PV, from, to, 2, first.1)
        .await;
    let fork = (slot, *h.deliver(&cbor).await.hash());
    assert_eq!(
        h.ledger_tip_point().await,
        point(tip),
        "control: a side fork"
    );
    assert!(h.node.chain_db.read().await.has_block(&fork.1), "control");
    at_tip(&h, true);
    let refused = acquire(&h, &at(fork)).await.err();
    assert_eq!(refused, Some(AcquireFailure::PointNotOnChain));
    assert!(acquire(&h, &at(first)).await.is_ok(), "the chain's own");
}

/// After a window was started anew at a block that is not immutable, neither the immutable tip
/// nor a block before the window is given: least of all another block's state.
#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_window_refuses_the_immutable_tip() {
    let mut h = node_at_the_origin(PV).await;
    let first = h.bootstrap(Era::Conway, PV).await;
    let second = next_block(&mut h, first, 2).await;
    h.node.reanchor_ledger_seq("test").await;
    let third = next_block(&mut h, second, 3).await;
    at_tip(&h, true);
    let too_old = Some(AcquireFailure::PointTooOld);
    let immutable = acquire(&h, &AcquireTarget::ImmutableTip).await.err();
    assert_eq!(immutable, too_old);
    assert_eq!(acquire(&h, &at(first)).await.err(), too_old);
    for block in [second, third] {
        let state = acquire(&h, &at(block)).await.expect("in the window");
        assert_eq!(state.tip.point, point(block));
    }
}

/// Clients at the same older block share one state, built once, and nothing keeps it when
/// they are gone. The tip's state stays the tip's.
#[tokio::test(flavor = "multi_thread")]
async fn clients_at_one_older_block_share_its_state() {
    let mut h = node_at_the_origin(PV).await;
    let first = h.bootstrap(Era::Conway, PV).await;
    let tip = next_block(&mut h, first, 2).await;
    at_tip(&h, true);
    assert_eq!(acquired_tip(&h).await, point(tip));
    let builds = count_builds(&h);
    let clients: Vec<_> = (0..10)
        .map(|_| {
            let states = h.node.local_states.clone();
            tokio::spawn(async move { states.acquire(&at(first)).await })
        })
        .collect();
    let mut held = Vec::new();
    for client in clients {
        held.push(
            client
                .await
                .unwrap()
                .expect("a state")
                .expect("in the window"),
        );
    }
    assert!(held
        .iter()
        .all(|state| Arc::ptr_eq(&state.state, &held[0].state)));
    assert_eq!(held[0].tip.point, point(first));
    assert_eq!(builds.load(Ordering::SeqCst), 1);
    assert_eq!(acquired_tip(&h).await, point(tip));
    assert_eq!(builds.load(Ordering::SeqCst), 1, "the tip's was kept");

    let gone = Arc::downgrade(&held[0].state);
    drop(held);
    assert_eq!(gone.strong_count(), 0, "the node keeps an older state");
    assert!(acquire(&h, &at(first)).await.is_ok());
    assert_eq!(builds.load(Ordering::SeqCst), 2);
}

/// `openStateRefAtTarget` over a window of `k = 3`: blocks 1 to 5 at slots 10 to 50, so the
/// window begins at block 2.
#[test]
fn a_target_is_found_in_the_window_or_judged_by_its_slot() {
    use dugite_ledger::ledger_seq::{LedgerDelta, LedgerSeq};
    use dugite_primitives::protocol_params::ProtocolParameters;
    use dugite_primitives::time::BlockNo;
    use AcquireTarget::{ImmutableTip, SpecificPoint, VolatileTip};

    let block = |n: u8| (u64::from(n) * 10, Hash32::from_bytes([n; 32]));
    let push = |seq: &mut LedgerSeq, n: u8| {
        let (slot, hash) = block(n);
        seq.push(LedgerDelta::new(SlotNo(slot), hash, BlockNo(n.into())));
    };
    fn found(before_tip: usize, point: Point) -> Result<Found, NotFound> {
        Ok(Found { before_tip, point })
    }
    fn refused(failure: AcquireFailure, window_restarted: bool) -> Result<Found, NotFound> {
        Err(NotFound {
            failure,
            window_restarted,
        })
    }
    let (too_old, not_on_chain) = (AcquireFailure::PointTooOld, AcquireFailure::PointNotOnChain);

    let ledger = dugite_ledger::LedgerState::new(ProtocolParameters::mainnet_defaults());
    let mut seq = LedgerSeq::with_defaults(ledger, 3);
    for n in 1..=2 {
        push(&mut seq, n);
    }
    // Before the window is full it begins at the origin.
    assert_eq!(
        find(&seq, &ImmutableTip, &Point::Origin),
        found(2, Point::Origin)
    );
    let origin = SpecificPoint(CodecPoint::Origin);
    assert_eq!(find(&seq, &origin, &Point::Origin), found(2, Point::Origin));
    let zeros = SpecificPoint(CodecPoint::Specific(0, [0; 32]));
    let absent = refused(not_on_chain.clone(), false);
    assert_eq!(find(&seq, &zeros, &Point::Origin), absent);

    for n in 3..=5 {
        push(&mut seq, n);
    }
    // The ImmutableDB lags or is level, the answers are the same.
    for immutable in [Point::Origin, point(block(1)), point(block(2))] {
        let find = |target: AcquireTarget| find(&seq, &target, &immutable);
        assert_eq!(find(VolatileTip), found(0, point(block(5))));
        assert_eq!(find(ImmutableTip), found(3, point(block(2))));
        for n in 2..=5u8 {
            assert_eq!(
                find(at(block(n))),
                found(5 - usize::from(n), point(block(n)))
            );
        }
        assert_eq!(find(origin.clone()), refused(too_old.clone(), false));
        assert_eq!(find(at(block(1))), refused(too_old.clone(), false));
        // A made-up hash in the slot before the window's first, in that slot, inside, after.
        for (slot, failure) in [
            (19, &too_old),
            (20, &not_on_chain),
            (30, &not_on_chain),
            (60, &not_on_chain),
        ] {
            let made_up = at((slot, Hash32::from_bytes([0xEE; 32])));
            assert_eq!(
                find(made_up),
                refused(failure.clone(), false),
                "slot {slot}"
            );
        }
    }
    // The ImmutableDB is ahead, as it can be after a start: the window begins at its tip.
    let ahead = point(block(3));
    assert_eq!(find(&seq, &ImmutableTip, &ahead), found(2, ahead.clone()));
    let before = find(&seq, &at(block(2)), &ahead);
    assert_eq!(before, refused(too_old.clone(), false));

    // A window started anew at block 5 (the anchor's state is the tip's then).
    let tip = seq.tip_state();
    seq.reset_anchor(tip);
    push(&mut seq, 6);
    let immutable = point(block(2));
    let lost = refused(too_old.clone(), true);
    assert_eq!(find(&seq, &ImmutableTip, &immutable), lost);
    assert_eq!(find(&seq, &at(block(4)), &immutable), lost);
    let old = find(&seq, &at(block(1)), &immutable);
    assert_eq!(old, refused(too_old, false), "too old for cardano-node too");
    // Not lost when the block it began at is immutable, and not once it is full.
    let level = point(block(5));
    assert_eq!(find(&seq, &ImmutableTip, &level), found(1, level.clone()));
    push(&mut seq, 7);
    push(&mut seq, 8);
    assert_eq!(find(&seq, &ImmutableTip, &immutable), found(3, level));
    // Nor after a rollback in a window that has been full.
    push(&mut seq, 9);
    seq.rollback(2);
    let start = point(block(6));
    assert_eq!(find(&seq, &ImmutableTip, &immutable), found(1, start));
}

/// The replies to the three UTxO queries: the whole set, the outputs at the harness spender's
/// address, and three inputs of which the first is spent by the block of the test.
async fn utxo_replies(
    h: &Harness,
    state: &AcquiredState,
    created: &TransactionInput,
) -> Vec<Vec<u8>> {
    let mut addresses = Vec::new();
    minicbor::Encoder::new(&mut addresses)
        .array(1)
        .unwrap()
        .bytes(&output_to(&spender(), 0).address.to_bytes())
        .unwrap();
    let mut inputs = Vec::new();
    let mut enc = minicbor::Encoder::new(&mut inputs);
    enc.array(3).unwrap();
    for asked in [&input(1), &input(2), created] {
        enc.array(2).unwrap();
        enc.bytes(asked.transaction_id.as_bytes()).unwrap();
        enc.u32(asked.index).unwrap();
    }
    let handler = h.node.query_handler.read().await.detached();
    [(7, &[][..]), (6, &addresses[..]), (15, &inputs[..])]
        .into_iter()
        .map(|(tag, arg)| {
            let reply = handler.handle_block_query(state, tag, arg);
            reply.unwrap_or_else(|e| panic!("query {tag}: {e}"))
        })
        .collect()
}

/// A client keeps the UTxO set it has acquired: when the acquired block is undone by an
/// ordinary fork switch, and when the window is started anew behind an older one. The first
/// UTxO query after that ended the client's connection.
#[tokio::test(flavor = "multi_thread")]
async fn an_acquired_utxo_set_outlives_a_fork_switch_and_a_new_window() {
    let mut h = node_at_the_origin(PV).await;
    fund(&h, &[1, 2]).await;
    let first = h.bootstrap(Era::Conway, PV).await;
    // X spends one of the two outputs.
    let (from, to) = (first.0 + 1, first.0 + 200);
    let (slot, _) = h
        .honest_leader_block(Era::Conway, PV, from, to, 2, first.1)
        .await;
    let spend = signed_spend(&spender(), input(1), 10_000_000);
    let created = TransactionInput {
        transaction_id: spend.hash,
        index: 0,
    };
    let cbor = forge_with(&mut h, slot, 2, first.1, vec![spend]).await;
    let x = (slot, *h.deliver(&cbor).await.hash());
    assert_eq!(h.ledger_tip_point().await, point(x), "control: X applied");
    at_tip(&h, true);

    let at_first = acquire(&h, &at(first)).await.unwrap();
    let at_x = acquire(&h, &AcquireTarget::VolatileTip).await.unwrap();
    assert_eq!(at_x.tip.point, point(x));
    let first_then = utxo_replies(&h, &at_first, &created).await;
    let x_then = utxo_replies(&h, &at_x, &created).await;
    for (first, x) in first_then.iter().zip(&x_then) {
        assert_ne!(first, x, "control: X changed the set");
    }

    // P and Q on the first block: a longer chain, without the spend.
    let (from, to) = (x.0 + 20, x.0 + 300);
    let (p_slot, p_cbor) = h
        .honest_leader_block(Era::Conway, PV, from, to, 2, first.1)
        .await;
    let p = *h.deliver(&p_cbor).await.hash();
    assert_eq!(h.ledger_tip_point().await, point(x), "control: P loses");
    let (from, to) = (p_slot + 1, p_slot + 200);
    let (q_slot, q_cbor) = h.honest_leader_block(Era::Conway, PV, from, to, 3, p).await;
    let q = (q_slot, *h.deliver(&q_cbor).await.hash());
    assert_eq!(h.ledger_tip_point().await, point(q), "control: switched");
    at_tip(&h, true);

    assert_eq!(utxo_replies(&h, &at_x, &created).await, x_then, "undone");
    assert_eq!(utxo_replies(&h, &at_first, &created).await, first_then);
    let undone = acquire(&h, &at(x)).await.err();
    assert_eq!(undone, Some(AcquireFailure::PointNotOnChain), "not again");

    h.node.reanchor_ledger_seq("test").await;
    assert_eq!(utxo_replies(&h, &at_first, &created).await, first_then);
    assert_eq!(utxo_replies(&h, &at_x, &created).await, x_then);

    // A view keeps the store's files, so none may be left when the clients have released.
    let views = [&at_first, &at_x].map(|state| {
        let held = state.utxos.as_ref().expect("control: the store has views");
        Arc::downgrade(held)
    });
    drop((at_first, at_x));
    assert!(views.iter().all(|view| view.upgrade().is_none()), "let go");
}

/// A client that leaves without `MsgRelease` or `MsgDone`, as one that is killed does, leaves
/// nothing behind: the connection's end lets go of the UTxO set it had acquired. Through the
/// node's own connection handler and a real socket.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_leaves_without_a_release_lets_go_of_its_utxo_set() {
    let mut h = node_at_the_origin(PV).await;
    fund(&h, &[1, 2]).await;
    h.bootstrap(Era::Conway, PV).await;
    at_tip(&h, true);

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("node.socket");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let (magic, states) = (h.node.network_magic, h.node.local_states.clone());
    let provider = Arc::new(super::serve::ChainDBBlockProvider {
        chain_db: h.node.chain_db.clone(),
    });
    let validator = Arc::new(h.node.ledger_tx_validator());
    let (mempool, metrics) = (h.node.mempool.clone(), h.node.metrics.clone());
    let (_blocks, blocks) = tokio::sync::broadcast::channel(1);
    let (_rollbacks, rollbacks) = tokio::sync::broadcast::channel(1);
    let connection = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        super::Node::handle_n2c_connection(
            stream, magic, states, provider, mempool, validator, blocks, rollbacks, metrics,
        )
        .await
    });

    let mut client = dugite_network::N2CClient::connect(&socket, magic)
        .await
        .unwrap();
    client.acquire().await.unwrap();
    client.query_utxo_whole().await.expect("answered");
    let held = || {
        let given = h.node.local_states.utxos_given.lock().unwrap();
        assert_eq!(given.len(), 1, "control: the store has views");
        given[0].strong_count()
    };
    assert_ne!(held(), 0, "control: the client holds it");

    drop(client);
    let end = tokio::time::timeout(Duration::from_secs(5), connection).await;
    end.expect("the connection ends").unwrap().unwrap();
    // The connection's tasks are aborted at its end, and go a moment later.
    let left = Instant::now();
    while held() != 0 {
        assert!(left.elapsed() < Duration::from_secs(5), "still held");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
