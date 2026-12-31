//! A deferred Phase-2 refusal must leave the node where the synchronous
//! refusal does.
//!
//! With `DUGITE_DEFER_PHASE2_WINDOW` set, catch-up blocks are applied to the
//! ledger at once and their Plutus is evaluated later, in a pooled flush. A
//! block the flush refuses was already stored in the ChainDB and selected as
//! its tip. The synchronous path (`apply_fetched_block`'s ledger-failure arm)
//! caches the hash invalid, cuts the selected chain back to the parent and
//! holds the peer to it, as Haskell's `ChainSel.validateCandidate` does on
//! `ValidateLedgerError`. The flush used to roll back only the ledger, which
//! left the refused block as the ChainDB tip: every later block failed
//! `connects_to_tip`, and the node stalled until a restart.
//!
//! These tests drive the real node as `body_binding_tests` does: blocks from
//! the real forge go through `apply_fetched_block` with deferral on, and the
//! real `flush_pending_phase2` evaluates the window. The one thing injected is
//! the evaluation INPUT: the forged blocks carry no Plutus transaction, so a
//! work item that cannot be translated (a collection error, block-fatal from
//! Babbage on) is added to the deferred block's window entry.

use dugite_primitives::block::{Block, Point};
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::TransactionInput;

use super::body_binding_tests::forge_with;
use super::connection_lifecycle::PeerFailureKind;
use super::era_tag_tests::Harness;
use super::startup_replay_tests::{output_to, signed_spend, spender};
use super::{BlockSource, Phase2FlushOutcome};
use dugite_primitives::era::Era;

const PV: u64 = 10;

fn point(p: (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(p.0), p.1)
}

pub(super) fn utxo(n: u8) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([n; 32]),
        index: 0,
    }
}

/// A node on a chain with one block (`A`), deferral on, and the wall clock far
/// enough ahead of the chain that every later block is deferred.
pub(super) async fn deferring_harness() -> (Harness, (u64, Hash32)) {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    for n in [0x46, 0x47, 0x48] {
        h.node
            .ledger_state
            .write()
            .await
            .utxo
            .utxo_set
            .insert(utxo(n), output_to(&spender(), 10_000_000));
    }
    h.node.defer_phase2_window = 8;
    h.node.wall_clock_slot_for_test = Some(10_000_000);
    (h, a)
}

/// Deliver the next block after `parent`, carrying a valid spend of `input`
/// when given (an empty block otherwise). It is applied to the ledger and
/// deferred.
pub(super) async fn deliver_deferred(
    h: &mut Harness,
    parent: (u64, Hash32),
    block_no: u64,
    input: Option<TransactionInput>,
) -> Block {
    let (slot, empty) = h
        .honest_leader_block(
            Era::Conway,
            PV,
            parent.0 + 1,
            parent.0 + 200,
            block_no,
            parent.1,
        )
        .await;
    let cbor = match input {
        Some(i) => {
            forge_with(
                h,
                slot,
                block_no,
                parent.1,
                vec![signed_spend(&spender(), i, 10_000_000)],
            )
            .await
        }
        None => empty,
    };
    let block = h.deliver(&cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        point((slot, *block.hash())),
        "control: the block is applied to the ledger"
    );
    block
}

/// The metrics and the state a local client acquires show the block `at`.
async fn assert_followed(h: &Harness, at: &Point) {
    use std::sync::atomic::Ordering::Relaxed;
    let tip = h.node.ledger_state.read().await.tip.clone();
    assert_eq!(&tip.point, at, "the ledger");
    let m = &h.node.metrics;
    let shown = (m.slot_number.load(Relaxed), m.block_number.load(Relaxed));
    let slot = at.slot().map_or(0, |s| s.0);
    assert_eq!(shown, (slot, tip.block_number.0), "the metrics");
    let acquired = h.node.local_states.current().await.expect("a state");
    assert_eq!(&acquired.tip.point, at, "the state for queries");
}

/// Pool two txs: one that spends an output of `block`, and is invalid once that is undone,
/// and one that is valid on `A` too. Returns the second.
async fn pool_a_tx_of_the_window(h: &Harness, block: &Block) -> Hash32 {
    let change = TransactionInput {
        transaction_id: block.transactions[0].hash,
        index: 0,
    };
    let invalid = signed_spend(&spender(), change, 9_600_000);
    let valid = signed_spend(&spender(), utxo(0x48), 10_000_000);
    let kept = valid.hash;
    for tx in [invalid, valid] {
        h.node.mempool.add_tx(tx.hash, tx, 600).expect("pooled");
    }
    kept
}

/// Make the pending window entry at `idx` fail evaluation with a block-fatal
/// collection error: a work item whose transaction cannot be decoded.
pub(super) fn poison(h: &mut Harness, idx: usize) {
    use dugite_ledger::plutus::{Phase2WorkItem, SlotConfig};
    h.node.pending_phase2[idx].items.push(Phase2WorkItem {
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

/// The peer that [`Harness::deliver`] delivers from.
fn server() -> std::net::SocketAddr {
    "127.0.0.1:3001".parse().unwrap()
}

fn assert_reported_once(h: &mut Harness, server: std::net::SocketAddr) {
    let kind = PeerFailureKind::ProtocolFault(super::peer_connection::ConnectionNumber::NONE);
    assert_eq!(h.peer_rx.try_recv().ok(), Some((server, kind)));
    assert!(h.peer_rx.try_recv().is_err(), "reported exactly once");
}

/// `server` was held to the refusal of `block`: it was forgiven, and that is used up.
/// Had nobody been held to it, the same block would be forgiven here.
pub(super) async fn assert_forgiven_once(
    h: &mut Harness,
    server: std::net::SocketAddr,
    block: &Block,
) {
    assert!(h.peer_rx.try_recv().is_err(), "a first one is forgiven");
    let again = dugite_ledger::state::LedgerError::InvalidTransaction("again".into());
    h.node
        .punish_for_the_block(BlockSource::from(server), block, &again)
        .await;
    assert_reported_once(h, server);
}

/// Control: a window whose Plutus all passes is confirmed and left alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_confirmed_window_is_left_alone() {
    let (mut h, _a) = deferring_harness().await;
    let a = h.ledger_tip_point().await;
    let b = deliver_deferred(
        &mut h,
        (a.slot().unwrap().0, *a.hash().unwrap()),
        2,
        Some(utxo(0x46)),
    )
    .await;
    assert_eq!(
        h.node.pending_phase2.len(),
        1,
        "control: the block is deferred"
    );

    let out = h.node.flush_pending_phase2(false, None).await;

    assert_eq!(out, Phase2FlushOutcome::Confirmed);
    assert_eq!(h.ledger_tip_point().await, point((b.slot().0, *b.hash())));
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
    assert!(!h.is_marked_invalid(b.hash()).await);
    assert!(h.peer_rx.try_recv().is_err(), "no peer is reported");
    assert!(h.node.defer_phase2_window > 0, "deferral stays on");
}

/// The stall: the flush refuses the only block of the window. The block is
/// cached invalid, the ChainDB tip and the ledger are both back at its parent,
/// the peer is forgiven once, and the chain then moves on through an honest
/// sibling instead of failing `connects_to_tip` for ever.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_deferred_block_is_marked_invalid_and_the_chain_cut_back() {
    let (mut h, a) = deferring_harness().await;
    let b = deliver_deferred(&mut h, a, 2, Some(utxo(0x46))).await;
    poison(&mut h, 0);
    assert_eq!(h.chain_db_tip_point().await, point((b.slot().0, *b.hash())));

    let out = h.node.flush_pending_phase2(false, None).await;

    assert_eq!(out, Phase2FlushOutcome::Rejected);
    assert_eq!(h.ledger_tip_point().await, point(a), "ledger back at A");
    assert_eq!(
        h.chain_db_tip_point().await,
        point(a),
        "the refused block must not stay the ChainDB tip"
    );
    assert!(h.is_marked_invalid(b.hash()).await, "B is cached invalid");
    assert_forgiven_once(&mut h, server(), &b).await;
    assert_eq!(h.node.defer_phase2_window, 0, "deferral is switched off");
    assert!(h.node.pending_phase2.is_empty());
}

/// The followers of the ledger go back with it, though no block may follow: the metrics,
/// the N2C snapshot and the mempool.
#[tokio::test(flavor = "multi_thread")]
async fn the_node_shows_the_parent_of_a_refused_deferred_block() {
    let (mut h, a) = deferring_harness().await;
    let b = deliver_deferred(&mut h, a, 2, Some(utxo(0x46))).await;
    h.node.update_query_state().await;
    assert_followed(&h, &point((b.slot().0, *b.hash()))).await;
    let kept = pool_a_tx_of_the_window(&h, &b).await;
    poison(&mut h, 0);

    let out = h.node.flush_pending_phase2(false, None).await;

    assert_eq!(out, Phase2FlushOutcome::Rejected);
    assert_followed(&h, &point(a)).await;
    assert_eq!(h.node.mempool.tx_hashes_ordered(), vec![kept]);
}

/// The same when the flush runs ahead of a fork switch and refuses the intersection: the
/// switch is given up before its replay begins.
#[tokio::test(flavor = "multi_thread")]
async fn the_node_shows_where_a_switch_given_up_before_its_replay_leaves_it() {
    let (mut h, a) = deferring_harness().await;
    let (window, (_slot, cbor)) = window_then_fork(&mut h, a, 0).await;
    h.node.update_query_state().await;
    let old = &window[2];
    assert_followed(&h, &point((old.slot().0, *old.hash()))).await;
    let kept = pool_a_tx_of_the_window(&h, &window[0]).await;
    poison(&mut h, 0);
    h.deliver(&cbor).await;

    assert_followed(&h, &point(a)).await;
    assert_eq!(h.node.mempool.tx_hashes_ordered(), vec![kept]);
}

/// A tip whose block cannot be read, and Origin, which has none, are shown too.
#[tokio::test(flavor = "multi_thread")]
async fn a_tip_without_a_readable_block_is_shown() {
    let (mut h, a) = deferring_harness().await;
    let unreadable = Point::Specific(SlotNo(a.0), Hash32::from_bytes([0xEE; 32]));
    for tip in [unreadable, Point::Origin] {
        h.node.update_query_state().await;
        h.node.metrics.set_slot(99);
        h.node.metrics.set_block_number(98);
        {
            let mut ls = h.node.ledger_state.write().await;
            if tip == Point::Origin {
                ls.tip.block_number = dugite_primitives::time::BlockNo(0);
            }
            ls.tip.point = tip.clone();
        }
        // The deltas go with the ledger, as in a real rollback.
        h.node.reanchor_ledger_seq("test").await;
        h.node
            .follow_fork_switch(super::ForkReplay::default())
            .await;
        assert_followed(&h, &tip).await;
    }
}

/// A pool with one leader slot can sign any number of such blocks at one height. The
/// peer that passes them on is forgiven the first and disconnected over the second.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_refused_deferred_block_of_a_height_disconnects_its_server() {
    let (mut h, a) = deferring_harness().await;
    let mut from = a.0;
    for (n, input) in [0x46, 0x47].into_iter().enumerate() {
        // The first refusal switched deferral off.
        h.node.defer_phase2_window = 8;
        let b = deliver_deferred(&mut h, (from, a.1), 2, Some(utxo(input))).await;
        from = b.slot().0;
        assert_eq!(h.node.pending_phase2.len(), 1, "control: deferred");
        poison(&mut h, 0);

        let out = h.node.flush_pending_phase2(false, None).await;

        assert_eq!(out, Phase2FlushOutcome::Rejected);
        assert!(h.is_marked_invalid(b.hash()).await, "control: refused");
        assert_eq!(h.ledger_tip_point().await, point(a));
        if n == 0 {
            assert!(h.peer_rx.try_recv().is_err(), "the first is forgiven");
        } else {
            assert_reported_once(&mut h, server());
        }
    }
}

/// The stall itself, seen from the outside: after a refusal the node must
/// still follow the chain. The peer's next block (B's child) is not adopted,
/// and an honest sibling of B is, so the ledger tip keeps advancing. Before
/// the fix the ChainDB tip stayed at B while the ledger was at A, so every
/// later block failed `connects_to_tip` and was skipped.
#[tokio::test(flavor = "multi_thread")]
async fn the_node_still_follows_the_chain_after_a_deferred_refusal() {
    let (mut h, a) = deferring_harness().await;
    let b = deliver_deferred(&mut h, a, 2, Some(utxo(0x46))).await;
    poison(&mut h, 0);
    h.node.flush_pending_phase2(false, None).await;

    let (c_slot, c_cbor) = h
        .honest_leader_block(
            Era::Conway,
            PV,
            b.slot().0 + 1,
            b.slot().0 + 200,
            3,
            *b.hash(),
        )
        .await;
    h.deliver(&c_cbor).await;
    assert_eq!(h.ledger_tip_point().await, point(a), "C on invalid B waits");

    let (bp_slot, bp_cbor) = h
        .honest_leader_block(Era::Conway, PV, c_slot + 1, c_slot + 200, 2, a.1)
        .await;
    let bp = h.deliver(&bp_cbor).await;
    assert_eq!(h.ledger_tip_point().await, point((bp_slot, *bp.hash())));
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
}

/// Several blocks in the window: the blocks before the refused one stay
/// confirmed, the refused one is cached invalid, and the later ones are undone
/// with it but not themselves blamed.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_refused_block_of_a_window_is_marked_invalid() {
    let (mut h, a) = deferring_harness().await;
    let b1 = deliver_deferred(&mut h, a, 2, Some(utxo(0x46))).await;
    let p1 = (b1.slot().0, *b1.hash());
    let b2 = deliver_deferred(&mut h, p1, 3, Some(utxo(0x47))).await;
    let p2 = (b2.slot().0, *b2.hash());
    let b3 = deliver_deferred(&mut h, p2, 4, None).await;
    assert_eq!(h.node.pending_phase2.len(), 3);
    poison(&mut h, 1);

    let out = h.node.flush_pending_phase2(false, None).await;

    assert_eq!(out, Phase2FlushOutcome::Rejected);
    assert_eq!(h.ledger_tip_point().await, point(p1), "B1 stays confirmed");
    assert_eq!(h.chain_db_tip_point().await, point(p1));
    assert!(h.is_marked_invalid(b2.hash()).await, "B2 is refused");
    assert!(!h.is_marked_invalid(b1.hash()).await);
    assert!(!h.is_marked_invalid(b3.hash()).await, "B3 is only undone");
    assert_forgiven_once(&mut h, server(), &b2).await;
}

// ─── real fork switches ─────────────────────────────────────────────────────
//
// The flush a fork switch runs first meets a selected chain that is already the
// new fork. Where the refused block sits relative to the intersection decides
// what is safe: on the abandoned fork the switch drops it; at or below the
// intersection it is on the NEW chain too, and the switch's rollback to the
// intersection would re-apply it without validation (the replay covers only
// blocks above the intersection) unless the flush cuts the chain back.

async fn spent(h: &Harness, n: u8) -> bool {
    !h.node
        .ledger_state
        .read()
        .await
        .utxo
        .utxo_set
        .contains(&utxo(n))
}

/// A deferred window `[B, C, D]` on `A` (block numbers 2, 3, 4), then a
/// competing branch off window block `fork_from` (0 = B, 1 = C) that ends one
/// block longer than D, so its last block triggers the switch. Returns the
/// window blocks and the triggering block's slot and bytes.
pub(super) async fn window_then_fork(
    h: &mut Harness,
    a: (u64, Hash32),
    fork_from: usize,
) -> (Vec<Block>, (u64, Vec<u8>)) {
    let b = deliver_deferred(h, a, 2, Some(utxo(0x46))).await;
    let c = deliver_deferred(h, (b.slot().0, *b.hash()), 3, Some(utxo(0x47))).await;
    let d = deliver_deferred(h, (c.slot().0, *c.hash()), 4, Some(utxo(0x48))).await;
    assert_eq!(
        h.node.pending_phase2.len(),
        3,
        "control: B, C and D pending"
    );
    let window = vec![b, c, d];
    let parent_block_no = 2 + fork_from as u64;
    let mut prev = *window[fork_from].hash();
    // The first fork block is far enough after D that it cannot win a
    // tiebreak: it is a side fork. The last one makes the branch longest.
    let mut from = window[2].slot().0 + 20;
    let mut last = None;
    for block_no in (parent_block_no + 1)..=5 {
        let (slot, cbor) = h
            .honest_leader_block(Era::Conway, PV, from, from + 300, block_no, prev)
            .await;
        if block_no == 5 {
            last = Some((slot, cbor));
            break;
        }
        let blk = h.deliver(&cbor).await;
        assert_eq!(
            h.ledger_tip_point().await,
            point((window[2].slot().0, *window[2].hash())),
            "control: the fork block is a side fork"
        );
        prev = *blk.hash();
        from = slot + 1;
    }
    (window, last.expect("the branch reaches block number 5"))
}

/// Control: the real switch with a clean window ends on the new branch.
#[tokio::test(flavor = "multi_thread")]
async fn a_real_fork_switch_over_a_clean_window_completes() {
    let (mut h, a) = deferring_harness().await;
    let (_window, (slot, cbor)) = window_then_fork(&mut h, a, 0).await;
    let tip = h.deliver(&cbor).await;
    assert_eq!(h.ledger_tip_point().await, point((slot, *tip.hash())));
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
    assert!(h.node.pending_phase2.is_empty());
}

/// The refused block (C) is on the fork the switch abandons: it is cached
/// invalid and the switch completes onto the new branch.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_on_the_abandoned_fork_lets_the_switch_complete() {
    let (mut h, a) = deferring_harness().await;
    let (window, (slot, cbor)) = window_then_fork(&mut h, a, 0).await;
    poison(&mut h, 1);
    let tip = h.deliver(&cbor).await;

    assert!(
        h.is_marked_invalid(window[1].hash()).await,
        "C is cached invalid"
    );
    assert!(!h.is_marked_invalid(window[0].hash()).await, "B is not");
    assert_eq!(h.ledger_tip_point().await, point((slot, *tip.hash())));
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
    assert_forgiven_once(&mut h, server(), &window[1]).await;
}

/// The refused block (B) is the fork's intersection: it is on the new
/// selected chain too. It must not be adopted: the chain and the ledger are
/// cut back to its parent, its spend is not in the ledger, and the node
/// follows an honest sibling afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_at_the_intersection_is_not_adopted_by_the_switch() {
    let (mut h, a) = deferring_harness().await;
    let (window, (_slot, cbor)) = window_then_fork(&mut h, a, 0).await;
    poison(&mut h, 0);
    h.deliver(&cbor).await;

    assert!(
        h.is_marked_invalid(window[0].hash()).await,
        "B is cached invalid"
    );
    assert!(
        !spent(&h, 0x46).await,
        "B's spend must not be in the ledger"
    );
    assert_eq!(h.ledger_tip_point().await, point(a), "ledger at B's parent");
    assert_eq!(
        h.chain_db_tip_point().await,
        point(a),
        "chain cut to B's parent"
    );
    assert_eq!(h.node.ledger_halted(), None);
    assert_forgiven_once(&mut h, server(), &window[0]).await;

    let from = window[0].slot().0 + 1;
    let (bp_slot, bp_cbor) = h
        .honest_leader_block(Era::Conway, PV, from, from + 100, 2, a.1)
        .await;
    let bp = h.deliver(&bp_cbor).await;
    assert_eq!(h.ledger_tip_point().await, point((bp_slot, *bp.hash())));
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
}

/// The refused block (B) is strictly below the intersection (C): same
/// outcome, and C, which was valid, is not blamed.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_below_the_intersection_is_not_adopted_by_the_switch() {
    let (mut h, a) = deferring_harness().await;
    let (window, (_slot, cbor)) = window_then_fork(&mut h, a, 1).await;
    poison(&mut h, 0);
    h.deliver(&cbor).await;

    assert!(
        h.is_marked_invalid(window[0].hash()).await,
        "B is cached invalid"
    );
    assert!(
        !h.is_marked_invalid(window[1].hash()).await,
        "C is only undone"
    );
    assert!(
        !spent(&h, 0x46).await,
        "B's spend must not be in the ledger"
    );
    assert!(!spent(&h, 0x47).await, "nor C's");
    assert_eq!(h.ledger_tip_point().await, point(a));
    assert_eq!(h.chain_db_tip_point().await, point(a));
    assert_eq!(h.node.ledger_halted(), None);
    assert_forgiven_once(&mut h, server(), &window[0]).await;
}

/// A window entry whose parent is not the previous entry (the defer gate
/// flipped mid-window, so a synchronously applied block sits between them):
/// the chain is cut back to the refused block's own parent, not past the
/// valid block before it.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_cuts_back_to_the_refused_blocks_own_parent() {
    let (mut h, a) = deferring_harness().await;
    let b = deliver_deferred(&mut h, a, 2, Some(utxo(0x46))).await;
    let pb = (b.slot().0, *b.hash());
    // C is applied synchronously: deferral is off for it.
    h.node.defer_phase2_window = 0;
    let c = deliver_deferred(&mut h, pb, 3, Some(utxo(0x47))).await;
    h.node.defer_phase2_window = 8;
    assert_eq!(
        h.node.pending_phase2.len(),
        1,
        "control: C was not deferred"
    );
    let pc = (c.slot().0, *c.hash());
    let d = deliver_deferred(&mut h, pc, 4, Some(utxo(0x48))).await;
    assert_eq!(h.node.pending_phase2.len(), 2, "control: B and D pending");
    poison(&mut h, 1);

    let out = h.node.flush_pending_phase2(false, None).await;

    assert_eq!(out, Phase2FlushOutcome::Rejected);
    assert!(h.is_marked_invalid(d.hash()).await, "D is refused");
    assert!(!h.is_marked_invalid(c.hash()).await);
    assert_eq!(h.ledger_tip_point().await, point(pc), "C stays applied");
    assert_eq!(h.chain_db_tip_point().await, point(pc));
}

// ─── gate flips, re-adoption, deeper refusals ───────────────────────────────

/// After an aborted switch, the new fork's blocks above the refused block stay
/// in the VolatileDB. A further block on that fork must not get it re-adopted.
#[tokio::test(flavor = "multi_thread")]
async fn an_aborted_fork_is_not_readopted_by_a_later_block() {
    let (mut h, a) = deferring_harness().await;
    let (window, (slot, cbor)) = window_then_fork(&mut h, a, 0).await;
    poison(&mut h, 0);
    let tip = h.deliver(&cbor).await;
    assert_eq!(h.ledger_tip_point().await, point(a));
    // A child of the aborted fork's tip, then one more.
    let (s6, c6) = h
        .honest_leader_block(Era::Conway, PV, slot + 1, slot + 300, 6, *tip.hash())
        .await;
    let b6 = h.deliver(&c6).await;
    let (_s7, c7) = h
        .honest_leader_block(Era::Conway, PV, s6 + 1, s6 + 300, 7, *b6.hash())
        .await;
    h.deliver(&c7).await;
    assert_eq!(
        h.ledger_tip_point().await,
        point(a),
        "fork through B not re-adopted"
    );
    assert_eq!(h.chain_db_tip_point().await, point(a));
    assert!(!spent(&h, 0x46).await);
    assert!(h.is_marked_invalid(window[0].hash()).await);
    assert_eq!(h.node.ledger_halted(), None);
    // Re-delivering the refused block and the trigger changes nothing.
    h.deliver(&cbor).await;
    assert_eq!(h.ledger_tip_point().await, point(a));
    assert_eq!(h.chain_db_tip_point().await, point(a));
}

/// Gate flip mid-window AND a fork switch: window [B(def), C(sync), D(def)],
/// fork off B, D refused. D and its parent C are both on the abandoned fork,
/// so C is no longer on the ChainDB selected chain when the flush looks its
/// slot up. The node must not halt: the switch can complete.
#[tokio::test(flavor = "multi_thread")]
async fn a_gate_flip_then_a_refusal_on_the_abandoned_fork_does_not_halt() {
    let (mut h, a) = deferring_harness().await;
    let b = deliver_deferred(&mut h, a, 2, Some(utxo(0x46))).await;
    let pb = (b.slot().0, *b.hash());
    h.node.defer_phase2_window = 0;
    let c = deliver_deferred(&mut h, pb, 3, Some(utxo(0x47))).await;
    h.node.defer_phase2_window = 8;
    let d = deliver_deferred(&mut h, (c.slot().0, *c.hash()), 4, Some(utxo(0x48))).await;
    assert_eq!(h.node.pending_phase2.len(), 2);
    let mut prev = pb.1;
    let mut from = d.slot().0 + 20;
    let mut last = None;
    for block_no in 3..=5u64 {
        let (slot, cbor) = h
            .honest_leader_block(Era::Conway, PV, from, from + 300, block_no, prev)
            .await;
        if block_no == 5 {
            last = Some((slot, cbor));
            break;
        }
        let blk = h.deliver(&cbor).await;
        prev = *blk.hash();
        from = slot + 1;
    }
    let (slot, cbor) = last.unwrap();
    poison(&mut h, 1);
    let tip = h.deliver(&cbor).await;
    assert_eq!(h.node.ledger_halted(), None, "must not halt");
    assert!(h.is_marked_invalid(d.hash()).await);
    assert_eq!(h.ledger_tip_point().await, point((slot, *tip.hash())));
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
}

/// Scan claim: contiguous window [B, C, D], fork off B, D refused (its parent
/// C is on the abandoned fork too).
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_two_blocks_above_the_intersection_is_cached_and_the_switch_completes() {
    let (mut h, a) = deferring_harness().await;
    let (window, (slot, cbor)) = window_then_fork(&mut h, a, 0).await;
    poison(&mut h, 2);
    let tip = h.deliver(&cbor).await;
    assert_eq!(h.node.ledger_halted(), None);
    assert!(h.is_marked_invalid(window[2].hash()).await);
    assert!(!h.is_marked_invalid(window[1].hash()).await);
    assert_eq!(h.ledger_tip_point().await, point((slot, *tip.hash())));
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
    assert_forgiven_once(&mut h, server(), &window[2]).await;
}

/// A refusal on the abandoned fork whose parent the ledger cannot be put back
/// at (a point that is on no chain the LedgerSeq holds, with no snapshot to
/// restore it from): the node halts, and the switch is abandoned rather than
/// run over a ledger at an unknown point.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_ledger_rollback_on_the_abandoned_fork_halts_and_aborts_the_switch() {
    let (mut h, a) = deferring_harness().await;
    let (_window, (_slot, cbor)) = window_then_fork(&mut h, a, 0).await;
    poison(&mut h, 1);
    // A parent no ledger state was ever at.
    h.node.pending_phase2[1].parent =
        Point::Specific(SlotNo(a.0 + 1), Hash32::from_bytes([0xee; 32]));
    let tip = h.deliver(&cbor).await;

    assert!(h.node.ledger_halted().is_some(), "the ledger is halted");
    assert_ne!(
        h.ledger_tip_point().await,
        point((tip.slot().0, *tip.hash())),
        "the switch must not complete over a ledger at an unknown point"
    );
}

// ── The slot clock on a node that does not forge ────────────────────────────
//
// Haskell starts `hardForkBlockchainTime` for every node (`Node.hs` L549-564):
// `SystemClockMovedBack` is thrown from it (`HardFork.hs` L150-151) and the
// rethrow policy shuts the node down (`RethrowPolicy.hs` L83-84), relay or
// producer. The shutdown is the orderly one: the deferred Phase-2 window is
// confirmed before the snapshot.

/// A relay (no block-producer credentials) whose window holds one deferred block.
async fn relay_with_deferred_block() -> Harness {
    let (mut h, a) = deferring_harness().await;
    deliver_deferred(&mut h, a, 2, Some(utxo(0x46))).await;
    assert_eq!(
        h.node.pending_phase2.len(),
        1,
        "control: a block is deferred"
    );
    assert!(!h.node.forging.is_enabled(), "control: a relay");
    h
}

/// The fatal clock error on a relay confirms the Phase-2 window first, then
/// hands the error back to the run loop, whose result is a non-zero exit.
#[tokio::test(flavor = "multi_thread")]
async fn a_relay_confirms_phase2_then_stops_on_a_fatal_clock_error() {
    let mut h = relay_with_deferred_block().await;
    let fatal = super::forge_clock::SystemClockMovedBack {
        previous: 50,
        now: 20,
    };

    let stop = h.node.on_clock_wake(Err(fatal.clone())).await;

    assert_eq!(stop, Some(fatal.clone()), "the loop is told to stop");
    assert!(
        h.node.pending_phase2.is_empty(),
        "the Phase-2 window was flushed before the stop"
    );
    let exit = super::clock_fatal_exit(stop).expect_err("a non-zero exit");
    assert_eq!(exit.to_string(), "SystemClockMovedBack 50 20");
    assert!(super::clock_fatal_exit(None).is_ok());
}

/// A relay on a slot (the clock held a rewind of 20 s or less, or just ticked)
/// keeps running: no stop, no leadership check, and its window is left alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_relay_keeps_running_on_a_held_clock_and_forges_nothing() {
    let mut h = relay_with_deferred_block().await;
    let before = h
        .node
        .metrics
        .leader_checks_total
        .load(std::sync::atomic::Ordering::Relaxed);

    assert_eq!(h.node.on_clock_wake(Ok(Some(SlotNo(51)))).await, None);
    assert_eq!(h.node.on_clock_wake(Ok(None)).await, None);

    let after = h
        .node
        .metrics
        .leader_checks_total
        .load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(after, before, "a relay runs no leadership check");
    assert_eq!(h.node.pending_phase2.len(), 1, "the window is untouched");
}

/// The clock task panics (its wall-clock closure does). `panic = "unwind"` means
/// tokio swallows it; the run loop's slot arm must still see the task gone and
/// stop with a non-zero exit, after confirming the Phase-2 window. Driven through
/// the node's real slot-arm handler with the real `spawn_slot_clock` task.
#[tokio::test(flavor = "multi_thread")]
async fn a_panicking_clock_task_stops_the_node_with_a_non_zero_exit() {
    let mut h = relay_with_deferred_block().await;
    let clock = super::forge_clock::ForgeClock::new(
        h.node.era_history.clone(),
        Some(dugite_primitives::time::SystemStart {
            utc_time: chrono::Utc::now(),
        }),
        std::time::Duration::from_secs(1),
        Box::new(|| panic!("the wall clock panicked")),
        Box::new(|| None),
    );
    let mut slot_clock = super::forge_clock::spawn_slot_clock(clock);

    let changed = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        slot_clock.slot_rx.changed(),
    )
    .await
    .expect("the arm wakes when the task dies");
    assert!(changed.is_err(), "the sender is gone");

    let stop = h.node.on_slot_clock_change(changed, &mut slot_clock).await;

    assert_eq!(stop, Some(super::forge_clock::ClockStop::TaskDied));
    assert!(
        h.node.pending_phase2.is_empty(),
        "the Phase-2 window was flushed before the stop"
    );
    let exit = super::clock_stop_exit(stop).expect_err("a non-zero exit");
    assert!(exit.to_string().contains("slot clock task"), "{exit}");
}
