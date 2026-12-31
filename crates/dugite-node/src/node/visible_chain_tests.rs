//! The visible chain ends where the ledger does, whatever way the ledger got there.
//!
//! Every other test of this crate checks it too: a fault that a node finds in its visible chain
//! fails the test when the node is dropped (`Shadow`).

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;

use super::announce_order_tests::pool_a_refused_block;
use super::body_binding_tests::{forge_with, missing_input_spend, point};
use super::deferred_phase2_tests::{
    deferring_harness, deliver_deferred, poison, utxo, window_then_fork,
};
use super::era_tag_tests::{Harness, EPOCH_LENGTH};
use super::gap_bridge_tests::store_unapplied;
use super::startup_replay_tests::extend;
use super::visible_chain::Step;

const PV: u64 = 10;

async fn visible(h: &Harness) -> Point {
    h.node.chain_db.read().await.visible_tip()
}

/// The ledger, the selected chain and the visible chain end at `tip`, and the tick finds nothing.
async fn assert_all_at(h: &Harness, tip: Point) {
    assert_eq!(h.ledger_tip_point().await, tip, "the ledger");
    assert_eq!(h.chain_db_tip_point().await, tip, "the selected chain");
    assert_eq!(visible(h).await, tip, "the visible chain");
    h.node.check_visible_chain().await;
    assert_eq!(h.node.visible_chain.take_faults(), [""; 0]);
    assert_eq!(visible(h).await, tip, "the visible chain after a tick");
}

async fn node() -> (Harness, (u64, Hash32)) {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    (h, a)
}

/// A block that extends the chain, one that does not win, and the switch to its child.
#[tokio::test(flavor = "multi_thread")]
async fn it_follows_an_extension_and_a_switch() {
    let (mut h, a) = node().await;
    assert_all_at(&h, point(a)).await;
    let b = extend(&mut h, a.0 + 1, 2, a.1).await;
    assert_all_at(&h, point(b)).await;

    let from = b.0 + 20;
    let (slot, side) = h
        .honest_leader_block(Era::Conway, PV, from, from + 300, 2, a.1)
        .await;
    let side = *h.deliver(&side).await.hash();
    assert_all_at(&h, point(b)).await;
    let (slot, child) = h
        .honest_leader_block(Era::Conway, PV, slot + 1, slot + 300, 3, side)
        .await;
    let child = *h.deliver(&child).await.hash();
    assert_all_at(&h, point((slot, child))).await;
    let shown = h.node.chain_db.read().await.visible_volatile_blocks();
    assert_eq!(shown, [a.1, side, child]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_block_is_never_visible() {
    let (mut h, a) = node().await;
    let (slot, _) = h
        .honest_leader_block(Era::Conway, PV, a.0 + 1, a.0 + 200, 2, a.1)
        .await;
    let bad = forge_with(&mut h, slot, 2, a.1, vec![missing_input_spend()]).await;
    let bad = h.deliver(&bad).await;
    assert!(h.is_marked_invalid(bad.hash()).await, "control");
    assert_all_at(&h, point(a)).await;
}

/// A fork is refused in the middle. The old chain comes back, or the fork's valid part is the
/// better one. In between the visible chain does not move: peers would be sent back for nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_that_fails_shows_only_where_it_settles() {
    for valid in [1, 2] {
        let (mut h, a) = node().await;
        let x = extend(&mut h, a.0 + 1, 2, a.1).await;
        // `valid` good blocks, then a refused one, then one more.
        let (mut from, mut parent, mut tip) = (x.0 + 20, a.1, x);
        let mut last = vec![];
        for number in 2..=valid + 3 {
            let (slot, good) = h
                .honest_leader_block(Era::Conway, PV, from, from + 300, number, parent)
                .await;
            let cbor = match number == valid + 2 {
                true => forge_with(&mut h, slot, number, parent, vec![missing_input_spend()]).await,
                false => good,
            };
            let block = h.decode(&cbor).unwrap();
            if number == valid + 1 && valid == 2 {
                tip = (slot, *block.hash());
            }
            (from, parent) = (slot + 1, *block.hash());
            if number == valid + 3 {
                last = cbor;
                break;
            }
            // Stored without a selection.
            let (at, no) = (block.slot(), block.block_number());
            let mut db = h.node.chain_db.write().await;
            let add = db.add_block(*block.hash(), at, no, *block.prev_hash(), cbor);
            add.unwrap();
        }
        assert_all_at(&h, point(x)).await;
        h.deliver(&last).await;
        assert_all_at(&h, point(tip)).await;
    }
}

/// Our own blocks, a good one and one that our ledger refuses.
#[tokio::test(flavor = "multi_thread")]
async fn it_shows_a_forged_block_and_no_refused_one() {
    let mut h = Harness::new(9).await;
    let parent = h.bootstrap(Era::Conway, 9).await;
    pool_a_refused_block(&mut h).await;
    let before = h.node.mempool.len();
    let mut slot = parent.0;
    // The refused block's txs leave the pool with it.
    while h.node.mempool.len() == before {
        slot += 1;
        assert!(slot < EPOCH_LENGTH - 1, "the node leads a slot");
        h.node.try_forge_block_at(SlotNo(slot)).await;
    }
    assert_all_at(&h, point(parent)).await;
    let own = h.forge_first_block_in(slot + 1, EPOCH_LENGTH - 1).await;
    assert_all_at(&h, point(own.expect("a slot to lead"))).await;
}

/// Deferred blocks are applied and selected, and shown once their scripts have run.
#[tokio::test(flavor = "multi_thread")]
async fn it_waits_for_the_scripts_of_deferred_blocks() {
    for refused in [None, Some(1)] {
        let (mut h, a) = deferring_harness().await;
        let b = deliver_deferred(&mut h, a, 2, None).await;
        let b = (b.slot().0, *b.hash());
        let c = deliver_deferred(&mut h, b, 3, Some(utxo(0x46))).await;
        assert_eq!(visible(&h).await, point(a));
        h.node.check_visible_chain().await;
        assert_eq!(visible(&h).await, point(a), "nor by a tick");
        if let Some(at) = refused {
            poison(&mut h, at);
        }
        h.node.flush_pending_phase2(false, None).await;
        let end = match refused {
            Some(_) => point(b),
            None => point((c.slot().0, *c.hash())),
        };
        assert_all_at(&h, end).await;
    }
}

/// The flush in front of a switch: confirmed, a refusal on the fork that is left, and one of
/// the block that both forks have.
#[tokio::test(flavor = "multi_thread")]
async fn it_follows_a_switch_over_deferred_blocks() {
    for refused in [None, Some(1), Some(0)] {
        let (mut h, a) = deferring_harness().await;
        let (_, (slot, cbor)) = window_then_fork(&mut h, a, 0).await;
        assert_eq!(visible(&h).await, point(a));
        if let Some(at) = refused {
            poison(&mut h, at);
        }
        let tip = *h.deliver(&cbor).await.hash();
        let end = match refused {
            Some(0) => point(a),
            _ => point((slot, tip)),
        };
        assert_all_at(&h, end).await;
    }
}

/// A block that fails to apply as the first of a window leaves its anchor behind.
#[tokio::test(flavor = "multi_thread")]
async fn an_anchor_without_a_window_holds_nothing_back() {
    let (mut h, a) = node().await;
    h.node.pending_phase2_anchor = Some(Point::Origin);
    let b = extend(&mut h, a.0 + 1, 2, a.1).await;
    assert_all_at(&h, point(b)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn it_starts_where_the_ledger_does() {
    let (mut h, a) = node().await;
    let b = extend(&mut h, a.0 + 1, 2, a.1).await;
    // A start has no visible chain yet. The ledger may be behind the store.
    {
        let mut db = h.node.chain_db.write().await;
        db.hide_blocks(&[a.1]);
        assert_eq!(db.visible_tip(), Point::Origin, "control");
    }
    assert!(h.node.handle_ledger_rollback(&point(a)).await, "control");
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    h.node.settle_chain_db_with_ledger(&stopped).await;
    assert_all_at(&h, point(a)).await;
    h.node.reprocess_stored_blocks().await;
    assert_all_at(&h, point(b)).await;
}

/// The checks of the tick are not vacuous: a forgotten step, and a refused block that is
/// visible.
#[tokio::test(flavor = "multi_thread")]
async fn the_tick_finds_what_was_forgotten() {
    let (mut h, a) = node().await;
    let b = extend(&mut h, a.0 + 1, 2, a.1).await;
    h.node.chain_db.write().await.hide_blocks(&[b.1]);
    h.node.check_visible_chain().await;
    h.node.visible_chain.assert_one_fault("was not shown");
    assert_eq!(visible(&h).await, point(b), "and makes up for it");

    let handle = h.node.chain_sel_handle.clone().unwrap();
    let mut cache = handle.invalid_cache.write().await;
    cache.insert(b.1, SlotNo(b.0), "test".into());
    drop(cache);
    h.node.check_visible_chain().await;
    h.node.visible_chain.assert_one_fault("was visible");
    assert_eq!(visible(&h).await, point(a), "and takes it off");
}

/// A ledger on a worse chain than the visible one: an error if the selection has settled there,
/// and none while the stored blocks are still to be looked at.
#[tokio::test(flavor = "multi_thread")]
async fn a_worse_chain_is_not_shown() {
    let (mut h, a) = node().await;
    let b = extend(&mut h, a.0 + 1, 2, a.1).await;
    h.node.truncate_selected_chain(&point(a)).await;
    let _ = h.node.visible_chain.take_faults();
    for (unsettled, faults) in [(1, 0), (0, 1)] {
        h.node.unsettled_selections = unsettled;
        h.node.show_applied_chain(Step::Settled).await;
        let found = h.node.visible_chain.take_faults();
        assert_eq!(found.len(), faults, "{found:?}");
        assert_eq!(visible(&h).await, point(b));
    }
    h.node.reprocess_stored_blocks().await;
    assert_all_at(&h, point(b)).await;
}

/// The time from a block's adoption to its announcement, and the part of the step in it.
/// `cargo test --release -- --ignored --nocapture the_time_to_the_announcement`
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement"]
async fn the_time_to_the_announcement() {
    let (mut h, mut tip) = node().await;
    let (tx, _rx) = tokio::sync::broadcast::channel(1024);
    h.node.block_announcement_tx = Some(tx);
    for number in 2..150 {
        tip = extend(&mut h, tip.0 + 1, number, tip.1).await;
    }
    let times = std::mem::take(&mut *h.node.visible_chain.times.lock());
    assert!(times.len() > 100);
    for (what, of) in [("adoption to announcement", 0), ("the step", 1)] {
        let mut of: Vec<_> = times.iter().map(|t| [t.0, t.1][of]).collect();
        of.sort();
        let (median, worst) = (of[of.len() / 2], of[of.len() - 1]);
        println!("{what}: median {median:?}, worst {worst:?}");
    }
}

/// Whoever refuses a visible block takes it off, before the ledger has gone back.
#[tokio::test(flavor = "multi_thread")]
async fn a_visible_block_that_is_refused_is_taken_off() {
    let (mut h, a) = node().await;
    let b = extend(&mut h, a.0 + 1, 2, a.1).await;
    let c = extend(&mut h, b.0 + 1, 3, b.1).await;
    assert_eq!(visible(&h).await, point(c), "control");
    let at = (SlotNo(b.0), b.1);
    let cause = dugite_storage::InvalidCause::Block;
    h.node.mark_block_invalid(at, "test", cause).await;
    assert_eq!(visible(&h).await, point(a));
}

/// The way to a point ahead of the ledger goes over the stored blocks, which it applies.
#[tokio::test(flavor = "multi_thread")]
async fn it_follows_a_ledger_that_catches_up_over_stored_blocks() {
    let (mut h, a) = node().await;
    let b = store_unapplied(&mut h, a, 2, vec![]).await;
    h.node.check_visible_chain().await;
    assert_eq!(visible(&h).await, point(a), "stored and selected only");
    h.node.rollback_ledger_and_settle(&point(b)).await;
    assert_all_at(&h, point(b)).await;
}
