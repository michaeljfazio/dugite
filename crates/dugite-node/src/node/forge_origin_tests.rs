//! What a block is made on when the chain has no block, or none after the immutable tip
//! (Haskell's `mkCurrentBlockContext`, ouroboros-consensus 5.5.0.0 `NodeKernel/Forge.hs`
//! L212-261). The origin is not a block in slot 0.
//!
//! These tests drive the real path: `Node::try_forge_block_at`, the ChainDB, and the ledger's
//! `ValidateAll`.

use std::sync::atomic::Ordering;

use dugite_ledger::state::header_state::{HeaderClock, HeaderViews};
use dugite_primitives::block::{Block, Point};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{EpochNo, SlotNo};
use futures::FutureExt;

use super::era_tag_tests::{pool_credentials_with_counter, Harness};
use super::header_check::{slot_view, Chain, Wait};
use super::header_shadow_tests::Log;

const PV: u64 = 10;

/// A producer on an empty chain with security parameter `k`, with an epoch nonce by which its pool leads slot 0.
pub(super) async fn leader_of_slot_0(k: u64) -> Harness {
    let mut h = Harness::new_with(PV, k, dugite_storage::StorageConfig::default()).await;
    h.enable_forging().await;
    let nonce = (0..=u8::MAX)
        .map(|byte| Hash32::from_bytes([byte; 32]))
        .find(|nonce| crate::forge::check_slot_leadership(&h.creds, SlotNo(0), nonce, 1, 1, (1, 2)))
        .expect("every second nonce will do");
    h.node.ledger_state.write().await.consensus.epoch_nonce = nonce;
    // The same nonce in the state that a rollback to the origin gives.
    h.node.reanchor_ledger_seq("test setup").await;
    assert_eq!(h.ledger_tip_point().await, Point::Origin);
    h
}

/// The newest block of the ledger's chain, which is the ChainDB's.
async fn newest(h: &Harness) -> Block {
    let tip = h.ledger_tip_point().await;
    assert_eq!(h.chain_db_tip_point().await, tip);
    let stored = {
        let db = h.node.chain_db.read().await;
        db.get_block(tip.hash().expect("a block"))
    };
    h.decode(&stored.expect("ChainDB read").expect("stored"))
        .expect("decodes")
}

/// `Empty AF.AnchorGenesis`: the first block, number 0 and without a predecessor, whatever the
/// slot is. The next one goes on top of it, although its slot is 0.
#[tokio::test(flavor = "multi_thread")]
async fn a_leader_on_an_empty_chain_forges_in_slot_0_and_goes_on() {
    let mut h = leader_of_slot_0(40).await;
    let (log, _guard) = Log::start();

    h.node.try_forge_block_at(SlotNo(0)).await;

    let logged = log.take();
    assert_ne!(h.ledger_tip_point().await, Point::Origin, "{logged}");
    let first = newest(&h).await;
    assert_eq!((first.slot().0, first.block_number().0), (0, 0));
    assert_eq!(*first.prev_hash(), Hash32::ZERO);
    let m = h.node.metrics.clone();
    assert_eq!(m.blocks_forged.load(Ordering::Relaxed), 1);
    assert_eq!(m.forge_slot_battles_total.load(Ordering::Relaxed), 0);

    let next = h.forge_first_block_in(1, 100).await;
    assert!(next.is_some(), "no block after the one in slot 0");
    let second = newest(&h).await;
    assert_eq!(second.block_number().0, 1);
    assert_eq!(second.prev_hash(), first.hash());
}

/// A peer's block in slot 0 is a block: ours competes with it, with its number and on the
/// origin. Ours has the higher opcert number, so it is preferred.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_in_slot_0_is_competed_with() {
    let mut h = leader_of_slot_0(40).await;
    let ours = pool_credentials_with_counter(1).0;
    h.node.forging.replace(Some(ours)).await;
    let theirs = h.forge_at(Era::Conway, PV, 0, 1, Hash32::ZERO).await;
    let theirs = h.deliver(&theirs).await;
    let at_theirs = Point::Specific(SlotNo(0), *theirs.hash());
    assert_eq!(h.ledger_tip_point().await, at_theirs, "control: applied");

    h.node.try_forge_block_at(SlotNo(0)).await;

    let m = &h.node.metrics;
    assert_eq!(m.forge_slot_battles_total.load(Ordering::Relaxed), 1);
    assert_eq!(m.blocks_forged.load(Ordering::Relaxed), 1);
    let ours = newest(&h).await;
    assert_ne!(ours.hash(), theirs.hash());
    assert_eq!((ours.slot().0, ours.block_number().0), (0, 0));
    assert_eq!(*ours.prev_hash(), Hash32::ZERO);
}

/// `Empty (AF.Anchor ..)`: the chain ends with the immutable tip. No block is made in its slot,
/// where there is nothing to compete with, nor in one before it. Later ones are as usual.
#[tokio::test(flavor = "multi_thread")]
async fn a_slot_not_after_the_immutable_tip_is_immutable() {
    let mut h = Harness::new(PV).await;
    let first = h.bootstrap(Era::Conway, PV).await;
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, PV, first.0 + 1, first.0 + 100, 2, first.1)
        .await;
    h.deliver(&cbor).await;
    h.enable_forging().await;
    {
        let mut db = h.node.chain_db.write().await;
        db.flush_to_immutable_batch_retain(0, u64::MAX).unwrap();
        let immutable = db.get_immutable_tip().point;
        assert_eq!(immutable.slot(), Some(SlotNo(slot)), "control: copied");
    }
    let tip = h.ledger_tip_point().await;
    let (log, _guard) = Log::start();

    for at in [slot - 1, slot] {
        h.node.try_forge_block_at(SlotNo(at)).await;
        let logged = log.take();
        for (event, times) in [
            ("TraceSlotIsImmutable", 1),
            ("TraceBlockFromFuture", 0),
            ("TraceSlotBattle", 0),
        ] {
            assert_eq!(logged.matches(event).count(), times, "slot {at}: {logged}");
        }
    }
    let checks = &h.node.metrics.leader_checks_total;
    assert_eq!(checks.load(Ordering::Relaxed), 0);
    assert_eq!(h.ledger_tip_point().await, tip);

    let next = h.forge_first_block_in(slot + 1, slot + 100).await;
    assert!(next.is_some(), "no block after the immutable tip");
}

/// Whether the node has a ledger view of `slot`: for a header that follows its tip, and for a
/// block of its own.
async fn has_view_of(h: &Harness, slot: u64) -> (bool, bool) {
    let ls = h.node.ledger_state.read().await;
    let mut views = HeaderViews::default();
    views.update(&ls, EpochNo(0));
    let own = ls.header_history();
    let chain = Chain {
        intersection: own.current().mark(),
        parent: own.current(),
    };
    let clock = HeaderClock::of(&ls);
    let header = match slot_view(&clock, &views, ls.security_param, &chain, SlotNo(slot)) {
        Ok(_) => true,
        Err(Wait::ForecastRange) => false,
        Err(other) => panic!("slot {slot}: {other:?}"),
    };
    let tip = ls.tip.point.slot().map(|s| s.0);
    let window = ls.stability_window_3kf;
    let own_block = !super::should_skip_forge_for_catch_up(tip, slot, window);
    (header, own_block)
}

/// `maxFor = addSlots swindow (succWithOrigin at)` (ouroboros-consensus 5.5.0.0
/// `Shelley/Ledger/SupportsProtocol.hs` L103-127): from the origin the window starts at
/// slot 0, from a tip in slot 0 at slot 1.
#[tokio::test(flavor = "multi_thread")]
async fn the_forecast_from_the_origin_ends_a_slot_before_that_from_slot_0() {
    const K: u64 = 15;
    const WINDOW: u64 = 3 * K * 2;
    let mut h = leader_of_slot_0(K).await;
    assert_eq!(has_view_of(&h, WINDOW - 1).await, (true, true));
    assert_eq!(has_view_of(&h, WINDOW).await, (false, false));

    h.node.try_forge_block_at(SlotNo(0)).await;

    let tip = h.ledger_tip_point().await.slot();
    assert_eq!(tip, Some(SlotNo(0)), "control: a block in slot 0");
    assert_eq!(has_view_of(&h, WINDOW).await, (true, true));
    assert_eq!(has_view_of(&h, WINDOW + 1).await, (false, false));
}

/// Whether the slot clock that `run` starts knows the slot, read in the middle of `slot`.
async fn clock_knows(h: &mut Harness, slot: u64) -> bool {
    let start = chrono::DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z")
        .expect("the harness genesis system start")
        .with_timezone(&chrono::Utc);
    let now = start + chrono::Duration::milliseconds(slot as i64 * 1000 + 500);
    h.node.slot_clock_now_for_test = Some(Box::new(move || now));
    let mut clock = h.node.slot_clock();
    // A known slot is given at the first reading. An unknown one is waited for.
    match tokio::task::unconstrained(clock.next_wake()).now_or_never() {
        Some(given) => {
            assert_eq!(given, Ok(Some(SlotNo(slot))));
            true
        }
        None => false,
    }
}

/// The last slot the clock knows, and that it does not know the next.
async fn assert_clock_ends_after(h: &mut Harness, last: u64, why: &str) {
    assert!(clock_knows(h, last).await, "{why}: slot {last} is known");
    assert!(
        !clock_knows(h, last + 1).await,
        "{why}: slot {} is not known",
        last + 1
    );
}

/// The clock of `run` knows the slots up to `3k/f` after the ledger's tip, to the end of that
/// epoch (`applySafeZone`). The tip is the real one: it moves with our own blocks and back
/// with a rollback. `3k/f` is three epochs here, so that the slot after the origin, 0, and
/// the slot after a block in slot 0 give different ends.
#[tokio::test(flavor = "multi_thread")]
async fn the_nodes_clock_follows_its_ledger_tip() {
    let mut h = leader_of_slot_0(50).await;
    assert_clock_ends_after(&mut h, 299, "origin").await;

    h.node.try_forge_block_at(SlotNo(0)).await;
    let first = h.ledger_tip_point().await;
    assert_eq!(first.slot(), Some(SlotNo(0)), "control: our own block");
    assert_clock_ends_after(&mut h, 399, "a block in slot 0").await;

    let next = h.forge_first_block_in(100, 200).await;
    assert!(next.is_some(), "control: our own block in epoch 1");
    assert_clock_ends_after(&mut h, 499, "a block in epoch 1").await;

    assert!(h.node.handle_ledger_rollback(&first).await);
    assert_eq!(h.ledger_tip_point().await, first, "control: rolled back");
    assert_clock_ends_after(&mut h, 399, "back to slot 0").await;

    assert!(h.node.handle_ledger_rollback(&Point::Origin).await);
    assert_eq!(h.ledger_tip_point().await, Point::Origin, "control");
    assert_clock_ends_after(&mut h, 299, "back to the origin").await;
}
