//! A deferred Phase-2 refusal must leave the node where the synchronous
//! refusal does.
//!
//! With `DUGITE_DEFER_PHASE2_WINDOW` set, catch-up blocks are applied to the
//! ledger at once and their Plutus is evaluated later, in a pooled flush. A
//! block the flush refuses was already stored in the ChainDB and selected as
//! its tip. The synchronous path (`apply_fetched_block`'s ledger-failure arm)
//! caches the hash invalid, cuts the selected chain back to the parent and
//! reports the peer, as Haskell's `ChainSel.validateCandidate` does on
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
use super::Phase2FlushOutcome;
use dugite_primitives::era::Era;

const PV: u64 = 10;

fn point(p: (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(p.0), p.1)
}

fn utxo(n: u8) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([n; 32]),
        index: 0,
    }
}

/// A node on a chain with one block (`A`), deferral on, and a peer tip far
/// enough ahead that every later block is deferred.
async fn deferring_harness() -> (Harness, (u64, Hash32)) {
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
    h.node.metrics.update_peer_tip(10_000_000);
    (h, a)
}

/// Deliver the next block after `parent`, carrying a valid spend of `input`
/// when given (an empty block otherwise). It is applied to the ledger and
/// deferred.
async fn deliver_deferred(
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

/// Make the pending window entry at `idx` fail evaluation with a block-fatal
/// collection error: a work item whose transaction cannot be decoded.
fn poison(h: &mut Harness, idx: usize) {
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

fn assert_peer_reported_once(h: &mut Harness) {
    let (_, kind) = h.peer_rx.try_recv().expect("the serving peer is reported");
    assert_eq!(kind, PeerFailureKind::ProtocolFault);
    assert!(h.peer_rx.try_recv().is_err(), "reported exactly once");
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

    let out = h.node.flush_pending_phase2(false, false).await;

    assert_eq!(out, Phase2FlushOutcome::Confirmed);
    assert_eq!(h.ledger_tip_point().await, point((b.slot().0, *b.hash())));
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
    assert!(!h.is_marked_invalid(b.hash()).await);
    assert!(h.peer_rx.try_recv().is_err(), "no peer is reported");
    assert!(h.node.defer_phase2_window > 0, "deferral stays on");
}

/// The stall: the flush refuses the only block of the window. The block is
/// cached invalid, the ChainDB tip and the ledger are both back at its parent,
/// the peer is reported, and the chain then moves on through an honest
/// sibling instead of failing `connects_to_tip` for ever.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_deferred_block_is_marked_invalid_and_the_chain_cut_back() {
    let (mut h, a) = deferring_harness().await;
    let b = deliver_deferred(&mut h, a, 2, Some(utxo(0x46))).await;
    poison(&mut h, 0);
    assert_eq!(h.chain_db_tip_point().await, point((b.slot().0, *b.hash())));

    let out = h.node.flush_pending_phase2(false, false).await;

    assert_eq!(out, Phase2FlushOutcome::Rejected);
    assert_eq!(h.ledger_tip_point().await, point(a), "ledger back at A");
    assert_eq!(
        h.chain_db_tip_point().await,
        point(a),
        "the refused block must not stay the ChainDB tip"
    );
    assert!(h.is_marked_invalid(b.hash()).await, "B is cached invalid");
    assert_peer_reported_once(&mut h);
    assert_eq!(h.node.defer_phase2_window, 0, "deferral is switched off");
    assert!(h.node.pending_phase2.is_empty());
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
    h.node.flush_pending_phase2(false, false).await;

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

    let out = h.node.flush_pending_phase2(false, false).await;

    assert_eq!(out, Phase2FlushOutcome::Rejected);
    assert_eq!(h.ledger_tip_point().await, point(p1), "B1 stays confirmed");
    assert_eq!(h.chain_db_tip_point().await, point(p1));
    assert!(h.is_marked_invalid(b2.hash()).await, "B2 is refused");
    assert!(!h.is_marked_invalid(b1.hash()).await);
    assert!(!h.is_marked_invalid(b3.hash()).await, "B3 is only undone");
    assert_peer_reported_once(&mut h);
}

/// A refusal found by the flush a fork switch runs first: the selected chain
/// is already the new fork, so it is not cut back, but the verdict is the
/// same: B is cached invalid, the ledger is back at its parent for the switch
/// to roll on, and the peer is reported.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_during_a_fork_switch_leaves_the_selected_chain_to_the_switch() {
    let (mut h, a) = deferring_harness().await;
    let b = deliver_deferred(&mut h, a, 2, Some(utxo(0x46))).await;
    poison(&mut h, 0);

    let out = h.node.flush_pending_phase2(false, true).await;

    assert_eq!(out, Phase2FlushOutcome::Rejected);
    assert_eq!(h.ledger_tip_point().await, point(a));
    assert_eq!(
        h.chain_db_tip_point().await,
        point((b.slot().0, *b.hash())),
        "the switch owns the selected chain"
    );
    assert!(h.is_marked_invalid(b.hash()).await);
    assert_peer_reported_once(&mut h);
}
