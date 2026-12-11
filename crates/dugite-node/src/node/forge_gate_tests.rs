//! The forge loop and the block-apply "at tip" switches judge staleness from
//! the node's OWN tip against the wall clock, never from a peer-advertised tip.
//!
//! Haskell's forge loop (`Ouroboros.Consensus.NodeKernel.Forge.forge`,
//! ouroboros-consensus-diffusion 5.4.0.1) reads no peer's tip and takes no
//! Genesis State Machine input; its only stale-chain exit is
//! `TraceNoLedgerView`, when the current slot is outside the forecast range of
//! the tip's ledger (`currentSlot >= succWithOrigin tip + 3k/f`). dugite used to
//! skip forging whenever the highest tip slot any peer had ever advertised (the
//! unvalidated `Tip` field of a ChainSync reply, a never-decreasing maximum) led
//! the own tip by more than `max(3k/f / 30, 5)` slots. In the devnet run of the
//! two-forger round, an honest relay on the SHORTER fork advertised a tip nine
//! slots past dugite-bp's, and dugite-bp never forged again.
//!
//! These tests drive the real forge decision path, `Node::try_forge_block_at`,
//! and the real block-apply path, `apply_fetched_block`, through the
//! `era_tag_tests` harness (k = 40, f = 1/2, so 3k/f = 240 slots).

use std::sync::atomic::Ordering;

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::time::SlotNo;

use super::era_tag_tests::Harness;

const PV: u64 = 10;
/// `ceil(3k/f)` for the harness's k = 40, f = 1/2.
const STABILITY_WINDOW: u64 = 240;

/// A Conway node with one applied block, set up to forge. Returns the tip slot.
async fn forging_node() -> (Harness, u64) {
    let mut h = Harness::new(PV).await;
    let (tip_slot, _) = h.bootstrap(Era::Conway, PV).await;
    h.enable_forging().await;
    assert_eq!(
        dugite_consensus::stability_window_slots(
            h.node.consensus.security_param,
            h.node.consensus.active_slot_coeff_rational,
        ),
        STABILITY_WINDOW
    );
    (h, tip_slot)
}

fn leader_checks(h: &Harness) -> u64 {
    h.node.metrics.leader_checks_total.load(Ordering::Relaxed)
}

/// #1723's trigger: a peer on the shorter fork advertises a tip nine slots past
/// ours (k = 40, f = 1/2 made the old threshold 8). Our own tip is fresh, so
/// the node must keep checking leadership and forging, as cardano-node does.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_tip_nine_slots_ahead_does_not_stop_forging() {
    let (mut h, tip) = forging_node().await;
    h.node.metrics.record_advertised_peer_tip(tip + 9);

    let forged = h.forge_first_block_in(tip + 1, tip + 100).await;

    assert!(
        leader_checks(&h) > 0,
        "the leadership check must run: the own tip is fresh"
    );
    let (slot, _) = forged.expect("a fresh own tip must forge whatever a peer advertises");
    assert!(slot > tip);
}

/// A peer advertising a tip far ahead (another fork, or a dishonest peer; the
/// field is unvalidated and the recorded maximum never decreases) does not stop
/// forging either.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_tip_far_ahead_does_not_stop_forging() {
    let (mut h, tip) = forging_node().await;
    h.node.metrics.record_advertised_peer_tip(tip + 10_000_000);

    let forged = h.forge_first_block_in(tip + 1, tip + 100).await;

    assert!(leader_checks(&h) > 0, "the leadership check must run");
    assert!(
        forged.is_some(),
        "a fresh own tip must forge whatever a peer advertises"
    );
}

/// A genuinely stale own tip does not forge, with no peer input at all: past
/// the tip's forecast range Haskell leaves at `TraceNoLedgerView`. The silent
/// catch-up gate stops it before the leadership check.
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_own_tip_does_not_forge() {
    let (mut h, tip) = forging_node().await;
    let before = h.ledger_tip_point().await;

    // First slot with no ledger view: tip + 1 + 3k/f.
    let first_stale = tip + 1 + STABILITY_WINDOW;
    let forged = h.forge_first_block_in(first_stale, first_stale + 100).await;

    assert_eq!(forged, None, "no block on a stale own tip");
    assert_eq!(h.ledger_tip_point().await, before);
    assert_eq!(
        leader_checks(&h),
        0,
        "the catch-up gate must stop the forge before the leadership check"
    );

    // The last forecastable slot still runs the leadership check.
    h.node
        .try_forge_block_at(SlotNo(tip + STABILITY_WINDOW))
        .await;
    assert_eq!(
        leader_checks(&h),
        1,
        "tip + 3k/f is inside the forecast range"
    );
}

/// Forging resumes by Haskell's rule: as soon as the own selected tip's
/// forecast range covers the current slot again, with no dwell and no peer
/// signal. Here the node is stale, adopts a block from a peer that brings its
/// tip back into range, and forges on it at once, while a peer keeps
/// advertising a tip far ahead.
#[tokio::test(flavor = "multi_thread")]
async fn forging_resumes_as_soon_as_the_own_tip_is_back_in_range() {
    let (mut h, tip) = forging_node().await;
    h.node.metrics.record_advertised_peer_tip(tip + 10_000_000);
    let (_, parent_hash) = match h.ledger_tip_point().await {
        Point::Specific(s, hash) => (s.0, hash),
        Point::Origin => panic!("bootstrapped"),
    };

    // The node has fallen behind: the wall clock is past its own tip's range.
    // A peer's block inside that range (a header past it cannot be forecast,
    // so catching up goes block by block) arrives late.
    let now = tip + STABILITY_WINDOW + 20;
    let (peer_slot, cbor) = h
        .honest_leader_block(
            Era::Conway,
            PV,
            tip + 100,
            tip + STABILITY_WINDOW,
            2,
            parent_hash,
        )
        .await;
    assert!(peer_slot < now);
    // Before it arrives: no forge.
    h.node.try_forge_block_at(SlotNo(now)).await;
    assert_eq!(leader_checks(&h), 0, "stale own tip: no leadership check");

    let block = h.deliver(&cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(peer_slot), *block.hash()),
        "the peer's block is adopted"
    );

    let forged = h.forge_first_block_in(now, now + 100).await;
    assert!(
        leader_checks(&h) > 0,
        "back in range: leadership is checked"
    );
    let (slot, _) = forged.expect("forging resumes on the adopted tip");
    assert!(slot > peer_slot);
}

/// The block-apply "at tip" switches (ledger-view publication, per-write WAL
/// fsync, Phase-2 deferral) must not be suppressible by a peer: with the wall
/// clock at the tip, a block applies as AT TIP whatever tip a peer advertises.
#[tokio::test(flavor = "multi_thread")]
async fn a_high_advertised_peer_tip_does_not_suppress_the_at_tip_switches() {
    let mut h = Harness::new(PV).await;
    let (tip, parent_hash) = h.bootstrap(Era::Conway, PV).await;
    h.node.defer_phase2_window = 8;
    h.node.metrics.record_advertised_peer_tip(tip + 10_000_000);

    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, PV, tip + 1, tip + 200, 2, parent_hash)
        .await;
    h.node.wall_clock_slot_for_test = Some(slot + 1);
    h.deliver(&cbor).await;

    assert_eq!(
        h.node.view().last_applied_slot,
        Some(SlotNo(slot)),
        "the ledger view must be published at tip"
    );
    assert!(
        h.node.volatile_wal_sync_at_tip.load(Ordering::Relaxed),
        "the WAL must fsync per write at tip"
    );
    assert!(
        h.node.pending_phase2.is_empty(),
        "Phase 2 must not be deferred at tip"
    );
}

/// The catch-up optimisations still engage when the node IS behind, judged by
/// its own tip against the wall clock (no peer tip recorded at all).
#[tokio::test(flavor = "multi_thread")]
async fn a_block_far_behind_the_wall_clock_applies_in_catch_up_mode() {
    let mut h = Harness::new(PV).await;
    let (tip, parent_hash) = h.bootstrap(Era::Conway, PV).await;
    let published_before = h.node.view().last_applied_slot;

    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, PV, tip + 1, tip + 200, 2, parent_hash)
        .await;
    h.node.wall_clock_slot_for_test = Some(slot + STABILITY_WINDOW + 1);
    h.deliver(&cbor).await;

    assert_eq!(
        h.ledger_tip_point().await.slot(),
        Some(SlotNo(slot)),
        "the block applies"
    );
    assert_eq!(
        h.node.view().last_applied_slot,
        published_before,
        "catch-up: the ledger view is not republished per block"
    );
    assert!(
        !h.node.volatile_wal_sync_at_tip.load(Ordering::Relaxed),
        "catch-up: no per-write fsync"
    );
}

/// An empty DB (Origin) inside the first 3k/f slots forges: Haskell's forecast
/// from Origin covers `for < succWithOrigin Origin + 3k/f = 3k/f`
/// (`Shelley/Ledger/SupportsProtocol.hs:105,127`). Nothing else gates it here:
/// no peer tip is consulted.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_db_inside_the_first_stability_window_forges() {
    let mut h = Harness::new(PV).await;
    h.enable_forging().await;
    assert_eq!(h.ledger_tip_point().await, Point::Origin);
    h.node.metrics.record_advertised_peer_tip(10_000_000);

    let forged = h.forge_first_block_in(1, 100).await;

    assert!(
        leader_checks(&h) > 0,
        "Origin inside 3k/f: leadership is checked"
    );
    let (slot, _) = forged.expect("an empty DB inside the first 3k/f slots forges");
    assert!(slot < STABILITY_WINDOW);
}

/// The Origin bound is exact: slot `3k/f - 1` is the last one with a ledger
/// view from Origin, slot `3k/f` the first without (no leadership check, no
/// block), and nothing past it forges either.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_db_past_the_first_stability_window_does_not_forge() {
    let mut h = Harness::new(PV).await;
    h.enable_forging().await;
    assert_eq!(h.ledger_tip_point().await, Point::Origin);

    h.node.try_forge_block_at(SlotNo(STABILITY_WINDOW)).await;
    assert_eq!(
        leader_checks(&h),
        0,
        "slot 3k/f from Origin: no ledger view"
    );
    let forged = h
        .forge_first_block_in(STABILITY_WINDOW, STABILITY_WINDOW + 100)
        .await;
    assert_eq!(forged, None, "an empty DB past 3k/f does not forge");
    assert_eq!(leader_checks(&h), 0);
    assert_eq!(h.ledger_tip_point().await, Point::Origin);

    h.node
        .try_forge_block_at(SlotNo(STABILITY_WINDOW - 1))
        .await;
    assert_eq!(
        leader_checks(&h),
        1,
        "slot 3k/f - 1 from Origin is forecastable"
    );
}
