//! Which peer is disconnected over an invalid block, and which is forgiven.

use std::net::SocketAddr;

use super::*;
use crate::node::body_binding_tests::{forge_with, missing_input_spend, point};
use crate::node::era_tag_tests::Harness;
use crate::node::startup_replay_tests::extend;
use crate::node::ConnectionNumber;

const PV: u64 = 10;
const NOBODY: [SocketAddr; 0] = [];

fn peer(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

/// A Byron main block, or a block of a later `era`, as far as the rule reads it.
fn block(era: Era, number: u64, issuer: u8, issue_no: u64) -> Block {
    let cbor = crate::node::block_no_tests::preprod_byron_era()
        .pop()
        .unwrap();
    let mut block =
        dugite_serialization::decode_block_with_byron_epoch_length(&cbor, 21_600).unwrap();
    assert!(block.byron.is_some(), "control: a main block");
    if era != Era::Byron {
        block.byron = None;
    }
    block.era = era;
    block.header.block_number = BlockNo(number);
    block.header.issuer_vkey = vec![issuer; 32];
    block.header.operational_cert.sequence_number = issue_no;
    block
}

const START: BlockNo = BlockNo(0);

#[test]
fn a_peer_is_forgiven_a_better_block_than_the_last_one() {
    let mut traps = TrapHeaders::default();
    let source = BlockSource::from(peer(1));
    let mut forgives = |number, issuer, issue_no| {
        traps.forgives(source, &block(Era::Conway, number, issuer, issue_no), START)
    };
    assert!(forgives(5, 1, 0), "the first");
    assert!(!forgives(5, 1, 0), "the same again");
    assert!(!forgives(4, 2, 0), "a lower number");
    assert!(forgives(5, 2, 0), "the same number, another pool");
    assert!(forgives(5, 1, 1), "the same pool with a new certificate");
    assert!(!forgives(5, 2, 0), "all of them are remembered");
    assert!(forgives(6, 1, 0), "a higher number");
    assert!(!forgives(6, 1, 0));
    assert!(!forgives(5, 3, 0), "what was refused changed nothing");
}

#[test]
fn a_later_era_starts_afresh_and_an_earlier_one_is_not_forgiven() {
    let mut traps = TrapHeaders::default();
    let source = BlockSource::from(peer(1));
    let mut forgives = |era, number| traps.forgives(source, &block(era, number, 1, 0), START);
    assert!(forgives(Era::Babbage, 9));
    assert!(forgives(Era::Conway, 8), "a lower number in a later era");
    assert!(!forgives(Era::Babbage, 20));
}

#[test]
fn a_byron_block_has_to_be_better_whoever_issued_it() {
    let mut traps = TrapHeaders::default();
    let source = BlockSource::from(peer(1));
    let mut boundary = block(Era::Byron, 5, 1, 0);
    boundary.byron = None;
    assert!(traps.forgives(source, &block(Era::Byron, 5, 1, 0), START));
    assert!(!traps.forgives(source, &block(Era::Byron, 5, 2, 0), START));
    assert!(traps.forgives(source, &boundary, START));
    assert!(!traps.forgives(source, &boundary, START));
    assert!(!traps.forgives(source, &block(Era::Byron, 5, 1, 0), START));
}

#[test]
fn each_connection_has_its_own_record() {
    let mut traps = TrapHeaders::default();
    let bad = block(Era::Conway, 5, 1, 0);
    let on = |port, connection| BlockSource {
        peer: peer(port),
        connection,
    };
    let (first, second) = (ConnectionNumber::next(), ConnectionNumber::next());
    for source in [on(1, first), on(2, first), on(1, second)] {
        assert!(traps.forgives(source, &bad, START));
        assert!(!traps.forgives(source, &bad, START));
    }
}

#[test]
fn what_is_below_the_immutable_tip_is_not_remembered() {
    let mut traps = TrapHeaders::default();
    for port in 1..=3 {
        let bad = block(Era::Conway, port.into(), 1, 0);
        assert!(traps.forgives(BlockSource::from(peer(port)), &bad, START));
    }
    let other = block(Era::Conway, 9, 1, 0);
    assert!(traps.forgives(BlockSource::from(peer(4)), &other, BlockNo(3)));
    let mut left: Vec<_> = traps.0.keys().map(|source| source.peer.port()).collect();
    left.sort_unstable();
    assert_eq!(left, [3, 4]);
}

#[test]
fn the_sender_is_held_to_its_block_and_to_what_comes_before_it() {
    let [a, b, c, elsewhere] = [1, 2, 3, 4].map(|n| Hash32::from_bytes([n; 32]));
    let candidate = [a, b, c];
    let source = BlockSource::from(peer(1));
    let sent = |hash, sender| Some(AddedBlock { hash, sender });
    let by = Some(source);
    for (added, invalid, expected) in [
        (sent(b, by), a, Some(Invalidity::BlockPrefix)),
        (sent(b, by), b, Some(Invalidity::BlockItself)),
        (sent(b, by), c, None),
        (sent(elsewhere, by), a, None),
        // Our own block, and a selection that no block started.
        (sent(b, None), a, None),
        (None, a, None),
    ] {
        assert_eq!(
            held_to(added, &candidate, &invalid),
            expected.map(|invalidity| (source, invalidity))
        );
        assert_eq!(
            sender_after(added, &candidate, &invalid),
            by.filter(|_| expected == Some(Invalidity::BlockPrefix))
        );
    }
}

async fn harness() -> (Harness, (u64, Hash32)) {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    // A rollback rebuilds the ledger from the LedgerSeq anchor, which lacks the
    // stake the harness seeded after `Node::new`.
    let anchor = h.node.ledger_state.read().await.clone_without_utxos();
    h.node.ledger_seq.write().await.reset_anchor(anchor);
    (h, tip)
}

/// A block with a good header and an invalid body, at `from` or later.
async fn bad_body(h: &mut Harness, from: u64, number: u64, parent: Hash32) -> (u64, Vec<u8>) {
    let (slot, _) = h
        .honest_leader_block(Era::Conway, PV, from, from + 200, number, parent)
        .await;
    let cbor = forge_with(h, slot, number, parent, vec![missing_input_spend()]).await;
    (slot, cbor)
}

/// The peers reported since the last call.
fn reported(h: &mut Harness) -> Vec<SocketAddr> {
    std::iter::from_fn(|| h.peer_rx.try_recv().ok())
        .map(|(peer, _)| peer)
        .collect()
}

/// The live path: an honest relay that passes on one trap block keeps its connection,
/// and one that passes on another of the same pool at the same height does not.
#[tokio::test(flavor = "multi_thread")]
async fn a_relay_that_passes_on_an_invalid_body_stays_connected() {
    let (mut h, tip) = harness().await;
    let (relay, other) = (peer(4001), peer(4002));
    let mut slot = tip.0;
    for (from, held) in [(relay, vec![]), (relay, vec![relay]), (other, vec![])] {
        let (at, bad) = bad_body(&mut h, slot + 1, 2, tip.1).await;
        slot = at;
        let block = h.deliver_from(from, &bad).await;
        assert!(h.is_marked_invalid(block.hash()).await, "control: refused");
        assert_eq!(h.ledger_tip_point().await, point(tip));
        assert_eq!(h.chain_db_tip_point().await, point(tip));
        assert_eq!(reported(&mut h), held);
    }

    let next = extend(&mut h, slot + 1, 2, tip.1).await;
    let (_, bad) = bad_body(&mut h, next.0 + 1, 3, next.1).await;
    let block = h.deliver_from(relay, &bad).await;
    assert!(h.is_marked_invalid(block.hash()).await, "control: refused");
    assert_eq!(reported(&mut h), NOBODY, "a higher number");
}

/// A block that makes its chain win although an invalid block comes before it: the
/// sender of that block is held to it, the one that passed on the invalid block is not.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_on_top_of_an_invalid_one_disconnects_its_sender() {
    let (mut h, tip) = harness().await;
    let (relay, extender) = (peer(4001), peer(4002));
    let x = extend(&mut h, tip.0 + 1, 2, tip.1).await;

    // Far enough after `x` that it does not win the tie.
    let (slot, bad) = bad_body(&mut h, x.0 + 20, 2, tip.1).await;
    let bad = h.deliver_from(relay, &bad).await;
    assert!(
        !h.is_marked_invalid(bad.hash()).await,
        "control: a side fork, not judged yet"
    );
    let (_, child) = h
        .honest_leader_block(Era::Conway, PV, slot + 1, slot + 200, 3, *bad.hash())
        .await;
    h.deliver_from(extender, &child).await;

    assert!(h.is_marked_invalid(bad.hash()).await, "control: refused");
    assert_eq!(
        h.ledger_tip_point().await,
        point(x),
        "the good chain is kept"
    );
    assert_eq!(reported(&mut h), [extender]);
}

/// The invalid block is the one that made its chain win.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_that_switches_the_chain_and_is_invalid_itself_is_forgiven_once() {
    let (mut h, tip) = harness().await;
    let relay = peer(4001);
    let x = extend(&mut h, tip.0 + 1, 2, tip.1).await;
    let (slot, side) = h
        .honest_leader_block(Era::Conway, PV, x.0 + 20, x.0 + 220, 2, tip.1)
        .await;
    let side = h.deliver_from(relay, &side).await;
    assert_eq!(h.ledger_tip_point().await, point(x), "control: a side fork");

    let mut slot = slot;
    for held in [vec![], vec![relay]] {
        let (at, bad) = bad_body(&mut h, slot + 1, 3, *side.hash()).await;
        slot = at;
        let bad = h.deliver_from(relay, &bad).await;
        assert!(h.is_marked_invalid(bad.hash()).await, "control: refused");
        assert_eq!(reported(&mut h), held);
    }
}

/// What this node could not judge is held against nobody, neither the sender of the
/// block nor that of a block on top of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_failure_of_our_own_disconnects_nobody() {
    let (mut h, tip) = harness().await;
    let (_, cbor) = h
        .honest_leader_block(Era::Conway, PV, tip.0 + 1, tip.0 + 200, 2, tip.1)
        .await;
    let block = h.decode(&cbor).unwrap();
    let source = BlockSource::from(peer(4001));
    let top = Hash32::from_bytes([7; 32]);
    let added = Some(AddedBlock {
        hash: top,
        sender: Some(source),
    });
    let candidate = [*block.hash(), top];

    let ours = LedgerError::UtxoError("read".into());
    for _ in 0..2 {
        h.node.punish_for_the_block(source, &block, &ours).await;
    }
    h.node
        .punish_for_the_candidate(added, &candidate, &block, &ours)
        .await;
    assert_eq!(reported(&mut h), NOBODY);

    // Control: the same calls over an invalid block. A collection error is one, whatever
    // the tag of the transaction says.
    let collect = LedgerError::Phase2CollectErrors {
        slot: block.slot().0,
        tx_hash: "00".into(),
        error: "NoCostModel".into(),
    };
    for (port, bad) in [
        (4001, LedgerError::InvalidTransaction("fee".into())),
        (4003, collect),
    ] {
        let source = BlockSource::from(peer(port));
        let added = Some(AddedBlock {
            hash: top,
            sender: Some(source),
        });
        h.node.punish_for_the_block(source, &block, &bad).await;
        assert_eq!(reported(&mut h), NOBODY, "forgiven once: {bad}");
        h.node.punish_for_the_block(source, &block, &bad).await;
        assert_eq!(reported(&mut h), [source.peer], "{bad}");
        h.node
            .punish_for_the_candidate(added, &candidate, &block, &bad)
            .await;
        assert_eq!(reported(&mut h), [source.peer], "{bad}");
    }

    // The number is in the header, which a relay has checked.
    let number = LedgerError::UnexpectedBlockNo {
        expected: 1,
        actual: 2,
    };
    let fresh = BlockSource::from(peer(4002));
    h.node.punish_for_the_block(fresh, &block, &number).await;
    assert_eq!(reported(&mut h), [fresh.peer]);
}
