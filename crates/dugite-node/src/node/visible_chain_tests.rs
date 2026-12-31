//! The visible chain ends where the ledger does, whatever way the ledger got there.
//!
//! Every other test of this crate checks it too: a fault that a node finds in its visible chain
//! fails the test when the node is dropped (`Shadow`).

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};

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
    let shown = h.node.visible_chain.our_tip().borrow().point.clone();
    assert_eq!(shown, tip, "for those who go by the tip");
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

/// Our chain `a`-`x`, and a fork from `a` that the node switches to when it gets `last`: `valid`
/// good blocks, then a refused one, then `last`.
struct FailingSwitch {
    x: (u64, Hash32),
    last: Vec<u8>,
    /// Where the switch ends.
    tip: (u64, Hash32),
}

async fn failing_switch(h: &mut Harness, a: (u64, Hash32), valid: u64) -> FailingSwitch {
    let x = extend(h, a.0 + 1, 2, a.1).await;
    let (mut from, mut parent, mut tip) = (x.0 + 20, a.1, x);
    for number in 2.. {
        let (slot, good) = h
            .honest_leader_block(Era::Conway, PV, from, from + 300, number, parent)
            .await;
        let cbor = match number == valid + 2 {
            true => forge_with(h, slot, number, parent, vec![missing_input_spend()]).await,
            false => good,
        };
        let block = h.decode(&cbor).unwrap();
        if number == valid + 1 && valid >= 2 {
            tip = (slot, *block.hash());
        }
        (from, parent) = (slot + 1, *block.hash());
        if number == valid + 3 {
            return FailingSwitch { x, last: cbor, tip };
        }
        // Stored without a selection.
        let (at, no) = (block.slot(), block.block_number());
        let mut db = h.node.chain_db.write().await;
        let add = db.add_block(*block.hash(), at, no, *block.prev_hash(), cbor);
        add.unwrap();
    }
    unreachable!()
}

/// A fork is refused in the middle. The old chain comes back, or the fork's valid part is the
/// better one. In between the visible chain does not move: peers would be sent back for nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_that_fails_shows_only_where_it_settles() {
    for valid in [1, 2] {
        let (mut h, a) = node().await;
        let switch = failing_switch(&mut h, a, valid).await;
        assert_all_at(&h, point(switch.x)).await;
        h.deliver(&switch.last).await;
        assert_all_at(&h, point(switch.tip)).await;
    }
}

/// While the ledger is on its way through a switch, whoever reads what the node publishes finds
/// the old tip: with the chain, the header check and the waiting headers get the new one at the
/// end, in one step.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_ledger_on_its_way_is_not_published() {
    for valid in [1, 4] {
        let (mut h, a) = node().await;
        let switch = failing_switch(&mut h, a, valid).await;
        let (ledger, headers) = (h.node.ledger_state.clone(), h.node.header_shadow.clone());
        let slots = h.node.ledger_tip_slot_tx.subscribe();
        let mut changes = headers.changes();
        let tips = h.node.visible_chain.our_tip();
        let published = move || (headers.own_tip().map(|tip| tip.slot.0), *slots.borrow());
        let done = std::sync::atomic::AtomicBool::new(false);
        let ends = [point(switch.x), point(switch.tip)];
        // The replay takes this lock after each block, and is stopped there: the test holds it,
        // and is next in line when it lets the replay have it.
        let fragment = h.node.chain_fragment.clone();
        let mut held = fragment.clone().read_owned().await;
        let watch = async {
            let (mut on_the_way, mut woken) = (0, 0);
            loop {
                while fragment.try_read().is_ok() {
                    if done.load(std::sync::atomic::Ordering::SeqCst) {
                        return (on_the_way, woken);
                    }
                    tokio::task::yield_now().await;
                }
                let tip = ledger.read().await.tip.point.clone();
                if !ends.contains(&tip) {
                    on_the_way += 1;
                    woken += usize::from(changes.has_changed().unwrap());
                    changes.borrow_and_update();
                    let old = switch.x.0;
                    assert_eq!(published(), (Some(old), Some(SlotNo(old))));
                    assert!(!tips.has_changed().unwrap(), "nor for the voter");
                }
                let mut next = std::pin::pin!(fragment.clone().read_owned());
                assert!(futures::poll!(&mut next).is_pending(), "next in line");
                drop(held);
                held = next.await;
            }
        };
        let switched = async {
            h.deliver(&switch.last).await;
            done.store(true, std::sync::atomic::Ordering::SeqCst);
        };
        let ((on_the_way, woken), ()) = tokio::join!(watch, switched);
        // Once after each block that applies, but for the last one if the switch ends there.
        assert_eq!(on_the_way, if valid == 1 { 1 } else { 6 }, "control");
        assert!(
            woken > 0,
            "a header that waits sees that the node is at work"
        );
        let new = switch.tip.0;
        assert_eq!(published(), (Some(new), Some(SlotNo(new))));
        assert_eq!(h.node.view().tip.point, point(switch.tip));
    }
}

/// The ledger is behind the selected chain `a`-`b`-`c` when a fork from `b` wins. On its way it
/// applies `b`, which is better than the visible `a`, and it is back there when the fork is
/// refused. Whoever sees `b` then finds the header check and the queue's slot there too.
#[tokio::test(flavor = "multi_thread")]
async fn a_stored_block_on_the_way_is_shown_at_the_end_of_the_switch() {
    let (mut h, a) = node().await;
    let b = store_after(&mut h, a, 2, false).await;
    let c = store_after(&mut h, b, 3, false).await;
    assert_eq!(h.chain_db_tip_point().await, point(c), "control");
    // Not a candidate again: the switch ends at `b`.
    let invalid = h.node.chain_sel_handle.clone().unwrap().invalid_cache;
    invalid
        .write()
        .await
        .insert(c.1, SlotNo(c.0), "test".into());
    let bad = store_after(&mut h, (c.0, b.1), 3, true).await;
    store_after(&mut h, bad, 4, false).await;
    assert_eq!(h.ledger_tip_point().await, point(a), "control");

    let headers = h.node.header_shadow.clone();
    let slots = h.node.ledger_tip_slot_tx.subscribe();
    let mut tips = h.node.visible_chain.our_tip();
    let published = move || (headers.own_tip().map(|tip| tip.slot.0), *slots.borrow());
    assert_eq!(published(), (Some(a.0), Some(SlotNo(a.0))), "control");
    let see = async {
        let seen = tips.wait_for(|tip| tip.point == point(b)).await;
        drop(seen.unwrap());
        published()
    };
    let (seen, ()) = tokio::join!(biased; see, h.node.reprocess_stored_blocks());
    assert_eq!(seen, (Some(b.0), Some(SlotNo(b.0))));
    assert!(h.is_marked_invalid(&bad.1).await, "control");
    assert_all_at(&h, point(b)).await;
}

/// Store a block after `parent`, a good or a refused one, without a selection. It is selected if
/// it extends the selected chain.
async fn store_after(
    h: &mut Harness,
    parent: (u64, Hash32),
    number: u64,
    bad: bool,
) -> (u64, Hash32) {
    let (from, to) = (parent.0 + 1, parent.0 + 300);
    let (slot, mut cbor) = h
        .honest_leader_block(Era::Conway, PV, from, to, number, parent.1)
        .await;
    if bad {
        cbor = forge_with(h, slot, number, parent.1, vec![missing_input_spend()]).await;
    }
    let block = h.decode(&cbor).unwrap();
    let mut db = h.node.chain_db.write().await;
    let add = db.add_block(
        *block.hash(),
        block.slot(),
        block.block_number(),
        parent.1,
        cbor,
    );
    add.unwrap();
    (slot, *block.hash())
}

/// A switch over several epochs: headers in each of them can be checked afterwards, though the
/// ledger at its end has the views of its own epoch and the next only.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_over_epochs_keeps_their_views() {
    let ((mut h, a), (mut twin, same)) = (node().await, node().await);
    assert_eq!(a, same, "control");
    let x = extend(&mut h, a.0 + 1, 2, a.1).await;
    let mut parent = a.1;
    for epoch in 1..=3 {
        let from = epoch * EPOCH_LENGTH + 1;
        let (slot, cbor) = twin
            .honest_leader_block(Era::Conway, PV, from, from + 90, epoch + 1, parent)
            .await;
        let block = twin.deliver(&cbor).await;
        if epoch == 3 {
            assert_all_at(&h, point(x)).await;
            assert!(!h.node.header_shadow.keeps_view(2), "control");
            h.deliver(&cbor).await;
            assert_all_at(&h, point((slot, *block.hash()))).await;
            break;
        }
        // Stored without a selection.
        let mut db = h.node.chain_db.write().await;
        let (at, no) = (block.slot(), block.block_number());
        db.add_block(*block.hash(), at, no, parent, cbor).unwrap();
        parent = *block.hash();
    }
    let kept = (0..6).map(|epoch| h.node.header_shadow.keeps_view(epoch));
    let kept: Vec<_> = kept.collect();
    assert_eq!(kept, [true, true, true, true, true, false]);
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
        assert_eq!(h.node.visible_chain.our_tip().borrow().point, point(b));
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
    for number in 2..150 {
        tip = extend(&mut h, tip.0 + 1, number, tip.1).await;
    }
    let times = std::mem::take(&mut *h.node.visible_chain.times.lock());
    assert!(times.len() > 100);
    for (what, of) in [("adoption to announcement", 0), ("the step", 1)] {
        let mut of: Vec<_> = times.iter().map(|t| [t.1, t.2][of]).collect();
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

/// Our chain O is visible. The selection has stopped at the last common block with a fork F of
/// O's length and a better VRF output, whose tip is too far away for that to count (Conway). By
/// their order alone F would be selected, and the visible chain would refuse it for good: a node
/// that makes the only blocks would make no more.
#[tokio::test(flavor = "multi_thread")]
async fn a_selection_that_did_not_settle_goes_back_to_the_visible_chain() {
    let (mut h, a) = node().await;
    let vrf = |h: &Harness, cbor: &[u8]| h.decode(cbor).unwrap().header.vrf_result.output;
    // O is the block with the higher output.
    let mut from = a.0 + 1;
    let (ours, fork) = loop {
        let mut next = async |from| {
            let to = from + 300;
            h.honest_leader_block(Era::Conway, PV, from, to, 2, a.1)
                .await
        };
        let first = next(from).await;
        let second = next(first.0 + 10).await;
        if vrf(&h, &first.1) > vrf(&h, &second.1) {
            break (first, second);
        }
        from = first.0 + 1;
    };
    let ours = (ours.0, *h.deliver(&ours.1).await.hash());
    let fork = *h.deliver(&fork.1).await.hash();
    assert_all_at(&h, point(ours)).await;

    // Where the cap of rounds leaves a selection.
    h.node.unsettled_selections = 1;
    h.node.truncate_selected_chain(&point(a)).await;
    assert_eq!(h.ledger_tip_point().await, point(a), "control");
    assert_eq!(visible(&h).await, point(ours), "control");
    h.node.reprocess_stored_blocks().await;
    assert_all_at(&h, point(ours)).await;
    assert!(h.node.chain_db.read().await.has_block(&fork), "control");
    // And goes on from there.
    let next = extend(&mut h, ours.0 + 1, 3, ours.1).await;
    assert_all_at(&h, point(next)).await;
}

/// The same for a chain whose blocks were deferred when the switch began: their scripts run
/// first, and then it is the current chain.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_that_fails_goes_back_to_deferred_blocks() {
    let (mut h, a) = deferring_harness().await;
    let b = deliver_deferred(&mut h, a, 2, Some(utxo(0x46))).await;
    let c = deliver_deferred(&mut h, (b.slot().0, *b.hash()), 3, Some(utxo(0x47))).await;
    let ours = (c.slot().0, *c.hash());
    // As long as our chain, with a better VRF output, and too far away for that to count.
    let mut from = ours.0 + 10;
    let (slot, fork) = loop {
        let (slot, cbor) = h
            .honest_leader_block(Era::Conway, PV, from, from + 300, 3, *b.hash())
            .await;
        let block = h.decode(&cbor).unwrap();
        if block.header.vrf_result.output < c.header.vrf_result.output {
            break (slot, *h.deliver(&cbor).await.hash());
        }
        from = slot + 1;
    };
    assert_eq!(h.chain_db_tip_point().await, point(ours), "control");
    assert_eq!(visible(&h).await, point(a), "control");
    let (slot, _) = h
        .honest_leader_block(Era::Conway, PV, slot + 1, slot + 300, 4, fork)
        .await;
    let bad = forge_with(&mut h, slot, 4, fork, vec![missing_input_spend()]).await;
    let bad = *h.deliver(&bad).await.hash();
    assert!(h.is_marked_invalid(&bad).await, "control");
    assert_all_at(&h, point(ours)).await;
}

/// The ledger and the visible chain apart, whatever the cause: the next selection brings them
/// together.
#[tokio::test(flavor = "multi_thread")]
async fn the_tick_brings_the_chains_together() {
    let (mut h, a) = node().await;
    let b = extend(&mut h, a.0 + 1, 2, a.1).await;
    assert!(h.node.handle_ledger_rollback(&point(a)).await, "control");
    h.node.check_visible_chain().await;
    h.node.visible_chain.assert_one_fault("is not better");
    assert!(h.node.reselect.take(), "a selection is asked for");
    h.node.reprocess_stored_blocks().await;
    assert_all_at(&h, point(b)).await;
    assert_eq!(h.node.ledger_halted(), None);
}

/// If it does not, the node stops and says why. Here the visible block is marked as one that
/// cannot be selected, and nobody has taken it off the visible chain.
#[tokio::test(flavor = "multi_thread")]
async fn chains_that_stay_apart_stop_the_node() {
    let (mut h, a) = node().await;
    let b = extend(&mut h, a.0 + 1, 2, a.1).await;
    assert!(h.node.handle_ledger_rollback(&point(a)).await, "control");
    h.node.chain_sel_handle = None;
    for halted in [false, true] {
        assert_eq!(h.node.ledger_halted(), None);
        h.node.check_visible_chain().await;
        h.node.visible_chain.assert_one_fault("is not better");
        assert_eq!(h.node.ledger_halted().is_some(), halted);
        h.node.reselect.take();
        h.node.reprocess_stored_blocks().await;
    }
    let why = h.node.ledger_halted().unwrap();
    assert!(why.contains(&point(a).to_string()) && why.contains(&point(b).to_string()));
    // No step after a halt.
    h.node.chain_db.write().await.hide_blocks(&[b.1]);
    let before = visible(&h).await;
    h.node.show_applied_chain(Step::Settled).await;
    assert_eq!(visible(&h).await, before);
}

/// The ledger is ahead of the store, as after a Mithril import. The block at its tip arrives.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_that_catches_up_with_the_ledger_is_shown() {
    let (mut h, a) = node().await;
    let b = extend(&mut h, a.0 + 1, 2, a.1).await;
    let cbor = h
        .node
        .chain_db
        .read()
        .await
        .get_block(&b.1)
        .unwrap()
        .unwrap();
    h.node.chain_db.write().await.remove_volatile_block(&b.1);
    h.node.check_visible_chain().await;
    h.node.visible_chain.assert_not_stored();
    assert_eq!(h.node.ledger_halted(), None);
    assert_eq!(visible(&h).await, point(a), "control");
    h.deliver(&cbor).await;
    assert_all_at(&h, point(b)).await;
}

/// A shutdown cancels the scripts of deferred blocks, and the ledger cannot go back: nobody sees
/// a block whose scripts have not run.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_flush_shows_nothing() {
    for goes_back in [true, false] {
        let (mut h, a) = deferring_harness().await;
        let b = deliver_deferred(&mut h, a, 2, Some(utxo(0x46))).await;
        poison(&mut h, 0); // a script to run
        if !goes_back {
            // On no chain, and with no snapshot to go back to.
            h.node.pending_phase2_anchor = Some(point((a.0, Hash32::from_bytes([9; 32]))));
        }
        let (_stop, stopped) = tokio::sync::watch::channel(true);
        h.node.shutdown_rx_for_flush = Some(stopped);
        h.node.flush_pending_phase2(true, None).await;
        assert_eq!(visible(&h).await, point(a), "{goes_back}");
        assert_eq!(h.node.ledger_halted().is_none(), goes_back);
        if !goes_back {
            assert_eq!(h.ledger_tip_point().await.hash(), Some(b.hash()), "control");
        }
    }
}

/// The forge builds on nothing that is not visible, says so, and goes on when the visible chain
/// has caught up. Here a step was forgotten, or the ledger is not on the visible chain.
#[tokio::test(flavor = "multi_thread")]
async fn the_forge_waits_for_the_visible_chain() {
    use super::client_error_tests::Log;
    for behind in [true, false] {
        let mut h = Harness::new(9).await;
        let a = h.bootstrap(Era::Conway, 9).await;
        h.enable_forging().await;
        let stake = h.node.ledger_state.read().await.epochs.snapshots.clone();
        let b = h.forge_first_block_in(a.0 + 1, EPOCH_LENGTH - 1).await;
        let b = b.expect("a slot to lead");
        match behind {
            true => {
                let hidden = h.node.chain_db.write().await.hide_blocks(&[b.1]);
                assert_eq!(hidden, Some(b.1), "control");
            }
            false => assert!(h.node.handle_ledger_rollback(&point(a)).await, "control"),
        }
        let before = (visible(&h).await, h.chain_db_tip_point().await);
        let (log, guard) = Log::capture();
        let end = b.0 + 40;
        for slot in b.0 + 1..end {
            h.node.try_forge_block_at(SlotNo(slot)).await;
        }
        drop(guard);
        let said = log.lines_with("no ledger state for the tip of the validated chain");
        assert_eq!(said.len(), 39, "in every slot");
        let after = (visible(&h).await, h.chain_db_tip_point().await);
        assert_eq!(after, before, "no block");

        h.node.check_visible_chain().await;
        assert_eq!(h.node.visible_chain.take_faults().len(), 1);
        if h.node.reselect.take() {
            h.node.reprocess_stored_blocks().await;
        }
        assert_all_at(&h, point(b)).await;
        // The test's stake is in no block, so a rollback loses it.
        h.node.ledger_state.write().await.epochs.snapshots = stake;
        let next = h.forge_first_block_in(end, EPOCH_LENGTH - 1).await;
        assert_all_at(&h, point(next.expect("it goes on"))).await;
    }
}

/// The gRPC streams get what a peer gets, in this order: nothing of a block that is only
/// selected or of a fork that fails, and a switch as one roll back and each block once.
#[tokio::test(flavor = "multi_thread")]
async fn the_grpc_feed_follows_the_visible_chain() {
    use dugite_rpc::{TipEvent, TipRollback};
    let (mut h, a) = node().await;
    let b = extend(&mut h, a.0 + 1, 2, a.1).await;
    let (feed, publisher) = crate::rpc_adapter::build_tip_feed();
    let mut events = feed.subscribe();
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    let db = h.node.chain_db.clone();
    let task = crate::rpc_adapter::spawn_tip_forwarder(db.clone(), publisher, stopped);
    while db.read().await.followers().count() == 0 {
        tokio::task::yield_now().await;
    }
    let clients = db.read().await.followers().clients();
    assert_eq!(
        clients, 0,
        "the feed does not hide that no peer follows the chain"
    );

    // Refused, and then a fork that wins.
    let from = b.0 + 20;
    let (slot, _) = h
        .honest_leader_block(Era::Conway, PV, from, from + 300, 3, b.1)
        .await;
    let bad = forge_with(&mut h, slot, 3, b.1, vec![missing_input_spend()]).await;
    let bad = h.deliver(&bad).await;
    assert!(h.is_marked_invalid(bad.hash()).await, "control");
    let (slot, side) = h
        .honest_leader_block(Era::Conway, PV, slot + 1, slot + 300, 2, a.1)
        .await;
    let side = (slot, *h.deliver(&side).await.hash());
    let (slot, child) = h
        .honest_leader_block(Era::Conway, PV, slot + 1, slot + 300, 3, side.1)
        .await;
    let child = (slot, *h.deliver(&child).await.hash());

    let mut told = vec![];
    for _ in 0..3 {
        let wait = std::time::Duration::from_secs(20);
        let event = tokio::time::timeout(wait, events.recv()).await;
        told.push(match event.expect("an event").unwrap() {
            TipEvent::Apply(tip) => (true, tip.slot, tip.hash, tip.block_number),
            TipEvent::Rollback(TipRollback { slot, hash }) => (false, slot, hash, 0),
        });
    }
    let bytes = |at: (u64, Hash32)| (at.0, *at.1.as_bytes());
    let [a, side, child] = [a, side, child].map(bytes);
    // The harness gives the first block of a chain number 0, as cardano-node does.
    let wanted = [
        (false, a.0, a.1, 0),
        (true, side.0, side.1, 1),
        (true, child.0, child.1, 2),
    ];
    assert_eq!(told, wanted);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(events.try_recv().is_err(), "nothing more");
    task.abort();
    let _ = task.await;
    assert_eq!(db.read().await.followers().count(), 0, "it takes its leave");
}

/// The gRPC reads end where the visible chain does, though the blocks after it are stored and
/// selected. A stream can still read a block that it has been told of.
#[tokio::test(flavor = "multi_thread")]
async fn the_grpc_reads_end_with_the_visible_chain() {
    use dugite_rpc::LedgerContext;
    let (mut h, a) = node().await;
    let b = extend(&mut h, a.0 + 1, 2, a.1).await;
    let c = extend(&mut h, b.0 + 1, 3, b.1).await;
    let validator = std::sync::Arc::new(h.node.ledger_tx_validator());
    let slots = validator.slot_config;
    let rpc = crate::rpc_adapter::NodeRpcAdapter::new(
        h.node.chain_db.clone(),
        h.node.settled_ledger(),
        h.node.mempool.clone(),
        validator,
        slots,
        None,
        h.node.era_history.clone(),
    );
    let slot = |block: Option<dugite_rpc::RawBlock>| block.map(|block| block.slot);
    let state = rpc.ledger_state().await.unwrap().tip;
    let at = (state.slot, state.hash, state.block_number);
    assert_eq!(at, (c.0, *c.1.as_bytes(), 2));
    for visible in [true, false] {
        if !visible {
            let hidden = h.node.chain_db.write().await.hide_blocks(&[c.1]);
            assert_eq!(hidden, Some(c.1), "control");
        }
        let (tip, last) = if visible { (c, Some(c.0)) } else { (b, None) };
        assert_eq!(rpc.tip().await.unwrap().hash, *tip.1.as_bytes());
        assert_eq!(slot(rpc.block_by_hash(&c.1).await.unwrap()), last);
        assert_eq!(slot(rpc.announced_block(&c.1).await.unwrap()), Some(c.0));
        assert_eq!(slot(rpc.block_at_slot(c.0).await.unwrap()), last);
        assert_eq!(slot(rpc.block_after(b.0).await.unwrap()), last);
        assert_eq!(slot(rpc.block_after(a.0).await.unwrap()), Some(b.0));
        let next = last.filter(|slot| *slot == b.0 + 1);
        assert_eq!(slot(rpc.block_at_slot(b.0 + 1).await.unwrap()), next);
        let points = [point(a), point(c), point(b)];
        assert_eq!(rpc.intersect(&points).await.unwrap(), Some(point(tip)));
        let wrong = Point::Specific(SlotNo(b.0 + 1), b.1);
        assert_eq!(rpc.intersect(&[wrong]).await.unwrap(), None);
        for (from, to, limit, wanted) in [
            (0, u64::MAX, 10, vec![Some(a.0), Some(b.0), last]),
            (a.0 + 1, b.0, 10, vec![Some(b.0)]),
            (0, u64::MAX, 1, vec![Some(a.0)]),
        ] {
            let range = rpc.blocks_range(from, to, limit).await.unwrap();
            let range: Vec<_> = range.iter().map(|block| block.slot).collect();
            let wanted: Vec<_> = wanted.into_iter().flatten().collect();
            assert_eq!(range, wanted);
        }
    }
    // The state is that of one block, also while the selection ends elsewhere.
    assert!(
        h.node.handle_ledger_rollback(&point(b)).await,
        "control: the ledger alone"
    );
    assert_eq!(h.chain_db_tip_point().await, point(c), "control");
    let state = rpc.ledger_state().await.unwrap().tip;
    let at = (state.slot, state.hash, state.block_number);
    assert_eq!(at, (b.0, *b.1.as_bytes(), 1));
}

/// During a switch the gRPC reads of the ledger wait, as LocalStateQuery does. A node that stops
/// refuses them.
#[tokio::test(flavor = "multi_thread")]
async fn the_grpc_reads_wait_for_a_settled_ledger() {
    use dugite_rpc::{LedgerContext, RpcError};
    let (h, a) = node().await;
    let validator = std::sync::Arc::new(h.node.ledger_tx_validator());
    let slots = validator.slot_config;
    let rpc = crate::rpc_adapter::NodeRpcAdapter::new(
        h.node.chain_db.clone(),
        h.node.settled_ledger(),
        h.node.mempool.clone(),
        validator,
        slots,
        None,
        h.node.era_history.clone(),
    );
    h.node.switching_fork.begin();
    let mut read = rpc.ledger_state();
    let early = std::future::poll_fn(|cx| std::task::Poll::Ready(read.as_mut().poll(cx))).await;
    assert!(early.is_pending(), "it waits: {early:?}");
    h.node.switching_fork.end();
    assert_eq!(read.await.unwrap().tip.slot, a.0);

    h.node.switching_fork.begin();
    let too_long = rpc.ledger_state().await;
    assert!(matches!(too_long, Err(RpcError::Unavailable(_))));
    h.node.switching_fork.end();

    h.node.ledger_halt.send_replace(Some("a test".to_string()));
    let refused = rpc.utxos_filter(&|_| true, 1).await;
    assert!(matches!(refused, Err(RpcError::Unavailable(_))));
}

/// The end of a switch wakes whoever waits for it, and the log has one line for each switch,
/// however many wait.
#[tokio::test(start_paused = true)]
async fn all_who_wait_for_a_switch_are_woken_by_its_end() {
    use super::local_state::ForkSwitch;
    use super::serve::COHERENCE_WAIT;
    use std::time::Duration;
    let h = Harness::new(9).await;
    let (log, _guard) = super::client_error_tests::Log::capture();
    let switch = ForkSwitch::default();
    let halt = h.node.ledger_halt.subscribe();
    let ledger = h.node.ledger_state.clone();
    let settled = super::local_state::SettledLedger::new(ledger, switch.clone(), halt);
    for (lines, ends) in [(1, true), (2, false), (3, true)] {
        switch.begin();
        let clients: Vec<_> = (0..64)
            .map(|_| {
                let settled = settled.clone();
                tokio::spawn(async move { settled.lock("gRPC").await.is_ok() })
            })
            .collect();
        tokio::time::sleep(COHERENCE_WAIT / 2).await;
        assert!(clients.iter().all(|client| !client.is_finished()));
        let ended = tokio::time::Instant::now();
        if ends {
            switch.end();
        }
        for client in clients {
            assert_eq!(client.await.unwrap(), ends);
        }
        if ends {
            assert_eq!(ended.elapsed(), Duration::ZERO, "nobody looks by the clock");
        }
        assert_eq!(log.lines_with("gRPC").len(), lines);
    }
}

/// A chain that the feed cannot follow ends the streams, instead of leaving them to wait.
#[tokio::test(flavor = "multi_thread")]
async fn a_feed_that_cannot_go_on_is_closed() {
    use tokio::sync::broadcast::error::RecvError;
    let (h, a) = node().await;
    let (feed, publisher) = crate::rpc_adapter::build_tip_feed();
    let events = feed.subscribe();
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    let db = h.node.chain_db.clone();
    let task = crate::rpc_adapter::spawn_tip_forwarder(db.clone(), publisher, stopped);
    while db.read().await.followers().count() == 0 {
        tokio::task::yield_now().await;
    }
    {
        let mut db = db.write().await;
        let (hash, slot) = (Hash32::from_bytes([1; 32]), SlotNo(a.0 + 1));
        let undecodable = vec![0xff];
        db.add_block(hash, slot, BlockNo(1), a.1, undecodable)
            .unwrap();
        db.show_chain_to(&Point::Specific(slot, hash));
        assert_eq!(db.visible_tip().hash(), Some(&hash), "control");
    }
    task.await.unwrap();
    for mut events in [events, feed.subscribe()] {
        assert!(matches!(events.recv().await, Err(RecvError::Closed)));
    }
}
