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

use super::connection_lifecycle::{
    fetch_range_connects_via_chain_db, select_fetch_runs, settled_hashes, PendingHeader,
};
use super::era_tag_tests::{wire_block_no, Harness};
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

/// A peer sends a block whose number the ImmutableDB has reached. It is ignored as
/// in cardano-node (`IgnoreBlockOlderThanImmTip`): the block is neither stored nor
/// marked invalid, the peer is not blamed, and BlockFetch does not ask for it
/// again, from this peer or another. One number higher, all of it is the opposite.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_the_immutable_tip_has_passed_is_ignored_without_blame() {
    let (mut h, t, fork) = left_t_for_a_fork(false).await;
    let mut tip = fork;
    for n in 9..=10 {
        tip = extend(&mut h, tip.0 + 1, n, tip.1).await;
    }
    h.node.run_background_maintenance().await;
    let imm = h.node.chain_db.read().await.get_immutable_tip();
    assert_eq!(imm.block_number, wire_block_no(8), "control");
    assert_eq!(imm.point, point(fork), "control: T is a dead fork");

    let mut headers = Vec::new();
    let mut prev = t.1;
    for n in [8, 9] {
        let from = tip.0 + 1;
        let (slot, cbor) = h
            .honest_leader_block(Era::Conway, PV, from, from + 200, n, prev)
            .await;
        let header = PendingHeader {
            slot,
            hash: *h.decode(&cbor).expect("decodes").hash().as_bytes(),
            header_cbor: vec![],
            body_size: None,
            prev_hash: Some(*prev.as_bytes()),
            block_no: Some(wire_block_no(n).0),
            is_ebb: false,
        };
        let failures = h.header_failures();
        let hash = *h.deliver(&cbor).await.hash();
        assert_eq!(h.header_failures(), failures);
        assert!(h.peer_rx.try_recv().is_err(), "block {n}: no blame");
        assert!(!h.is_marked_invalid(&hash).await, "block {n}");
        let stored = h.node.chain_db.read().await.has_block(&hash);
        assert_eq!(stored, n == 9, "block {n}");
        headers.push(header);
        prev = hash;
    }
    assert_eq!(h.chain_db_tip_point().await, point(tip), "nothing moved");
    assert_eq!(h.ledger_tip_point().await, point(tip));

    // The same two headers from another peer, and a third block after them.
    let next = PendingHeader {
        hash: [0xC3; 32],
        prev_hash: Some(headers[1].hash),
        block_no: Some(wire_block_no(10).0),
        ..headers[1].clone()
    };
    headers.push(next);
    // An EBB with the immutable tip's number is still wanted.
    headers.push(PendingHeader {
        hash: [0xEB; 32],
        is_ebb: true,
        ..headers[0].clone()
    });
    // Without a readable number only a stored block is left out.
    headers.push(PendingHeader {
        hash: [0xD0; 32],
        block_no: None,
        ..headers[0].clone()
    });
    let db = h.node.chain_db.read().await;
    let asked: Vec<[u8; 32]> =
        select_fetch_runs(&headers, |h| h.key().is_settled(&db), &Default::default())
            .into_iter()
            .flatten()
            .map(|h| h.hash)
            .collect();
    assert_eq!(asked, [[0xC3; 32], [0xEB; 32], [0xD0; 32]]);
    let keys: Vec<_> = headers.iter().map(|h| h.key()).collect();
    assert_eq!(
        settled_hashes(&keys, &db),
        [headers[0].hash, headers[1].hash].into()
    );
}
