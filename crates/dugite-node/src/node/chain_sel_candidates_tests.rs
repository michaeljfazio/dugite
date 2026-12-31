//! Which stored chains a chain selection looks at, on the node's own paths.
//!
//! ouroboros-consensus 5.5.0.0, `Storage/ChainDB/Impl/ChainSel.hs`:
//!
//! - adding block `b` considers only chains that contain `b`
//!   (`constructPreferableCandidates` L707-871: `b` fits on the current chain or
//!   is reachable from it, L739-771, and is followed through its stored
//!   successors to the end, `Paths.maximalCandidates` /
//!   `Paths.extendWithSuccessors`);
//! - every other stored chain is looked at by `ChainSelReprocessLoEBlocks`
//!   (L377-418), when something asks for it.
//!
//! dugite used to look at every stored fork tip whenever a block did not extend
//! the selection, and at nothing else when it did. Each test here is one path
//! that relied on the first or lost blocks to the second. They drive the real
//! node: `apply_fetched_block`, the `ChainSelHandle` runner,
//! `apply_fork_switch_plan`, `reprocess_stored_blocks`.

use std::sync::Arc;

use dugite_consensus::loe::{LoePoint, LoeState};
use dugite_primitives::block::Block;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::transaction::TransactionInput;

use super::body_binding_tests::{forge_with, missing_input_spend, point};
use super::era_tag_tests::Harness;
use super::startup_replay_tests::{extend, output_to, signed_spend, spender};

const PV: u64 = 10;
const K: u64 = 40;

async fn harness() -> (Harness, (u64, Hash32)) {
    let mut h = Harness::new_with(PV, K, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    (h, a)
}

/// A block that has been forged and not delivered.
struct Undelivered {
    cbor: Vec<u8>,
    at: (u64, Hash32),
}

/// Forge the blocks `block_nos` (harness positions), each on the last, the
/// first on `prev`, at the first leader slots from `from`. Nothing is delivered.
async fn forge_chain(
    h: &mut Harness,
    from: u64,
    prev: Hash32,
    block_nos: std::ops::RangeInclusive<u64>,
) -> Vec<Undelivered> {
    let (mut from, mut prev) = (from, prev);
    let mut out = Vec::new();
    for block_no in block_nos {
        let (slot, cbor) = h
            .honest_leader_block(Era::Conway, PV, from, from + 200, block_no, prev)
            .await;
        prev = *h.decode(&cbor).unwrap().hash();
        from = slot + 1;
        out.push(Undelivered {
            cbor,
            at: (slot, prev),
        });
    }
    out
}

/// The ChainDB and the ledger are both at `at`.
async fn assert_tip(h: &Harness, at: (u64, Hash32), why: &str) {
    assert_eq!(h.chain_db_tip_point().await, point(at), "ChainDB: {why}");
    assert_eq!(h.ledger_tip_point().await, point(at), "ledger: {why}");
}

/// What the run loop does with a pending request for a reselection. Returns
/// whether there was one.
async fn serve_reselect(h: &mut Harness) -> bool {
    let requested = h.node.reselect.take();
    if requested {
        h.node.reprocess_stored_blocks().await;
    }
    requested
}

// ── Adding a block follows its stored successors ────────────────────────────

/// Blocks 3 to 5 are stored while block 2 is missing. Block 2 arrives: the
/// selection goes to 5, with no further block.
#[tokio::test(flavor = "multi_thread")]
async fn the_missing_block_brings_in_the_stored_blocks_after_it() {
    let (mut h, a) = harness().await;
    let c = forge_chain(&mut h, a.0 + 1, a.1, 2..=5).await;
    for later in &c[1..] {
        h.deliver(&later.cbor).await;
    }
    assert_tip(&h, a, "blocks 3 to 5 do not connect without block 2").await;

    h.deliver(&c[0].cbor).await;

    assert_tip(&h, c[3].at, "block 2 connects 3, 4 and 5").await;
}

/// The same on a fork: its blocks arrive last to first, and the one that
/// connects it to the selected chain brings the whole fork in.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_that_arrives_out_of_order_is_selected_when_it_connects() {
    let (mut h, a) = harness().await;
    let x = extend(&mut h, a.0 + 1, 2, a.1).await;
    // Past the 5-slot tiebreak window after X.
    let f = forge_chain(&mut h, x.0 + 20, a.1, 2..=4).await;
    for block in f[1..].iter().rev() {
        h.deliver(&block.cbor).await;
        assert_tip(&h, x, "the fork does not connect yet").await;
    }

    h.deliver(&f[0].cbor).await;

    assert_tip(&h, f[2].at, "the fork connects and is longer").await;
}

/// Of the stored chains that go on from the added block, the longest is chosen,
/// and when a block of it is refused the next best is (`chainSelection`'s `go`).
/// Block 2 arrives below a branch 3b 4b 5b whose 3b fails the ledger, and a
/// branch 3g 4g.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_successor_branch_hands_over_to_the_other_branch() {
    let (mut h, a) = harness().await;
    let two = forge_chain(&mut h, a.0 + 1, a.1, 2..=2).await.remove(0);
    let good = forge_chain(&mut h, two.at.0 + 1, two.at.1, 3..=4).await;
    let from = good[1].at.0 + 20;
    let (bad_slot, _) = h
        .honest_leader_block(Era::Conway, PV, from, from + 200, 3, two.at.1)
        .await;
    let bad_cbor = forge_with(&mut h, bad_slot, 3, two.at.1, vec![missing_input_spend()]).await;
    let bad = *h.decode(&bad_cbor).unwrap().hash();
    let after_bad = forge_chain(&mut h, bad_slot + 1, bad, 4..=5).await;
    for cbor in after_bad
        .iter()
        .chain(&good)
        .map(|b| &b.cbor)
        .chain([&bad_cbor])
    {
        h.deliver(cbor).await;
    }
    assert_tip(&h, a, "nothing connects without block 2").await;

    h.deliver(&two.cbor).await;

    assert!(h.is_marked_invalid(&bad).await, "3b was tried and refused");
    assert_tip(&h, good[1].at, "the other branch is chosen").await;
}

/// After a refused block the node goes on: a block on the refused one is not
/// selected, and a block on the current chain is.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_block_does_not_wedge_the_selection() {
    let (mut h, a) = harness().await;
    let (bad_slot, _) = h
        .honest_leader_block(Era::Conway, PV, a.0 + 1, a.0 + 200, 2, a.1)
        .await;
    let bad_cbor = forge_with(&mut h, bad_slot, 2, a.1, vec![missing_input_spend()]).await;
    let bad = *h.deliver(&bad_cbor).await.hash();
    assert!(h.is_marked_invalid(&bad).await);
    assert_tip(&h, a, "the bad block is refused").await;

    let on_bad = forge_chain(&mut h, bad_slot + 1, bad, 3..=4).await;
    for block in &on_bad {
        h.deliver(&block.cbor).await;
    }
    assert_tip(&h, a, "blocks after a refused block are no candidates").await;

    let good = forge_chain(&mut h, bad_slot + 1, a.1, 2..=3).await;
    for block in &good {
        h.deliver(&block.cbor).await;
        assert_tip(&h, block.at, "an honest block on the tip is selected").await;
    }
}

/// A switch away from a chain and back: the blocks rolled back are stored, so
/// the next block on them is reachable and brings them back.
#[tokio::test(flavor = "multi_thread")]
async fn a_rolled_back_chain_comes_back_when_it_grows() {
    let (mut h, a) = harness().await;
    let x = extend(&mut h, a.0 + 1, 2, a.1).await;
    let f = forge_chain(&mut h, x.0 + 20, a.1, 2..=3).await;
    for block in &f {
        h.deliver(&block.cbor).await;
    }
    assert_tip(&h, f[1].at, "the longer fork is selected").await;

    let on_x = forge_chain(&mut h, f[1].at.0 + 20, x.1, 3..=4).await;
    h.deliver(&on_x[0].cbor).await;
    assert_tip(&h, f[1].at, "as long as the selection, and later").await;
    h.deliver(&on_x[1].cbor).await;
    assert_tip(&h, on_x[1].at, "longer than the selection").await;
}

// ── A chain without the added block is not a candidate ──────────────────────

fn loe_point(p: (u64, Hash32)) -> LoePoint {
    LoePoint {
        slot: p.0,
        hash: *p.1.as_bytes(),
    }
}

fn publish_loe(h: &Harness, entries: &[(u64, Hash32)]) {
    h.node.loe_out.store(Arc::new(LoeState::Fragment {
        anchor: None,
        entries: entries.iter().copied().map(loe_point).collect(),
        k: K,
    }));
}

/// The selection A X with a stored fork A F2 F3 F4 F5 that the LoE held back
/// and now allows, before anything has looked at the stored blocks again.
async fn with_a_deferred_better_fork(h: &mut Harness, a: (u64, Hash32)) -> [(u64, Hash32); 2] {
    let x = extend(h, a.0 + 1, 2, a.1).await;
    publish_loe(h, &[a, x]);
    let f = forge_chain(h, x.0 + 20, a.1, 2..=5).await;
    for block in &f {
        h.deliver(&block.cbor).await;
    }
    assert_tip(h, x, "the LoE holds the fork back").await;
    h.node.loe_out.store(Arc::new(LoeState::Disabled));
    [x, f[3].at]
}

/// The added block is on a poor side chain. The better stored fork does not
/// contain it, so nothing changes; the reprocess is what selects the fork.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_on_a_side_chain_does_not_select_another_stored_fork() {
    let (mut h, a) = harness().await;
    let [x, f5] = with_a_deferred_better_fork(&mut h, a).await;
    let side = forge_chain(&mut h, f5.0 + 20, a.1, 2..=2).await.remove(0);

    h.deliver(&side.cbor).await;

    assert!(h.node.chain_db.read().await.has_block(&side.at.1));
    assert_tip(&h, x, "the only candidate holds the side block").await;

    h.node.reprocess_stored_blocks().await;
    assert_tip(&h, f5, "the reprocess looks at every stored chain").await;
}

/// The added block extends the selection. It is selected, though the stored
/// fork is longer, and the reprocess then selects the fork.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_on_the_tip_is_selected_beside_a_better_stored_fork() {
    let (mut h, a) = harness().await;
    let [x, f5] = with_a_deferred_better_fork(&mut h, a).await;
    let next = forge_chain(&mut h, f5.0 + 20, x.1, 3..=3).await.remove(0);

    h.deliver(&next.cbor).await;
    assert_tip(&h, next.at, "the only candidate ends in the added block").await;

    h.node.reprocess_stored_blocks().await;
    assert_tip(&h, f5, "the reprocess looks at every stored chain").await;
}

/// The LoE fragment runs A F2 F3, and the stored chain A F2 F3 G4 leaves it at
/// F3 while the peers go on with a block this node does not have. `trimToLoE`
/// keeps the shared part: F3 is selected, not nothing (L828-850, `candPrefix`).
#[tokio::test(flavor = "multi_thread")]
async fn a_chain_that_leaves_the_loe_fragment_is_selected_up_to_there() {
    let (mut h, a) = harness().await;
    let f = forge_chain(&mut h, a.0 + 1, a.1, 2..=4).await;
    let peers_next = (f[2].at.0 + 1, Hash32::from_bytes([0xD4; 32]));
    publish_loe(&h, &[a, f[0].at, f[1].at, peers_next]);
    for block in f[1..].iter().rev() {
        h.deliver(&block.cbor).await;
    }
    assert_tip(&h, a, "F2 is missing").await;

    h.deliver(&f[0].cbor).await;

    assert_tip(&h, f[1].at, "the shared part of the chain is selected").await;
}

// ── A block from the future ─────────────────────────────────────────────────

/// The run loop's slot arm at `slot`, and the request it may leave.
async fn slot_comes(h: &mut Harness, slot: u64) {
    h.node.wall_clock_slot_for_test = Some(slot);
    let stop = h
        .node
        .on_clock_wake(Ok(Some(dugite_primitives::time::SlotNo(slot))))
        .await;
    assert!(stop.is_none());
    serve_reselect(h).await;
}

/// Haskell's ChainSync client waits until the slot of a header has come, and
/// the block is added after that (`InFutureCheck`). dugite finds out when it
/// applies the block. The stored block is passed over until its slot, and then
/// selected, with no child to bring it in.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_from_the_future_is_selected_when_its_slot_comes() {
    let (mut h, a) = harness().await;
    let b = forge_chain(&mut h, a.0 + 20, a.1, 2..=2).await.remove(0);
    h.node.wall_clock_slot_for_test = Some(a.0);

    h.deliver(&b.cbor).await;
    assert_tip(&h, a, "the slot has not come").await;
    assert!(!h.is_marked_invalid(&b.at.1).await, "nor is it invalid");
    slot_comes(&mut h, a.0 + 1).await;
    assert_tip(&h, a, "nor has it a slot later").await;

    slot_comes(&mut h, b.at.0).await;
    assert_tip(&h, b.at, "the slot has come").await;
}

/// The same for the last block of a fork, found in the replay of the switch:
/// the chain selected before stays selected, and the fork is selected when the
/// slot comes.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_ending_in_a_future_block_is_selected_when_its_slot_comes() {
    let (mut h, a) = harness().await;
    let x = extend(&mut h, a.0 + 1, 2, a.1).await;
    let f = forge_chain(&mut h, x.0 + 20, a.1, 2..=2).await.remove(0);
    let last = forge_chain(&mut h, f.at.0 + 20, f.at.1, 3..=3)
        .await
        .remove(0);
    h.node.wall_clock_slot_for_test = Some(f.at.0);
    h.deliver(&f.cbor).await;
    assert_tip(&h, x, "a side fork").await;

    h.deliver(&last.cbor).await;
    assert_tip(&h, x, "the switch is refused, and the selection stays").await;
    assert!(!h.is_marked_invalid(&last.at.1).await);

    slot_comes(&mut h, last.at.0).await;
    assert_tip(&h, last.at, "the slot has come").await;
}

// ── dugite's own cuts of the selection ask for a reselection ────────────────

/// Make the first block of the deferred Phase-2 window fail.
fn poison_first(h: &mut Harness) {
    use dugite_ledger::plutus::{Phase2WorkItem, SlotConfig};
    h.node.pending_phase2[0].items.push(Phase2WorkItem {
        tx_idx: 0,
        is_valid: true,
        tx_cbor: vec![0xff],
        utxo_pairs: vec![],
        cost_models_cbor: None,
        max_ex: (1_000_000, 1_000_000),
        slot_config: SlotConfig::preview(),
        protocol_major: PV as u32,
        era: Era::Conway,
        utxo_complete: true,
    });
}

/// A block refused by the deferred Phase-2 check takes the selection back below
/// blocks that competed with it. Haskell checks before it selects, so it is
/// never there; a stored fork that is now the best is selected without waiting
/// for a block on it.
#[tokio::test(flavor = "multi_thread")]
async fn a_deferred_refusal_selects_the_best_stored_fork() {
    let (mut h, a) = harness().await;
    h.node.defer_phase2_window = 8;
    h.node.wall_clock_slot_for_test = Some(10_000_000);
    // The block to be refused has a transaction for the verdict to be about.
    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([0x46; 32]),
        index: 0,
    };
    h.node
        .ledger_state
        .write()
        .await
        .utxo
        .utxo_set
        .insert(input.clone(), output_to(&spender(), 10_000_000));
    let (slot, _) = h
        .honest_leader_block(Era::Conway, PV, a.0 + 1, a.0 + 200, 2, a.1)
        .await;
    let spend = signed_spend(&spender(), input, 10_000_000);
    let refused_cbor = forge_with(&mut h, slot, 2, a.1, vec![spend]).await;
    let refused = *h.deliver(&refused_cbor).await.hash();
    let rest = forge_chain(&mut h, slot + 1, refused, 3..=4).await;
    for block in &rest {
        h.deliver(&block.cbor).await;
    }
    assert_tip(&h, rest[1].at, "control: the window is applied").await;
    let f = forge_chain(&mut h, rest[1].at.0 + 20, a.1, 2..=3).await;
    for block in &f {
        h.deliver(&block.cbor).await;
    }
    assert_tip(&h, rest[1].at, "control: the fork is shorter").await;
    poison_first(&mut h);

    h.node.flush_pending_phase2(false, None).await;
    assert!(h.is_marked_invalid(&refused).await, "control: refused");

    assert!(serve_reselect(&mut h).await, "a reselection is asked for");
    assert_tip(&h, f[1].at, "the best stored chain is selected").await;
}

/// The watchdog that cuts a selection the ledger does not follow leaves the cut
/// blocks stored. It asks for a reselection, which applies them again with the
/// full rules, without waiting for a block on them.
#[tokio::test(flavor = "multi_thread")]
async fn the_watchdog_cut_asks_for_a_reselection() {
    let (mut h, a) = harness().await;
    let b = forge_chain(&mut h, a.0 + 1, a.1, 2..=2).await.remove(0);
    let block: Block = h.decode(&b.cbor).unwrap();
    // Selected in the ChainDB, never applied.
    h.node
        .chain_db
        .write()
        .await
        .add_block(
            *block.hash(),
            block.slot(),
            block.block_number(),
            *block.prev_hash(),
            b.cbor.clone(),
        )
        .expect("store");
    assert_eq!(h.chain_db_tip_point().await, point(b.at));
    h.node.reselect.take();
    let (_stop, rx) = tokio::sync::watch::channel(false);
    h.node.spawn_ledger_behind_watchdog(
        std::time::Duration::from_millis(20),
        std::time::Duration::from_millis(200),
        rx,
    );
    let cut = async {
        while h.chain_db_tip_point().await != point(a) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(60), cut)
        .await
        .expect("the watchdog cuts the selection back");
    // The request follows the cut in the same tick.
    let asked = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        h.node.reselect.requested(),
    )
    .await;
    assert!(asked.is_ok(), "a reselection is asked for");

    h.node.reprocess_stored_blocks().await;
    assert_tip(&h, b.at, "the block is applied and selected").await;
}

/// Whether the ledger can go back to genesis decides if chains that start there
/// are candidates. When it becomes able to, the stored ones are looked at again:
/// nothing else would. Only the change asks, not every publication.
#[tokio::test(flavor = "multi_thread")]
async fn the_ledger_reaching_genesis_asks_for_a_reselection() {
    let (h, _) = harness().await;
    let ls = h.node.ledger_state.read().await.clone_without_utxos();
    h.node
        .ledger_seq
        .write()
        .await
        .reset_anchor(ls.clone_without_utxos());
    h.node.publish_ledger_can_reach_origin().await;
    h.node.reselect.take();
    h.node.publish_ledger_can_reach_origin().await;
    assert!(!h.node.reselect.take(), "control: not at genesis");

    let mut anchor = ls;
    anchor.tip = dugite_primitives::block::Tip::origin();
    h.node.ledger_seq.write().await.reset_anchor(anchor);
    h.node.publish_ledger_can_reach_origin().await;
    assert!(h.node.reselect.take(), "a reselection is asked for");
    h.node.publish_ledger_can_reach_origin().await;
    assert!(!h.node.reselect.take(), "once");
}

// ── A pending reselection is served ─────────────────────────────────────────

/// Select `blocks` in the ChainDB as an earlier run would have left them, past
/// the ledger and without a check.
async fn store_unchecked(h: &Harness, blocks: &[Undelivered]) {
    for b in blocks {
        let block: Block = h.decode(&b.cbor).unwrap();
        h.node
            .chain_db
            .write()
            .await
            .add_block(
                *block.hash(),
                block.slot(),
                block.block_number(),
                *block.prev_hash(),
                b.cbor.clone(),
            )
            .expect("store");
    }
}

/// At the start the selection is cut to the ledger's tip. The best stored chain is
/// then selected without a new block, as Haskell's `initialChainSelection` goes on
/// to its next candidate, also in Praos mode.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_cuts_the_selection_selects_the_best_stored_chain() {
    let (mut h, a) = harness().await;
    let (slot, _) = h
        .honest_leader_block(Era::Conway, PV, a.0 + 1, a.0 + 200, 2, a.1)
        .await;
    let cbor = forge_with(&mut h, slot, 2, a.1, vec![missing_input_spend()]).await;
    let bad = *h.decode(&cbor).unwrap().hash();
    let mut selected = vec![Undelivered {
        cbor,
        at: (slot, bad),
    }];
    selected.extend(forge_chain(&mut h, slot + 1, bad, 3..=5).await);
    let fork = forge_chain(&mut h, slot + 60, a.1, 2..=3).await;
    store_unchecked(&h, &selected).await;
    store_unchecked(&h, &fork).await;
    assert_eq!(
        h.chain_db_tip_point().await,
        point(selected[3].at),
        "control"
    );
    h.node.reselect.take();

    let (_stop, rx) = tokio::sync::watch::channel(false);
    h.node.settle_chain_db_with_ledger(&rx).await;
    assert_tip(&h, a, "control: cut to the ledger").await;
    assert!(serve_reselect(&mut h).await, "a reselection is asked for");
    assert_tip(&h, fork[1].at, "the best chain that is valid").await;
}

/// More forks with a refused block than one selection goes through, all longer than the
/// one good fork, stored while the LoE held them back.
struct RefusedForks {
    /// The tip of the node's chain.
    ours: (u64, Hash32),
    /// The tip of the good fork.
    good: (u64, Hash32),
    /// The blocks that will be refused.
    refused: Vec<Hash32>,
}

async fn more_refused_forks_than_the_cap() -> (Harness, RefusedForks) {
    let (mut h, a) = harness().await;
    h.enable_forging().await;
    // A switch goes back to `a`: the stake of the forging pool must be there too.
    h.node.reanchor_ledger_seq("test: a forging pool").await;
    let x = extend(&mut h, a.0 + 1, 2, a.1).await;
    let ours = extend(&mut h, x.0 + 1, 3, x.1).await;
    publish_loe(&h, &[a, x, ours]);
    // F2, and on it F3 and F4, and as many forks with a refused block 3 and blocks 4 and 5.
    let f = forge_chain(&mut h, ours.0 + 20, a.1, 2..=4).await;
    let mut from = f[2].at.0 + 1;
    let mut stored: Vec<Vec<u8>> = f.iter().map(|b| b.cbor.clone()).collect();
    let mut refused = Vec::new();
    for _ in 0..super::MAX_RESELECT_ROUNDS + 4 {
        let (slot, _) = h
            .honest_leader_block(Era::Conway, PV, from, from + 200, 3, f[0].at.1)
            .await;
        let bad = forge_with(&mut h, slot, 3, f[0].at.1, vec![missing_input_spend()]).await;
        let hash = *h.decode(&bad).unwrap().hash();
        stored.push(bad);
        refused.push(hash);
        let after = forge_chain(&mut h, slot + 1, hash, 4..=5).await;
        stored.extend(after.into_iter().map(|b| b.cbor));
        from = slot + 1;
    }
    for cbor in &stored {
        h.deliver(cbor).await;
    }
    assert_tip(&h, ours, "control: the LoE holds the forks back").await;
    h.node.loe_out.store(Arc::new(LoeState::Disabled));
    h.node.reselect.take();
    let good = f[2].at;
    (
        h,
        RefusedForks {
            ours,
            good,
            refused,
        },
    )
}

/// The node is on its chain again, with everything it has.
async fn assert_back(h: &Harness, ours: (u64, Hash32)) {
    assert_tip(h, ours, "back on our chain").await;
    assert_eq!(h.node.chain_db.read().await.visible_tip(), point(ours));
}

/// The node stays on its chain, looks again after a while with no new block, and
/// reaches the good one.
#[tokio::test(flavor = "multi_thread")]
async fn a_selection_that_ends_at_the_cap_goes_on_later() {
    let (mut h, forks) = more_refused_forks_than_the_cap().await;
    let (good, refused) = (forks.good, forks.refused);

    h.node.reprocess_stored_blocks().await;
    assert_back(&h, forks.ours).await;
    assert!(
        !h.node.reselect.is_pending(),
        "not at once: it must not spin"
    );

    let again = std::time::Duration::from_secs(20);
    tokio::time::timeout(again, h.node.reselect.requested())
        .await
        .expect("asked for again");
    h.node.reprocess_stored_blocks().await;
    assert_tip(&h, good, "the good fork").await;
    assert_eq!(
        still_stored(&h, &refused).await,
        refused.len(),
        "not a start: nothing is removed from the log"
    );
}

/// Haskell is on its chain all the time while it validates others. Here the slot after a
/// selection that ended at the cap is ours, and the block goes on from our chain.
#[tokio::test(flavor = "multi_thread")]
async fn our_slot_is_met_right_after_a_selection_that_ends_at_the_cap() {
    let (mut h, forks) = more_refused_forks_than_the_cap().await;
    h.node.reprocess_stored_blocks().await;
    let forged = h
        .forge_first_block_in(forks.ours.0 + 1, forks.ours.0 + 200)
        .await;
    let forged = forged.expect("a block of ours");
    let db = h.node.chain_db.read().await;
    assert_eq!(db.visible_tip(), point(forged));
    assert!(db.is_on_chain(&forks.ours.1), "on our chain");
}

async fn still_stored(h: &Harness, blocks: &[Hash32]) -> usize {
    let db = h.node.chain_db.read().await;
    blocks.iter().filter(|hash| db.has_block(hash)).count()
}

/// The same at a start: the pass that is asked for after the cap still belongs to the
/// start, and removes what it refuses.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_ends_at_the_cap_removes_what_the_later_pass_refuses() {
    let (mut h, forks) = more_refused_forks_than_the_cap().await;
    let (good, refused) = (forks.good, forks.refused);
    let (_stop, rx) = tokio::sync::watch::channel(false);
    h.node.settle_chain_db_with_ledger(&rx).await;
    assert_eq!(still_stored(&h, &refused).await, refused.len(), "control");

    assert!(serve_reselect(&mut h).await, "the start asks");
    assert_back(&h, forks.ours).await;
    let left = still_stored(&h, &refused).await;
    assert!(left > 0 && left < refused.len(), "control: {left}");

    let again = std::time::Duration::from_secs(20);
    tokio::time::timeout(again, h.node.reselect.requested())
        .await
        .expect("asked for again");
    h.node.reprocess_stored_blocks().await;
    assert_tip(&h, good, "the good fork").await;
    assert_eq!(still_stored(&h, &refused).await, 0);
}

/// The wait doubles while selections end at the cap, up to about a minute, and
/// starts again after one that settled.
#[tokio::test(flavor = "multi_thread")]
async fn the_wait_after_the_cap_grows_and_is_bounded() {
    let (mut h, a) = harness().await;
    let waits: Vec<u64> = (0..9)
        .map(|_| h.node.ask_for_a_later_reselection().as_secs())
        .collect();
    assert_eq!(waits, [1, 2, 4, 8, 16, 32, 64, 64, 64]);
    // A switch that settles.
    let x = extend(&mut h, a.0 + 1, 2, a.1).await;
    for block in forge_chain(&mut h, x.0 + 20, a.1, 2..=3).await {
        h.deliver(&block.cbor).await;
    }
    assert_eq!(h.node.ask_for_a_later_reselection().as_secs(), 1);
    // A pass that finds nothing better has settled too.
    h.node.reprocess_stored_blocks().await;
    assert_eq!(h.node.ask_for_a_later_reselection().as_secs(), 1);
}

/// A held block stays stored until its slot comes, unless that is too far ahead.
/// So does a chain that a switch rolled back.
#[tokio::test(flavor = "multi_thread")]
async fn held_and_rolled_back_blocks_stay_stored() {
    let (mut h, a) = harness().await;
    let b = forge_chain(&mut h, a.0 + 50, a.1, 2..=2).await.remove(0);
    h.node.wall_clock_slot_for_test = Some(a.0);
    h.deliver(&b.cbor).await;
    assert_tip(&h, a, "control: held").await;
    assert!(!h.is_marked_invalid(&b.at.1).await, "control: held");
    assert_eq!(still_stored(&h, &[b.at.1]).await, 1);

    // The harness forges no block that is this far ahead, so its slot is made up.
    let (mut h, a) = harness().await;
    let x = extend(&mut h, a.0 + 1, 2, a.1).await;
    let y = extend(&mut h, x.0 + 1, 3, x.1).await;
    h.node.wall_clock_slot_for_test = Some(a.0);
    let far = a.0 + 50 + dugite_storage::InvalidBlockCache::MAX_KEPT_EARLY_SLOTS;
    let far = dugite_primitives::time::SlotNo(far);
    h.node.hold_early_block(x.1, far, &point(a)).await;
    assert_tip(&h, a, "control: taken off").await;
    assert_eq!(still_stored(&h, &[x.1, y.1]).await, 0);
    assert_eq!(still_stored(&h, &[a.1]).await, 1);

    let (mut h, a) = harness().await;
    let x = extend(&mut h, a.0 + 1, 2, a.1).await;
    for block in forge_chain(&mut h, x.0 + 20, a.1, 2..=3).await {
        h.deliver(&block.cbor).await;
    }
    assert_ne!(h.chain_db_tip_point().await, point(x), "control: a switch");
    assert_eq!(still_stored(&h, &[x.1]).await, 1);
}

/// A pending reselection is served when a slot begins, and the forger builds on its result.
#[tokio::test(flavor = "multi_thread")]
async fn a_pending_reselection_is_served_when_a_slot_begins() {
    let (mut h, a) = harness().await;
    h.enable_forging().await;
    // The switch goes back to `a`: the stake of the forging pool must be there too.
    h.node.reanchor_ledger_seq("test: a forging pool").await;
    let [_, best] = with_a_deferred_better_fork(&mut h, a).await;
    let (slot, _) = h
        .honest_leader_block(Era::Conway, PV, best.0 + 1, best.0 + 200, 6, best.1)
        .await;
    h.node.reselect.request();
    h.node.wall_clock_slot_for_test = Some(slot);

    let wake = Ok(Some(dugite_primitives::time::SlotNo(slot)));
    assert!(h.node.on_clock_wake(wake).await.is_none());
    assert_tip(&h, best, "the better fork is selected").await;
    h.node
        .forge_on_copies_at(dugite_primitives::time::SlotNo(slot))
        .await;

    let db = h.node.chain_db.read().await;
    assert!(db.is_on_chain(&best.1));
    let tip = db.get_tip().point;
    assert_eq!(
        tip.slot(),
        Some(dugite_primitives::time::SlotNo(slot)),
        "and the forged block is on it"
    );
}

/// The run loop serves a request while nothing else happens: no block, no slot.
#[test]
fn the_run_loop_serves_a_reselection() {
    use super::empty_topology_tests::{counted_clock, empty_topology, with_hang_guard};
    with_hang_guard("the_run_loop_serves_a_reselection", || async {
        let (mut h, a) = harness().await;
        // Held back by the LoE, which is on another chain. An extension, not a fork: the run starts with an empty
        // rollback window and no snapshot, so it could not leave `a`.
        publish_loe(&h, &[a, (a.0 + 1, Hash32::from_bytes([0x99; 32]))]);
        let block = forge_chain(&mut h, a.0 + 1, a.1, 2..=2).await.remove(0);
        h.deliver(&block.cbor).await;
        assert_tip(&h, a, "control: held back").await;
        let best = block.at;
        h.node.topology = empty_topology(&h);
        // A clock that stands still, so that no slot comes.
        let (clock, _) = counted_clock(&h, best.0 + 5, 1).await;
        let now = clock();
        h.node.slot_clock_now_for_test = Some(Box::new(move || now));
        let (reselect, loe) = (h.node.reselect.clone(), h.node.loe_out.clone());
        let tip = h.node.ledger_tip_slot_tx.subscribe();
        let best_slot = dugite_primitives::time::SlotNo(best.0);
        let drive = async {
            let pause = std::time::Duration::from_millis(20);
            reselect.request();
            while reselect.is_pending() {
                tokio::time::sleep(pause).await;
            }
            // The first slot has been handled by now.
            tokio::time::sleep(pause * 50).await;
            assert_ne!(*tip.borrow(), Some(best_slot), "control: held back");
            loe.store(Arc::new(LoeState::Disabled));
            reselect.request();
            while *tip.borrow() != Some(best_slot) {
                tokio::time::sleep(pause).await;
            }
        };
        tokio::select! {
            biased;
            r = h.node.run() => panic!("Node::run returned: {r:?}"),
            () = drive => {}
            () = tokio::time::sleep(std::time::Duration::from_secs(60)) => {
                panic!("the request was not served")
            }
        }
    });
}
