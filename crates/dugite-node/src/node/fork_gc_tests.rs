//! A fork the node left stays stored while it can still win.
//!
//! cardano-node deletes blocks from the VolatileDB by slot, once the ImmutableDB
//! has passed them (`garbageCollectBlocks`, ouroboros-consensus 5.5.0.0
//! `ChainDB/Impl/Background.hs`), so a chain it switched away from is adopted
//! again as soon as it is extended past the selected one.

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;

use super::connection_lifecycle::fetch_range_connects_via_chain_db;
use super::era_tag_tests::Harness;
use super::startup_replay_tests::extend;

const PV: u64 = 10;
const K: u64 = 2;

fn point(p: (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(p.0), p.1)
}

/// A node with k = 2 on B1..B6, T (block 7), which has switched to the fork
/// T' (7', 8') off B6. With `gc_after_the_delay` a GC has run since, later than
/// the delay. Returns T and the tip of T'.
async fn left_t_for_a_fork(gc_after_the_delay: bool) -> (Harness, (u64, Hash32), (u64, Hash32)) {
    let mut h = Harness::new_with(PV, K, dugite_storage::StorageConfig::default()).await;
    h.node.volatile_retain_override = Some(K);
    let db = dugite_storage::ChainDB::open_with_config(
        &h.dir.path().join("chain-db-k2"),
        &dugite_storage::StorageConfig::default().immutable,
        K as usize,
    )
    .expect("open ChainDB with k = 2");
    *h.node.chain_db.write().await = db;

    let mut b6 = h.bootstrap(Era::Conway, PV).await;
    for n in 2..=6 {
        b6 = extend(&mut h, b6.0 + 1, n, b6.1).await;
    }
    let t = extend(&mut h, b6.0 + 1, 7, b6.1).await;
    h.node.run_background_maintenance().await;
    let mut fork = b6;
    for n in 7..=8 {
        let from = fork.0.max(t.0) + 1;
        let (slot, cbor) = h
            .honest_leader_block(Era::Conway, PV, from, from + 200, n, fork.1)
            .await;
        fork = (slot, *h.deliver(&cbor).await.hash());
    }
    assert_eq!(h.chain_db_tip_point().await, point(fork), "control: T'");
    assert_eq!(h.ledger_tip_point().await, point(fork));

    if gc_after_the_delay {
        let mut db = h.node.chain_db.write().await;
        db.expire_gc_schedule_for_test();
    }
    h.node.run_background_maintenance().await;
    let imm = h.node.chain_db.read().await.get_immutable_tip_point();
    assert_eq!(
        imm,
        Some(point(b6)),
        "control: T forks off the immutable tip"
    );
    (h, t, fork)
}

/// The peers extend T, which they announced before and do not announce again.
/// Returns whether BlockFetch asks for the blocks after T, whether the chain
/// adopts them, and whether the ledger follows.
async fn peers_extend_t(gc_after_the_delay: bool) -> (bool, bool, bool) {
    let (mut h, t, fork) = left_t_for_a_fork(gc_after_the_delay).await;

    let stored = h.node.chain_db.read().await.has_block(&t.1);
    let fetched = fetch_range_connects_via_chain_db(false, stored, false, false);

    let mut tip = t;
    for n in 8..=9 {
        let from = tip.0.max(fork.0) + 1;
        let (slot, cbor) = h
            .honest_leader_block(Era::Conway, PV, from, from + 200, n, tip.1)
            .await;
        tip = (slot, *h.deliver(&cbor).await.hash());
    }
    let adopted = h.chain_db_tip_point().await == point(tip);
    let followed = h.ledger_tip_point().await == point(tip);
    (fetched, adopted, followed)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fork_we_left_is_adopted_when_the_peers_extend_it() {
    assert_eq!(peers_extend_t(true).await, (true, true, true));
}

/// Control for the test above: the same steps before the delay has passed.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_we_just_left_is_adopted_when_the_peers_extend_it() {
    assert_eq!(peers_extend_t(false).await, (true, true, true));
}

/// Once the ImmutableDB has passed a fork, it is deleted a minute later, also when
/// the node moves no block to the ImmutableDB at that time.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_below_the_immutable_tip_is_deleted_on_an_idle_node() {
    let (mut h, t, mut tip) = left_t_for_a_fork(false).await;
    for n in 9..=11 {
        tip = extend(&mut h, tip.0 + 1, n, tip.1).await;
    }
    h.node.run_background_maintenance().await;
    let stored = |h: &Harness| {
        let db = h.node.chain_db.clone();
        async move { db.read().await.has_block(&t.1) }
    };
    let imm = h.node.chain_db.read().await.get_immutable_tip_point();
    assert!(imm.clone().unwrap().slot().unwrap().0 > t.0, "control");
    assert!(stored(&h).await, "not before the delay");

    let db = h.node.chain_db.clone();
    db.write().await.expire_gc_schedule_for_test();
    h.node.run_background_maintenance().await;
    assert_eq!(db.read().await.get_immutable_tip_point(), imm, "control");
    assert!(!stored(&h).await);
    assert_eq!(h.chain_db_tip_point().await, point(tip));
}
