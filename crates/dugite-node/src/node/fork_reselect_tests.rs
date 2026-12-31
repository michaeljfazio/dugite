//! After a fork replay is abandoned, chain selection runs again.
//!
//! The VolatileDB switch is committed before the fork is replayed, so a block
//! that fails mid-replay leaves the selected chain at the fork's intersection.
//! Haskell validates a candidate BEFORE it replaces the current chain: a bad
//! candidate leaves the current chain in place, or hands over its valid prefix
//! when that is preferred (`ChainSel.hs`, `chainSelection`'s `go`,
//! ouroboros-consensus 5.4.0.1). These tests drive the real node
//! (`apply_fetched_block`, `ChainSelHandle`, `apply_fork_switch_plan`) as
//! `body_binding_tests` does.

use dugite_primitives::block::Block;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;

use super::announce_order_tests::{fund, input};
use super::body_binding_tests::{forge_with, honest_and_substituted, missing_input_spend, point};
use super::era_tag_tests::Harness;
use super::forge_era_tests::signed_spend_with_ttl;
use super::rollback_window_tests::block_on;
use super::startup_replay_tests::{extend, signed_spend, spender};

const PV: u64 = 10;

/// Store `cbor` in the ChainDB without chain selection (a side-fork block
/// already held, as after an earlier fetch).
async fn store_only(h: &mut Harness, cbor: &[u8]) -> Block {
    let block = h.decode(cbor).unwrap();
    h.node
        .chain_db
        .write()
        .await
        .add_block(
            *block.hash(),
            block.slot(),
            block.block_number(),
            *block.prev_hash(),
            cbor.to_vec(),
        )
        .expect("store the block");
    block
}

/// Selected chain A -> X. The fork A -> P -> B -> E is longer and is switched
/// to when E arrives; B's stored copy carries a substituted body, so replay
/// removes it. P is as long as X and not better, so the current chain X stays
/// selected: the tip must not fall back to A.
#[tokio::test(flavor = "multi_thread")]
async fn failed_fork_replay_keeps_the_current_chain_when_the_prefix_is_not_better() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let x = extend(&mut h, a.0 + 1, 2, a.1).await;

    // P is more than the 5-slot Conway window after X: it cannot win a tiebreak.
    let (p_slot, p_cbor) = h
        .honest_leader_block(Era::Conway, PV, x.0 + 20, x.0 + 300, 2, a.1)
        .await;
    let p = h.deliver(&p_cbor).await;
    assert_eq!(h.ledger_tip_point().await, point(x), "P is a side fork");
    let (b_slot, b_honest, b_bad) = honest_and_substituted(&mut h, (p_slot, *p.hash()), 3).await;
    let b = h.decode(&b_honest).unwrap();
    let (_, e_cbor) = h
        .honest_leader_block(Era::Conway, PV, b_slot + 1, b_slot + 200, 4, *b.hash())
        .await;
    store_only(&mut h, &b_bad).await;

    h.deliver(&e_cbor).await;

    assert!(
        !h.node.chain_db.read().await.has_block(b.hash()),
        "the substituted copy is removed"
    );
    assert_eq!(
        h.ledger_tip_point().await,
        point(x),
        "the current chain stays selected; the tip does not fall back to the intersection"
    );
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
}

/// Selected chain A -> X (height 2). The fork A -> P1 -> P2 -> B -> E is
/// switched to when E arrives; B is a block that fails the ledger. The valid
/// prefix A -> P1 -> P2 (height 3) is longer than X, so it becomes the chain.
#[tokio::test(flavor = "multi_thread")]
async fn failed_fork_replay_adopts_the_valid_prefix_when_it_is_preferred() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let x = extend(&mut h, a.0 + 1, 2, a.1).await;

    let (p1_slot, p1_cbor) = h
        .honest_leader_block(Era::Conway, PV, x.0 + 20, x.0 + 300, 2, a.1)
        .await;
    let p1 = store_only(&mut h, &p1_cbor).await;
    let (p2_slot, p2_cbor) = h
        .honest_leader_block(Era::Conway, PV, p1_slot + 1, p1_slot + 200, 3, *p1.hash())
        .await;
    let p2 = store_only(&mut h, &p2_cbor).await;

    // B: a bound block that fails the ledger.
    let (b_slot, _) = h
        .honest_leader_block(Era::Conway, PV, p2_slot + 1, p2_slot + 200, 4, *p2.hash())
        .await;
    let b_cbor = forge_with(&mut h, b_slot, 4, *p2.hash(), vec![missing_input_spend()]).await;
    let b = store_only(&mut h, &b_cbor).await;
    let (_, e_cbor) = h
        .honest_leader_block(Era::Conway, PV, b_slot + 1, b_slot + 200, 5, *b.hash())
        .await;

    h.deliver(&e_cbor).await;

    assert!(h.is_marked_invalid(b.hash()).await, "B is rejected");
    assert_eq!(
        h.ledger_tip_point().await,
        point((p2_slot, *p2.hash())),
        "the valid prefix is longer than the old chain, so it is adopted"
    );
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
    assert_ne!(h.ledger_tip_point().await, point(x));
    let _: Hash32 = x.1;
}

/// A and its child B, both pooled: A spends a funded output, B spends A's change.
async fn pooled_parent_and_child(
    h: &Harness,
) -> (dugite_primitives::transaction::Transaction, Hash32) {
    fund(h, &[0x51]).await;
    let a = signed_spend(&spender(), input(0x51), 10_000_000);
    let change = dugite_primitives::transaction::TransactionInput {
        transaction_id: a.hash,
        index: 0,
    };
    let b = signed_spend(&spender(), change, 9_600_000);
    let b_hash = b.hash;
    for tx in [a.clone(), b] {
        h.node.mempool.add_tx(tx.hash, tx, 600).expect("pooled");
    }
    (a, b_hash)
}

/// Selected chain A -> X; the fork A -> P1 -> P2 -> P3 replaces it, and the FIRST of its three
/// blocks holds a pooled tx. The tx is confirmed, and its pooled child, whose input is now on
/// chain, stays (`revalidateTxsFor` re-applies the pool to the new ledger state).
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_confirms_the_txs_of_every_replayed_block() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let (tx, child) = pooled_parent_and_child(&h).await;
    let x = extend(&mut h, a.0 + 1, 2, a.1).await;
    let x = extend(&mut h, x.0 + 1, 3, x.1).await;

    let (p1_slot, p1_cbor) = block_on(&mut h, x.0 + 20, 2, a.1, vec![tx.clone()]).await;
    let p1 = store_only(&mut h, &p1_cbor).await;
    let (p2_slot, p2_cbor) = block_on(&mut h, p1_slot + 1, 3, *p1.hash(), vec![]).await;
    let p2 = store_only(&mut h, &p2_cbor).await;
    let (p3_slot, p3_cbor) = block_on(&mut h, p2_slot + 1, 4, *p2.hash(), vec![]).await;
    let p3 = h.deliver(&p3_cbor).await;

    assert_eq!(h.ledger_tip_point().await, point((p3_slot, *p3.hash())));
    assert_eq!(
        h.node.mempool.tx_hashes_ordered(),
        vec![child],
        "the confirmed tx left the pool and its child did not"
    );
}

/// The replay of the fork A -> P1 -> P2 -> P3 is cut short at P2 and the chain stays at X: P1,
/// which had applied, is not on the chain, so the tx it holds is not confirmed and stays pooled.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_that_fails_confirms_no_tx() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let (tx, child) = pooled_parent_and_child(&h).await;
    let x = extend(&mut h, a.0 + 1, 2, a.1).await;

    let (p1_slot, p1_cbor) = block_on(&mut h, x.0 + 20, 2, a.1, vec![tx.clone()]).await;
    let p1 = store_only(&mut h, &p1_cbor).await;
    let (p2_slot, p2_honest, p2_bad) =
        honest_and_substituted(&mut h, (p1_slot, *p1.hash()), 3).await;
    let p2 = h.decode(&p2_honest).unwrap();
    store_only(&mut h, &p2_bad).await;
    let (_, p3_cbor) = block_on(&mut h, p2_slot + 1, 4, *p2.hash(), vec![]).await;
    h.deliver(&p3_cbor).await;

    assert_eq!(h.ledger_tip_point().await, point(x), "the switch failed");
    assert_eq!(h.node.mempool.tx_hashes_ordered(), vec![tx.hash, child]);
}

/// The same failed switch, with a pooled tx that spends an output X made. The ledger is at A when
/// the replay is cut short and the output is gone from it, but the chain goes back to X: the tx
/// was never invalid on any chain the node selected, and stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_that_fails_keeps_the_txs_that_depend_on_the_current_chain() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let (tx, child) = pooled_parent_and_child(&h).await;
    let (_, x_cbor) = block_on(&mut h, a.0 + 1, 2, a.1, vec![tx]).await;
    let x = h.deliver(&x_cbor).await;
    let x = (x.slot().0, *x.hash());
    assert_eq!(h.ledger_tip_point().await, point(x));
    assert_eq!(h.node.mempool.tx_hashes_ordered(), vec![child]);

    let (p1_slot, p1_cbor) = block_on(&mut h, x.0 + 20, 2, a.1, vec![]).await;
    let p1 = store_only(&mut h, &p1_cbor).await;
    let (p2_slot, p2_honest, p2_bad) =
        honest_and_substituted(&mut h, (p1_slot, *p1.hash()), 3).await;
    let p2 = h.decode(&p2_honest).unwrap();
    store_only(&mut h, &p2_bad).await;
    let (_, p3_cbor) = block_on(&mut h, p2_slot + 1, 4, *p2.hash(), vec![]).await;
    h.deliver(&p3_cbor).await;

    assert!(
        !h.node.chain_db.read().await.has_block(p2.hash()),
        "the switch was tried and failed at P2"
    );
    assert_eq!(h.ledger_tip_point().await, point(x));
    assert_eq!(h.node.mempool.tx_hashes_ordered(), vec![child]);
}

/// Selected chain A -> X, and the stored fork A -> P1 -> P2, whose P2 is refused. A tx is pooled
/// that spends an output of X, and `expiring`, which does so before P1's slot.
struct EndsAtTheIntersection {
    h: Harness,
    a: (u64, Hash32),
    x: (u64, Hash32),
    fork: Vec<Hash32>,
    expiring: Hash32,
}

async fn ends_at_the_intersection(p2_fails_in_the_ledger: bool) -> EndsAtTheIntersection {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let (tx, child) = pooled_parent_and_child(&h).await;
    let (_, x_cbor) = block_on(&mut h, a.0 + 1, 2, a.1, vec![tx]).await;
    let x = h.deliver(&x_cbor).await;
    let x = (x.slot().0, *x.hash());
    assert_eq!(h.ledger_tip_point().await, point(x));
    fund(&h, &[0x52]).await;
    let ttl = dugite_primitives::time::SlotNo(x.0 + 10);
    let expiring = signed_spend_with_ttl(&spender(), input(0x52), 10_000_000, Some(ttl));
    let expiring_hash = expiring.hash;
    h.node
        .mempool
        .add_tx(expiring_hash, expiring, 600)
        .expect("pooled");
    assert_eq!(
        h.node.mempool.tx_hashes_ordered(),
        vec![child, expiring_hash]
    );

    let (p1_slot, p1_cbor) = block_on(&mut h, x.0 + 20, 2, a.1, vec![]).await;
    let p1 = store_only(&mut h, &p1_cbor).await;
    let p1 = (p1_slot, *p1.hash());
    let p2_cbor = if p2_fails_in_the_ledger {
        let (slot, _) = h
            .honest_leader_block(Era::Conway, PV, p1.0 + 1, p1.0 + 200, 3, p1.1)
            .await;
        forge_with(&mut h, slot, 3, p1.1, vec![missing_input_spend()]).await
    } else {
        honest_and_substituted(&mut h, p1, 3).await.2
    };
    let p2 = store_only(&mut h, &p2_cbor).await;

    h.node.chain_sel_handle = None;
    EndsAtTheIntersection {
        h,
        a,
        x,
        fork: vec![p1.1, *p2.hash()],
        expiring: expiring_hash,
    }
}

/// The replay is cut short at P2 and nothing is selected after it, so the node stays at A.
/// Metrics and mempool follow A: a tx that spends an output of X is gone, and one that expires
/// before P1 is not judged at P1's slot.
async fn a_switch_that_ends_at_the_intersection(p2_fails_in_the_ledger: bool) {
    let scene = ends_at_the_intersection(p2_fails_in_the_ledger).await;
    let (mut h, a) = (scene.h, scene.a);
    let a_slot = dugite_primitives::time::SlotNo(a.0);
    h.node
        .apply_fork_switch_plan(None, a.1, a_slot, vec![scene.x.1], scene.fork)
        .await;

    assert_eq!(h.ledger_tip_point().await, point(a));
    assert_eq!(h.node.mempool.tx_hashes_ordered(), vec![scene.expiring]);
    let slot = &h.node.metrics.slot_number;
    assert_eq!(slot.load(std::sync::atomic::Ordering::Relaxed), a.0);
    // With chain selection, X would have been selected again.
    let visible = &h.node.visible_chain;
    visible.assert_one_fault("settled on is not better than the visible one");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_switch_the_ledger_ends_at_the_intersection_is_followed() {
    a_switch_that_ends_at_the_intersection(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_switch_a_bad_body_ends_at_the_intersection_is_followed() {
    a_switch_that_ends_at_the_intersection(false).await;
}

/// The metrics and the state for local clients follow a switch before the pool does: the sync of
/// the pool waits for a submitter that is judging a tx, and nobody else may wait for that one.
///
/// The test takes the pool's lock each time the switch has given it back, and is first in line
/// for the next time while it holds it, until the switch is over and only the sync is left.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_is_shown_before_the_pool_has_followed_it() {
    use std::sync::atomic::Ordering::SeqCst;
    use std::time::Duration;
    let scene = ends_at_the_intersection(true).await;
    let (mut h, a) = (scene.h, scene.a);
    let node = &h.node;
    let (mempool, metrics) = (node.mempool.clone(), node.metrics.clone());
    let (states, switching) = (node.local_states.clone(), node.switching_fork.clone());
    let before = states.current().await.expect("a state").tip.point.clone();
    assert_eq!(before, point(scene.x), "control");
    let pooled = mempool.tx_hashes_ordered();

    let a_slot = dugite_primitives::time::SlotNo(a.0);
    let mut judging = mempool.lock_state().await;
    let mut switch =
        Box::pin(
            h.node
                .apply_fork_switch_plan(None, a.1, a_slot, vec![scene.x.1], scene.fork),
        );
    let mut held = 0;
    loop {
        held += 1;
        let waits = tokio::time::timeout(Duration::from_millis(200), &mut switch).await;
        assert!(waits.is_err(), "the sync waits for the submitter");
        if held > 1 && !switching.is_under_way() {
            break;
        }
        let mut next = std::pin::pin!(mempool.lock_state());
        assert!(futures::poll!(&mut next).is_pending(), "next in line");
        drop(judging);
        judging = tokio::select! {
            biased;
            guard = &mut next => guard,
            () = &mut switch => panic!("the switch has ended past the pool's lock"),
        };
    }
    let shown = async {
        loop {
            let slot = metrics.slot_number.load(SeqCst);
            let state = states.current().await.expect("a state").tip.point.clone();
            if (slot, &state) == (a.0, &point(a)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        shown = tokio::time::timeout(Duration::from_secs(20), shown) => {
            shown.expect("the metrics and the state for queries wait for the pool");
        }
        () = &mut switch => panic!("the sync waits for the submitter"),
    }
    assert_eq!(mempool.tx_hashes_ordered(), pooled, "not judged yet");

    drop(judging);
    switch.await;
    assert_eq!(mempool.tx_hashes_ordered(), vec![scene.expiring]);
    // With chain selection, X would have been selected again.
    let visible = &h.node.visible_chain;
    visible.assert_one_fault("settled on is not better than the visible one");
}
