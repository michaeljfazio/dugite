//! What a header waits for ([`super::header_wait`]): the forecast range of our own
//! chain, and the time of its slot by the node's own genesis and era history.

use std::future::{pending, Future};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use dugite_ledger::state::header_state::HeaderTip;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_storage::{ChainDB, SharedChainDb};
use tokio_util::sync::CancellationToken;

use super::connection_lifecycle::PendingHeader;
use super::era_tag_tests::{Harness, EPOCH_LENGTH};
use super::header_check_tests::{eventually, node, read, wins, CONWAY, K};
use super::header_shadow::{Finding, HeaderShadow, LeftOut, PeerShadow};
use super::header_shadow_tests::{
    at, byron, chain, header_of, send, send_wire, session, sibling, tagged,
};
use super::header_wait::{wait_for_header, Gate, Tips, OWN_CHAIN_STALL};
use super::vrf_output_tests::{conway_wire_header, signed_block};
use crate::metrics::NodeMetrics;

/// `3k/f` for the harness genesis, f = 1/2.
const WINDOW: u64 = 6 * K;

const READY: Gate = Gate::Ready {
    due: Some(Era::Conway),
};

/// The wait for a header at `slot` that arrives now. Every slot of these tests has
/// long begun.
async fn wait(peer: &mut PeerShadow, slot: u64, cancel: &CancellationToken) -> Gate {
    let addr = "127.0.0.1:1".parse().unwrap();
    wait_for_header(
        peer,
        addr,
        SlotNo(slot),
        Utc::now(),
        Utc::now,
        None,
        cancel,
        pending(),
    )
    .await
}

/// Whether `wait` is over. One that has nothing to wait for is over at once.
async fn over<F: Future + Unpin>(wait: &mut F) -> Option<F::Output> {
    tokio::time::timeout(Duration::from_millis(300), wait)
        .await
        .ok()
}

/// A header past the forecast range waits, however often our chain moves, until it
/// has moved far enough.
#[tokio::test(flavor = "multi_thread")]
async fn a_header_past_the_forecast_range_waits_for_our_chain() {
    let (mut h, tip, _) = node().await;
    let blocks = chain(&h, tip, 2, 12).await;
    let far = tip.0 + 1 + WINDOW + 8;
    let mut peer = session(&h, &at(tip));
    for (_, header) in &blocks {
        send(&mut peer, header).await;
    }
    let cancel = CancellationToken::new();
    let mut waiting = Box::pin(wait(&mut peer, far, &cancel));
    assert_eq!(over(&mut waiting).await, None);
    for (waited, (block, header)) in blocks.iter().enumerate() {
        h.deliver(block).await;
        let ours = header_of(header);
        assert_eq!(
            h.ledger_tip_point().await,
            at((ours.slot.0, ours.header_hash)),
            "control: the block applies"
        );
        if far < ours.slot.0 + 1 + WINDOW {
            assert_eq!(over(&mut waiting).await, Some(READY));
            assert!(waited > 0, "control: it waited over a change of our chain");
            return;
        }
        assert_eq!(over(&mut waiting).await, None, "our tip is {}", ours.slot.0);
    }
    panic!("our chain never got there");
}

/// A header that has waited is judged by our chain as the wait found it, also when that
/// has changed since: `checkTime` hands its ledger view to `checkValid`
/// (`ChainSync/Client.hs`). Otherwise a header that is no longer in range would have to
/// be left out after its wait.
#[tokio::test(flavor = "multi_thread")]
async fn a_header_is_judged_by_the_chain_that_its_wait_found() {
    let (mut h, tip, _) = node().await;
    let blocks = chain(&h, tip, 2, 5).await;
    let mut waited = session(&h, &at(tip));
    let mut other = session(&h, &at(tip));
    for (_, header) in &blocks {
        for peer in [&mut waited, &mut other] {
            assert_eq!(send(peer, header).await, Finding::Passed, "control");
        }
    }
    let before = restarted_ledger(&h).await;
    for (block, _) in &blocks {
        h.deliver(block).await;
    }
    let last = header_of(&blocks[4].1);
    let last = (last.slot.0, last.header_hash);
    assert_eq!(h.ledger_tip_point().await, at(last), "control: applied");

    // In range of our tip, and past the range of the tip we had before.
    let from = (last.0 + 1).max(tip.0 + 1 + WINDOW);
    let (next, block) = won_block(&h, CONWAY, from, 7, last.1).await;
    assert!(next.0 < last.0 + 1 + WINDOW, "control");
    let header = conway_wire_header(&block);
    let cancel = CancellationToken::new();
    assert_eq!(wait(&mut waited, next.0, &cancel).await, READY);

    // Our chain goes back between the wait and the check.
    h.node.header_shadow.publish(&before);
    assert_eq!(send(&mut waited, &header).await, Finding::Passed);
    let found = send(&mut other, &header).await;
    assert_eq!(found, Finding::LeftOut(LeftOut::Wait), "control");
    // One header only is judged by it.
    waited.anchor(&at(last));
    let found = send(&mut waited, &header).await;
    assert_ne!(found, Finding::Passed);
}

/// The first slot past the range waits and the one before does not
/// (`forecastFor`: `for < maxFor`), and the wait ends on a cancel or when the
/// connection closes.
#[tokio::test(flavor = "multi_thread")]
async fn the_wait_ends_on_a_cancel_and_on_a_closed_connection() {
    let (h, tip, _) = node().await;
    let mut peer = session(&h, &at(tip));
    send(&mut peer, &chain(&h, tip, 2, 1).await[0].1).await;
    let end = tip.0 + 1 + WINDOW;
    let cancel = CancellationToken::new();
    assert_eq!(wait(&mut peer, end - 1, &cancel).await, READY);

    let mut waiting = Box::pin(wait(&mut peer, end, &cancel));
    assert_eq!(over(&mut waiting).await, None);
    cancel.cancel();
    assert_eq!(over(&mut waiting).await, Some(Gate::Cancelled));
    drop(waiting);

    // The channel of a connection, with a message the peer sent before it closed.
    let (egress_tx, egress_rx) = tokio::sync::mpsc::channel(1);
    let (ingress_tx, ingress_rx) = tokio::sync::mpsc::channel(1);
    let mut channel = dugite_network::MuxChannel::new(
        2,
        dugite_network::mux::Direction::InitiatorDir,
        egress_tx,
        ingress_rx,
        1024,
        Arc::default(),
    );
    ingress_tx.send(vec![0x80].into()).await.unwrap();
    {
        let cancel = CancellationToken::new();
        let mut waiting = Box::pin(wait_for_header(
            &mut peer,
            "127.0.0.1:1".parse().unwrap(),
            SlotNo(end),
            Utc::now(),
            Utc::now,
            None,
            &cancel,
            channel.closed(),
        ));
        assert_eq!(over(&mut waiting).await, None);
        drop(egress_rx);
        assert_eq!(over(&mut waiting).await, Some(Gate::Closed));
    }
    assert_eq!(channel.recv().await.unwrap(), [0x80], "nothing was read");
}

/// `CandidateTooSparse`: a peer that has nothing for a whole forecast range after a
/// chain that is not better than ours. One that is better waits, until ours has
/// overtaken it.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_with_nothing_better_does_not_wait() {
    let (mut h, tip, _) = node().await;
    let ours = chain(&h, tip, 2, 2).await;
    let end = tip.0 + 1 + WINDOW;
    let cancel = CancellationToken::new();
    // The peer is at our own tip.
    let mut same = session(&h, &at(tip));
    assert_eq!(wait(&mut same, end, &cancel).await, Gate::TooSparse);

    let mut fork = session(&h, &at(tip));
    send(&mut fork, &sibling(&ours[0].1, 1)).await;
    let mut waiting = Box::pin(wait(&mut fork, end, &cancel));
    assert_eq!(over(&mut waiting).await, None, "one block more than ours");
    h.deliver(&ours[0].0).await;
    assert_eq!(over(&mut waiting).await, None, "as many as ours");
    h.deliver(&ours[1].0).await;
    assert_eq!(over(&mut waiting).await, Some(Gate::TooSparse));
}

/// Two different chains of one length: `preferCandidate` decides, with our tip first.
/// Within five slots the lower VRF output is the better one, further apart neither is
/// (`RestrictedVRFTiebreaker 5`). A peer that is no better than ours does not wait.
#[tokio::test(flavor = "multi_thread")]
async fn a_tie_is_decided_as_in_chain_selection() {
    // Which of the blocks 2 on our first one is ours, and which the peer's.
    for (ours, theirs) in [
        ("early", "near"),
        ("near", "early"),
        ("early", "far"),
        ("far", "early"),
    ] {
        let (mut h, tip, _) = node().await;
        let (early, _) = won_block(&h, CONWAY, tip.0 + 1, 2, tip.1).await;
        let from = |name| match name {
            "early" => early.0,
            "near" => early.0 + 1,
            _ => early.0 + 6,
        };
        let (our_point, our_block) = won_block(&h, CONWAY, from(ours), 2, tip.1).await;
        let (their_point, their_block) = won_block(&h, CONWAY, from(theirs), 2, tip.1).await;
        let apart = our_point.0.abs_diff(their_point.0);
        let near = ours == "near" || theirs == "near";
        assert!(
            if near {
                (1..=5).contains(&apart)
            } else {
                apart > 5
            },
            "control: {apart}"
        );
        h.deliver(&our_block).await;
        assert_eq!(
            h.ledger_tip_point().await,
            at(our_point),
            "control: it applies"
        );
        let [our_header, their_header] = [&our_block, &their_block].map(|b| conway_wire_header(b));
        let output = |wrapped| header_of(wrapped).vrf_result.output;
        let better = near && output(&their_header) < output(&our_header);

        let addr = "127.0.0.1:1".parse().unwrap();
        let tips = Tips {
            chain_db: h.node.chain_db.clone(),
            candidates: Arc::default(),
        };
        let mut peer = session(&h, &at(tip));
        send(&mut peer, &their_header).await;
        // First without the peer's header: nothing decides, so it waits.
        for (known, waits) in [(false, true), (true, better)] {
            if known {
                let header = PendingHeader {
                    slot: their_point.0,
                    hash: *their_point.1.as_bytes(),
                    header_cbor: their_header.clone(),
                    body_size: None,
                    prev_hash: None,
                    block_no: None,
                    is_ebb: false,
                };
                let mut candidates = tips.candidates.write().await;
                candidates.entry(addr).or_default().pending_headers = vec![header];
            }
            let cancel = CancellationToken::new();
            let slot = SlotNo(tip.0 + 1 + WINDOW);
            let mut waiting = Box::pin(wait_for_header(
                &mut peer,
                addr,
                slot,
                Utc::now(),
                Utc::now,
                Some(&tips),
                &cancel,
                pending(),
            ));
            let expected = (!waits).then_some(Gate::TooSparse);
            assert_eq!(
                over(&mut waiting).await,
                expected,
                "{ours}, {theirs}, {known}"
            );
        }
    }
}

/// How the wait of `addr`'s session at `slot` ends, with the headers of both tips at
/// hand: the peer's last one, `wrapped`, is still to be fetched.
async fn gate_with_tips(
    h: &Harness,
    mut peer: PeerShadow,
    last: (u64, Hash32),
    wrapped: &[u8],
    slot: u64,
) -> Option<Gate> {
    let addr = "127.0.0.1:1".parse().unwrap();
    let tips = Tips {
        chain_db: h.node.chain_db.clone(),
        candidates: Arc::default(),
    };
    let header = PendingHeader {
        slot: last.0,
        hash: *last.1.as_bytes(),
        header_cbor: wrapped.to_vec(),
        body_size: None,
        prev_hash: None,
        block_no: None,
        is_ebb: false,
    };
    tips.candidates
        .write()
        .await
        .entry(addr)
        .or_default()
        .pending_headers = vec![header];
    let cancel = CancellationToken::new();
    let mut waiting = Box::pin(wait_for_header(
        &mut peer,
        addr,
        SlotNo(slot),
        Utc::now(),
        Utc::now,
        Some(&tips),
        &cancel,
        pending(),
    ));
    over(&mut waiting).await
}

/// Two blocks of one pool in one slot have one VRF output: the higher issue number of
/// the operational certificate is the better one, and an equal one is not
/// (`issueNoArmed`, `Praos/Common.hs` `comparePraos`).
#[tokio::test(flavor = "multi_thread")]
async fn a_tie_in_one_slot_goes_by_the_issue_number() {
    let (mut h, tip, _) = node().await;
    let ((slot, hash), ours) = won_block(&h, CONWAY, tip.0 + 1, 2, tip.1).await;
    h.deliver(&ours).await;
    assert_eq!(h.ledger_tip_point().await, at((slot, hash)), "control");
    let ours = conway_wire_header(&ours);
    let higher = signed_block(&h, CONWAY, slot, 2, tip.1, |hd| {
        hd.operational_cert.sequence_number += 1;
    })
    .await;
    for (theirs, expected) in [
        (conway_wire_header(&higher), None),
        (sibling(&ours, 1), Some(Gate::TooSparse)),
    ] {
        let header = header_of(&theirs);
        assert_ne!(header.header_hash, hash, "control: another block");
        assert_eq!(
            header.vrf_result.output,
            header_of(&ours).vrf_result.output,
            "control: the VRF does not decide"
        );
        let mut peer = session(&h, &at(tip));
        send(&mut peer, &theirs).await;
        let last = (slot, header.header_hash);
        let end = tip.0 + 1 + WINDOW;
        let number = header.operational_cert.sequence_number;
        assert_eq!(
            gate_with_tips(&h, peer, last, &theirs, end).await,
            expected,
            "issue number {number}"
        );
    }
}

/// Byron: of two blocks with one number the boundary block is the better one
/// (`PBftTiebreakerView`), and two main blocks are equally good.
#[tokio::test(flavor = "multi_thread")]
async fn a_tie_of_byron_tips_goes_to_the_boundary_block() {
    let mut h = super::block_no_tests::preprod_harness().await;
    h.node.publish_view_now().await;
    let raw = super::block_no_tests::preprod_byron_era();
    for cbor in &raw[..3] {
        h.deliver(cbor).await;
    }
    let [parent, ours] = [1, 2].map(|i: usize| h.decode(&raw[i]).expect("decodes").header);
    let own = at((ours.slot.0, ours.header_hash));
    assert_eq!(h.ledger_tip_point().await, own, "control: applied");

    let ebb = super::era_tag_tests::byron_ebb(&parent.header_hash, 1, ours.block_number.0);
    let main = &raw[2];
    for (is_main, block, expected) in [(0, &ebb, None), (1, main, Some(Gate::TooSparse))] {
        // ChainSync: `[0, [[is_main, size], #6.24(header)]]`.
        let mut d = minicbor::Decoder::new(block);
        d.array().unwrap();
        d.u8().unwrap();
        d.array().unwrap();
        let start = d.position();
        d.skip().unwrap();
        let mut wire = minicbor::Encoder::new(Vec::new());
        wire.array(2).unwrap().u8(0).unwrap();
        wire.array(2).unwrap();
        wire.array(2).unwrap().u8(is_main).unwrap().u32(0).unwrap();
        wire.tag(minicbor::data::Tag::new(24)).unwrap();
        wire.bytes(&block[start..d.position()]).unwrap();
        let wire = wire.into_writer();

        // Another block than ours, near enough to be followed.
        let last = (parent.slot.0 + 1, Hash32::from_bytes([7; 32]));
        let mut peer = session(&h, &at((parent.slot.0, parent.header_hash)));
        let tip = HeaderTip {
            slot: SlotNo(last.0),
            hash: last.1,
            block_no: ours.block_number,
        };
        send_wire(&mut peer, &byron(tip, parent.header_hash)).await;
        // Byron's range is 2k slots from the last block both chains have.
        let end = parent.slot.0 + 1 + 2 * 2160;
        assert_eq!(
            gate_with_tips(&h, peer, last, &wire, end).await,
            expected,
            "main block: {is_main}"
        );
    }
}

/// Our chain is the one the ledger has applied. The selected one can be ahead of it:
/// a peer between the two is ahead of the ledger that its header waits for, so it is
/// not cut.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_ahead_of_the_ledger_but_not_of_the_selected_chain_waits() {
    let (h, tip, _) = node().await;
    let blocks = chain(&h, tip, 2, 3).await;
    let handle = h.node.chain_sel_handle.clone().expect("chain selection");
    let mut selected = at(tip);
    for (cbor, _) in &blocks {
        let block = h.decode(cbor).expect("decodes");
        handle
            .submit_block_with_view(
                *block.hash(),
                block.slot(),
                block.block_number(),
                *block.prev_hash(),
                cbor.clone(),
                dugite_consensus::SelectView::of_block(&block),
            )
            .await
            .expect("an answer");
        selected = at((block.slot().0, *block.hash()));
    }
    assert_eq!(h.chain_db_tip_point().await, selected, "control: selected");
    assert_eq!(h.ledger_tip_point().await, at(tip), "control: not applied");

    let mut peer = session(&h, &at(tip));
    for (_, header) in &blocks[..2] {
        send(&mut peer, header).await;
    }
    let last = header_of(&blocks[1].1);
    let gate = gate_with_tips(
        &h,
        peer,
        (last.slot.0, last.header_hash),
        &blocks[1].1,
        tip.0 + 1 + WINDOW,
    )
    .await;
    assert_eq!(gate, None);
}

fn onset(h: &Harness, slot: u64) -> DateTime<Utc> {
    let start = &h.node.shelley_genesis.as_ref().unwrap().system_start;
    let start = DateTime::parse_from_rfc3339(start).unwrap();
    start.with_timezone(&Utc) + chrono::Duration::seconds(slot as i64)
}

/// The node's own clock data: more than 2 s early is refused, less waits for the
/// slot. The times reach further than the forecast range, to the next epoch
/// boundary, and only past that the clock does not matter.
#[tokio::test(flavor = "multi_thread")]
async fn an_early_header_is_refused_or_waits_for_its_slot() {
    let (h, tip, _) = node().await;
    let mut peer = session(&h, &at(tip));
    send(&mut peer, &chain(&h, tip, 2, 1).await[0].1).await;
    let ms = chrono::Duration::milliseconds;
    let range_end = tip.0 + 1 + WINDOW;
    let horizon = range_end.next_multiple_of(EPOCH_LENGTH);
    assert!(range_end < horizon, "control");
    let cancel = CancellationToken::new();
    // `clock`: how early it is once the wait begins.
    let mut arrive = async |slot: u64, early: i64, clock: i64| {
        let onset = onset(&h, slot);
        let mut waiting = Box::pin(wait_for_header(
            &mut peer,
            "127.0.0.1:1".parse().unwrap(),
            SlotNo(slot),
            onset - ms(early),
            || onset - ms(clock),
            None,
            &cancel,
            pending(),
        ));
        over(&mut waiting).await
    };
    let near = tip.0 + 20;
    assert_eq!(arrive(near, 2_000, 50).await, Some(READY));
    assert_eq!(
        arrive(near, 2_000, 2_000).await,
        None,
        "until the slot begins"
    );
    let refused = Some(Gate::TooEarly { by: ms(2_001) });
    assert_eq!(arrive(near, 2_001, 2_001).await, refused);
    // Past the forecast range, with a time.
    assert_eq!(arrive(range_end, 2_001, 2_001).await, refused);
    assert_eq!(arrive(range_end, 0, 0).await, None);
    assert_eq!(arrive(horizon - 1, 2_001, 2_001).await, refused);
    // No time yet.
    assert_eq!(arrive(horizon, 3_600_000, 3_600_000).await, None);
}

/// Without a state of ours there is nothing to judge by. The peer is not at fault:
/// the session ends once our own chain has stood still for long enough, and any
/// change starts that time again.
#[tokio::test(start_paused = true)]
async fn a_wait_for_our_own_state_ends_when_our_chain_stands_still() {
    let shadow = Arc::new(HeaderShadow::new(Arc::new(NodeMetrics::new())));
    let consensus = dugite_consensus::praos::OuroborosPraos::new(10);
    let addr = "127.0.0.1:1".parse().unwrap();
    let mut peer = PeerShadow::new(shadow.clone(), &consensus, addr);
    peer.anchor(&at((1, Hash32::ZERO)));
    let cancel = CancellationToken::new();
    let start = tokio::time::Instant::now();
    let changed = OWN_CHAIN_STALL - Duration::from_secs(1);
    let (gate, ()) = tokio::join!(wait(&mut peer, 5, &cancel), async {
        tokio::time::sleep(changed).await;
        shadow.touch();
    });
    assert_eq!(
        (gate, start.elapsed()),
        (Gate::Stalled, changed + OWN_CHAIN_STALL)
    );
}

/// The wait for the forecast range has no limit, as in Haskell: a peer that is ahead
/// of us stays, however long our own chain takes.
#[tokio::test(start_paused = true)]
async fn the_wait_for_the_forecast_range_has_no_limit() {
    let h = Harness::new_with(CONWAY.1, K, dugite_storage::StorageConfig::default()).await;
    h.node
        .header_shadow
        .publish(&*h.node.ledger_state.read().await);
    let mut peer = session(&h, &Point::Origin);
    send(&mut peer, &chain(&h, (0, Hash32::ZERO), 1, 1).await[0].1).await;
    let cancel = CancellationToken::new();
    let long = 10 * OWN_CHAIN_STALL;
    let end = tokio::time::timeout(long, wait(&mut peer, WINDOW, &cancel)).await;
    assert!(end.is_err(), "{end:?}");
}

/// The first block the pool may make from slot `from` on: its slot and hash, and its
/// bytes.
async fn won_block(
    h: &Harness,
    kind: (Era, u64, u8),
    from: u64,
    number: u64,
    prev: Hash32,
) -> ((u64, Hash32), Vec<u8>) {
    for slot in from.. {
        let mut won = false;
        let cbor = signed_block(h, kind, slot, number, prev, |hd| won = wins(hd)).await;
        if won {
            let hash = *h.decode(&cbor).expect("decodes").hash();
            return ((slot, hash), cbor);
        }
    }
    unreachable!()
}

/// How the wait for the next header of `peer` at `slot` ends, `None` when it goes on.
async fn gate(mut peer: PeerShadow, slot: u64) -> Option<Gate> {
    let cancel = CancellationToken::new();
    let mut waiting = Box::pin(wait(&mut peer, slot, &cancel));
    over(&mut waiting).await
}

fn due(era: Era) -> Option<Gate> {
    Some(Gate::Ready { due: Some(era) })
}

/// `h`'s ledger as a node has it that starts from its snapshot.
pub(super) async fn restarted_ledger(h: &Harness) -> dugite_ledger::LedgerState {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger");
    let ls = h.node.ledger_state.read().await;
    ls.save_snapshot(&path).unwrap();
    let mut loaded = dugite_ledger::LedgerState::load_snapshot(&path).unwrap();
    // A snapshot does not carry k. The node sets it after every load.
    loaded.apply_genesis_config(ls.genesis_config.as_ref().expect("the node applied one"));
    assert_eq!(loaded.security_param, ls.security_param);
    loaded
}

/// A session at our tip on a node that starts from a snapshot of `h`'s ledger, and so
/// has no block and no view from before it.
async fn after_an_import(h: &Harness, tip: (u64, Hash32)) -> PeerShadow {
    let loaded = restarted_ledger(h).await;
    let shadow = HeaderShadow::new(Arc::new(NodeMetrics::new()));
    shadow.publish(&loaded);
    let addr = "127.0.0.1:1".parse().unwrap();
    let mut peer = PeerShadow::new(Arc::new(shadow), &h.node.consensus, addr);
    peer.anchor(&at(tip));
    peer
}

/// k of the hard fork tests: the forecast range is 3k/f = 24 slots, the voting
/// deadline is slot 100 - 2 * 24 = 52 of an epoch.
const FORK_K: u64 = 4;
/// Where the blocks of the epoch before the fork are: k of them from the deadline to
/// the first slot whose range reaches the next epoch, and two more.
const BEFORE_THE_FORK: [u64; 8] = [20, 40, 52, 60, 68, 76, 84, 92];

/// `TransitionKnown` from Babbage to Conway by a voted protocol version: which tag is
/// expected in the last epoch before the fork, with the vote settled and not enacted;
/// of the first header after it; of a peer that is far ahead of our ledger, on both
/// sides; and on a node that starts in the epoch of the fork.
#[tokio::test(flavor = "multi_thread")]
async fn the_era_due_on_both_sides_of_a_voted_hard_fork() {
    const BABBAGE: (Era, u64, u8) = (Era::Babbage, 8, 6);
    const CONWAY: (Era, u64, u8) = (Era::Conway, 9, 7);
    let mut h = Harness::new_with(8, FORK_K, dugite_storage::StorageConfig::default()).await;
    h.node.consensus.set_strict_verification(true);
    let start = h.bootstrap(Era::Babbage, 8).await;
    h.vote_hard_fork(9).await;
    let m = h.node.metrics.clone();
    let mut chain = vec![(start, Vec::new())];
    for (number, from) in (2..).zip(BEFORE_THE_FORK) {
        let parent = chain.last().unwrap().0;
        let from = from.max(parent.0 + 1);
        chain.push(won_block(&h, BABBAGE, from, number, parent.1).await);
    }
    let (tip, parent) = (chain[8].0, chain[7].0);
    assert!(tip.0 < EPOCH_LENGTH - 1, "control: one epoch");
    let blocks = &chain[1..];

    // The peer has the whole epoch, our ledger only its first block. Each header is
    // judged once our chain is near enough, the last question is the next epoch's.
    let mut ahead = session(&h, &at(start));
    let mut ours = blocks.iter();
    let slots = blocks.iter().map(|(p, _)| p.0).chain([EPOCH_LENGTH]);
    let headers = blocks
        .iter()
        .map(|(_, cbor)| tagged(&conway_wire_header(cbor), 5));
    for (slot, header) in slots.zip(headers.map(Some).chain([None])) {
        let cancel = CancellationToken::new();
        let mut waiting = Box::pin(wait(&mut ahead, slot, &cancel));
        let gate = loop {
            let end = over(&mut waiting).await;
            if end.is_some() {
                break end;
            }
            let (_, block) = ours.next().expect("our whole chain is not enough");
            h.deliver(block).await;
        };
        drop(waiting);
        match header {
            Some(header) => {
                assert_eq!(gate, due(Era::Babbage), "slot {slot}");
                send(&mut ahead, &header).await;
            }
            None => assert_eq!(gate, due(Era::Conway), "the first slot after the fork"),
        }
    }
    let behind = ours.len();
    assert_eq!(
        behind, 2,
        "control: the k-th block after the deadline was enough"
    );
    for (_, block) in ours {
        h.deliver(block).await;
    }
    assert_eq!(h.ledger_tip_point().await, at(tip), "control: all apply");
    let judged = |accepted: u64, refused: u64| {
        assert_eq!(read(&m.header_check_accepted_total), accepted);
        assert_eq!(read(&m.header_check_refused_total), refused);
    };
    judged(8, 0);

    // The last epoch, with the vote settled.
    let last = EPOCH_LENGTH - 1;
    assert_eq!(gate(session(&h, &at(tip)), last).await, due(Era::Babbage));
    let early = conway_wire_header(&chain[8].1);
    send(&mut session(&h, &at(parent)), &early).await;
    judged(8, 1);

    // The first header after it, before our ledger is there.
    let (first, block) = won_block(&h, CONWAY, EPOCH_LENGTH, 10, tip.1).await;
    assert_eq!(gate(session(&h, &at(tip)), first.0).await, due(Era::Conway));
    let header = conway_wire_header(&block);
    send(&mut session(&h, &at(tip)), &tagged(&header, 5)).await;
    judged(8, 2);
    let mut peer = session(&h, &at(tip));
    send(&mut peer, &header).await;
    judged(9, 2);

    // Our ledger is in the new era, the other peer's chain leaves ours before it.
    h.deliver(&block).await;
    assert_eq!(h.ledger_era().await, Era::Conway);
    let next = first.0 + 1;
    for (from, slot, era) in [
        (first, next, Era::Conway),
        (tip, first.0, Era::Conway),
        (tip, last, Era::Babbage),
    ] {
        let end = gate(session(&h, &at(from)), slot).await;
        assert_eq!(end, due(era), "slot {slot} after slot {}", from.0);
    }
    let imported = after_an_import(&h, first).await;
    assert_eq!(gate(imported, next).await, due(Era::Conway), "an import");
}

/// `TransitionImpossible` for the tag: a voted version that stays in the same era
/// changes the parameters of the next epoch and not the tag, on both sides and on a
/// node that starts in the epoch of the fork.
#[tokio::test(flavor = "multi_thread")]
async fn a_hard_fork_within_an_era_does_not_change_the_era_due() {
    const AFTER: (Era, u64, u8) = (Era::Conway, 11, 7);
    let mut h = Harness::new_with(10, FORK_K, dugite_storage::StorageConfig::default()).await;
    h.node.consensus.set_strict_verification(true);
    let mut tip = h.bootstrap(Era::Conway, 10).await;
    let m = h.node.metrics.clone();
    // Each block is within the forecast range of the one before it.
    let first_epoch = [20, 40, 60, 80, EPOCH_LENGTH];
    let fork = 2 * EPOCH_LENGTH;
    let rest = BEFORE_THE_FORK.map(|slot| EPOCH_LENGTH + slot);
    for (number, from) in (2..).zip(first_epoch.into_iter().chain(rest)) {
        let from = from.max(tip.0 + 1);
        let (next, block) = won_block(&h, CONWAY, from, number, tip.1).await;
        h.deliver(&block).await;
        assert_eq!(h.ledger_tip_point().await, at(next), "control: it applies");
        tip = next;
        if from == EPOCH_LENGTH {
            super::forge_era_tests::enact_at_the_next_boundary(
                &h,
                dugite_primitives::transaction::GovAction::HardForkInitiation {
                    prev_action_id: None,
                    protocol_version: (11, 0),
                },
                |next| next.protocol_version_major = 11,
            )
            .await;
        }
    }
    {
        let ls = h.node.ledger_state.read().await;
        assert_eq!(ls.next_epoch_protocol_major(), 11, "control: settled");
        assert_eq!(ls.epochs.protocol_params.protocol_version_major, 10);
    }
    for slot in [fork - 1, fork] {
        assert_eq!(gate(session(&h, &at(tip)), slot).await, due(Era::Conway));
    }
    let (first, block) = won_block(&h, AFTER, fork, 15, tip.1).await;
    let mut peer = session(&h, &at(tip));
    send(&mut peer, &conway_wire_header(&block)).await;
    assert_eq!(read(&m.header_check_accepted_total), 1);
    assert_eq!(read(&m.header_check_refused_total), 0);

    h.deliver(&block).await;
    assert_eq!(h.ledger_tip_point().await, at(first), "control: it applies");
    {
        let ls = h.node.ledger_state.read().await;
        assert_eq!(ls.epochs.protocol_params.protocol_version_major, 11);
    }
    let next = first.0 + 1;
    assert_eq!(gate(session(&h, &at(first)), next).await, due(Era::Conway));
    let imported = after_an_import(&h, first).await;
    assert_eq!(gate(imported, next).await, due(Era::Conway), "an import");
}

/// The header that wakes up when our ledger enters a new era reads the era history
/// with that era in it: the history is written before the ledger is published.
#[tokio::test(flavor = "multi_thread")]
async fn the_era_history_is_written_before_the_ledger_is_published() {
    // The first block of the next epoch is within 3k/f = 102 slots of our tip.
    let mut h = Harness::new_with(8, 17, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Babbage, 8).await;
    h.schedule_hard_fork(9).await;
    let mut peer = session(&h, &at(tip));
    let mut ours = || match peer.standing(SlotNo(tip.0 + 1)) {
        Ok(standing) => standing.ours.map(|t| t.hash),
        Err(_) => None,
    };
    let (_, block) = won_block(&h, (Era::Conway, 9, 7), EPOCH_LENGTH, 2, tip.1).await;
    let history = h.node.era_history.clone();
    let reader = history.clone().read_owned().await;
    let (block, published) = tokio::join!(h.deliver(&block), async {
        // A queued writer keeps new readers out.
        eventually("the new era is written", || history.try_read().is_err()).await;
        let published = ours();
        drop(reader);
        published
    });
    assert_eq!(published, Some(tip.1), "not yet published");
    assert_eq!(ours(), Some(*block.hash()), "control: it is now");
    assert_eq!(history.read().await.current_era(), Era::Conway);
}

/// A node that starts inside the voting window has the count in its snapshot, and the
/// era of the next epoch is that of `shelleyAfterVoting >= k`, as if it had never
/// stopped. If the ledger came without a count, the node counts in the store, and a
/// store that cannot tell makes the header wait.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_does_not_lose_the_blocks_after_the_voting_deadline() {
    // The window is 3k/f = 24 slots, and the deadline 100 - 2 * 24 = 52.
    const K: u64 = 4;
    for (targets, due) in [
        (&[20, 40, 52, 64, 76][..], Era::Babbage),
        (&[20, 40, 52, 60, 68, 76][..], Era::Conway),
    ] {
        let mut h = Harness::new_with(8, K, dugite_storage::StorageConfig::default()).await;
        let mut tip = h.bootstrap(Era::Babbage, 8).await;
        assert!(tip.0 < 20, "control");
        h.vote_hard_fork(9).await;
        for (number, target) in (2..).zip(targets) {
            tip = extend(&mut h, tip, number, *target).await;
        }
        assert!((76..EPOCH_LENGTH).contains(&tip.0), "control");
        due_after_a_restart(&h, tip, EPOCH_LENGTH, due).await;
    }
}

/// Apply the first Babbage block that the pool wins at or after `target`.
async fn extend(h: &mut Harness, tip: (u64, Hash32), number: u64, target: u64) -> (u64, Hash32) {
    let from = target.max(tip.0 + 1);
    let (tip, cbor) = won_block(h, (Era::Babbage, 8, 6), from, number, tip.1).await;
    h.deliver(&cbor).await;
    assert_eq!(h.ledger_tip_point().await, at(tip), "control: it applies");
    tip
}

/// A header at `slot`, in the epoch after that of our `tip`, is due in the era `due`,
/// for a node that never stopped, for one that starts again at `tip`, and for one that
/// starts without the count and has its store. Without the store, or with a part of it,
/// the header waits.
async fn due_after_a_restart(h: &Harness, tip: (u64, Hash32), slot: u64, due: Era) {
    let ready = self::due(due);
    assert_eq!(
        gate(session(h, &at(tip)), slot).await,
        ready,
        "never stopped"
    );

    let new = || HeaderShadow::new(Arc::new(NodeMetrics::new()));
    let from = |loaded: &dugite_ledger::LedgerState, shadow: HeaderShadow| {
        shadow.publish(loaded);
        let addr = "127.0.0.1:1".parse().unwrap();
        let mut peer = PeerShadow::new(Arc::new(shadow), &h.node.consensus, addr);
        peer.anchor(&at(tip));
        peer
    };
    let loaded = restarted_ledger(h).await;
    let start = loaded.header_history().current().mark().after_voting;
    assert_eq!(start.uncounted, None, "the snapshot has the count");
    assert_eq!(
        gate(from(&loaded, new()), slot).await,
        ready,
        "started again"
    );

    let mut loaded = restarted_ledger(h).await;
    loaded.blocks_after_voting = None;
    let start = loaded.header_history().current().mark().after_voting;
    assert_eq!(start.blocks, 0, "control: the history starts again");
    assert_eq!(start.uncounted.map(|t| t.hash), Some(tip.1));
    let restarted = |shadow| from(&loaded, shadow);
    let stored = new().with_chain_db(h.node.chain_db.clone());
    assert_eq!(gate(restarted(stored), slot).await, ready, "from the store");
    assert_eq!(
        gate(restarted(new()), slot).await,
        None,
        "nothing to count in"
    );

    // One that has our tip only, as after an import, cannot tell how many came before.
    let dir = tempfile::tempdir().unwrap();
    let mut db = ChainDB::open(dir.path()).unwrap();
    let cbor = h.node.chain_db.read().await.get_block(&tip.1).unwrap();
    let cbor = cbor.expect("our tip is stored");
    let block = h.decode(&cbor).unwrap();
    let (at_slot, number, prev) = (block.slot(), block.block_number(), *block.prev_hash());
    db.add_block(tip.1, at_slot, number, prev, cbor).unwrap();
    let cut = new().with_chain_db(Arc::new(SharedChainDb::new(db)));
    assert_eq!(
        gate(restarted(cut), slot).await,
        None,
        "a part of the count"
    );
}

/// In an epoch shorter than two stability windows every block comes after the voting
/// deadline, which is in the epoch before. The blocks there do not count: the count
/// starts again with each epoch (`Shelley/Ledger/Ledger.hs` L554-559).
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_in_a_short_epoch_counts_the_blocks_of_that_epoch_only() {
    // The window is 3k/f = 60 slots, and the deadline of epoch 1 is 200 - 120 = 80.
    const K: u64 = 10;
    let mut h = Harness::new_with(8, K, dugite_storage::StorageConfig::default()).await;
    let mut tip = h.bootstrap(Era::Babbage, 8).await;
    assert!(tip.0 < 80, "control");
    let mut number = 1;
    let mut before = 0;
    while tip.0 < EPOCH_LENGTH {
        number += 1;
        let target = if number == 2 { 50 } else { 80 };
        tip = extend(&mut h, tip, number, target).await;
        before += u64::from((80..EPOCH_LENGTH).contains(&tip.0));
    }
    // The update is proposed in epoch 1, for epoch 2.
    h.vote_hard_fork(9).await;
    let mut inside = 1;
    for target in [120, 140, 160] {
        number += 1;
        tip = extend(&mut h, tip, number, target).await;
        inside += 1;
    }
    assert!((160..2 * EPOCH_LENGTH).contains(&tip.0), "control");
    assert!(inside < K && K <= before + inside, "control: {before}");
    due_after_a_restart(&h, tip, 2 * EPOCH_LENGTH, Era::Babbage).await;
}

/// A ledger without the count of blocks after the voting deadline, an update that
/// names the next version, and a store that has our tip only: the header of the
/// next epoch waits, and the wait ends as our own failure once our chain has stood
/// still for [`OWN_CHAIN_STALL`]. The peer sees its session end and is not blamed;
/// its header is never judged, so it is neither refused nor let in.
///
/// cardano-node cannot be there: `shelleyAfterVoting` is a field of its ledger state
/// (`Shelley/Ledger/Ledger.hs`, `ShelleyTransitionInfo`), so it always has the count.
///
/// The state is built on a runtime of its own, because the wait runs on a paused
/// clock.
#[test]
fn a_count_that_the_store_cannot_give_ends_the_wait_without_blame() {
    const K: u64 = 4;
    let built = std::thread::spawn(|| {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let mut h = Harness::new_with(8, K, dugite_storage::StorageConfig::default()).await;
            let mut tip = h.bootstrap(Era::Babbage, 8).await;
            h.vote_hard_fork(9).await;
            // Three blocks after the deadline at slot 52: fewer than k.
            for (number, target) in (2..).zip([20, 40, 52, 64, 76]) {
                tip = extend(&mut h, tip, number, target).await;
            }
            let mut loaded = restarted_ledger(&h).await;
            loaded.blocks_after_voting = None;
            let cbor = h.node.chain_db.read().await.get_block(&tip.1).unwrap();
            let cbor = cbor.expect("our tip is stored");
            let block = h.decode(&cbor).unwrap();
            let link = (block.slot(), block.block_number(), *block.prev_hash());
            (loaded, h.node.consensus.clone(), tip, link, cbor)
        })
    });
    let (loaded, consensus, tip, (slot, number, prev), cbor) = built.join().unwrap();

    let paused = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    paused.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let mut db = ChainDB::open(dir.path()).unwrap();
        db.add_block(tip.1, slot, number, prev, cbor).unwrap();
        let shadow = HeaderShadow::new(Arc::new(NodeMetrics::new()))
            .with_chain_db(Arc::new(SharedChainDb::new(db)));
        shadow.publish(&loaded);
        let mut peer =
            PeerShadow::new(Arc::new(shadow), &consensus, "127.0.0.1:1".parse().unwrap());
        peer.anchor(&at(tip));
        let cancel = CancellationToken::new();
        let (log, _guard) = super::header_shadow_tests::Log::start();
        let start = tokio::time::Instant::now();
        // The first header of the next epoch.
        let gate = wait(&mut peer, EPOCH_LENGTH, &cancel).await;
        assert_eq!((gate, start.elapsed()), (Gate::Stalled, OWN_CHAIN_STALL));
        // The operator is told why: a node that stands at an epoch boundary without
        // a word is the worse fault.
        let told = log.take();
        let why = "the blocks after the voting deadline cannot be counted";
        assert!(told.contains("WARN") && told.contains(why), "{told}");
        assert!(told.contains("the peer is not at fault"), "{told}");
        // A header of our own epoch is not held up by it.
        assert_eq!(
            wait(&mut peer, tip.0 + 1, &cancel).await,
            Gate::Ready {
                due: Some(Era::Babbage)
            },
            "control: only the next epoch waits"
        );
    });
}

/// The counts of blocks after a voting deadline are kept for 64 tips and then all
/// dropped, the one in use with them. The next header counts again from the store
/// and is due in the same era: a dropped count is never read as "no blocks", which
/// would leave the node in the old era at a hard fork that the chain made.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_count_of_votes_is_counted_again_from_the_store() {
    const K: u64 = 4;
    let mut h = Harness::new_with(8, K, dugite_storage::StorageConfig::default()).await;
    let mut tip = h.bootstrap(Era::Babbage, 8).await;
    h.vote_hard_fork(9).await;
    // Four blocks from the deadline at slot 52 on: k of them, the fork is settled.
    for (number, target) in (2..).zip([20, 40, 52, 60, 68, 76]) {
        tip = extend(&mut h, tip, number, target).await;
    }
    let mut loaded = restarted_ledger(&h).await;
    loaded.blocks_after_voting = None;
    let shadow =
        HeaderShadow::new(Arc::new(NodeMetrics::new())).with_chain_db(h.node.chain_db.clone());
    shadow.publish(&loaded);
    let shadow = Arc::new(shadow);
    let session = || {
        let addr = "127.0.0.1:1".parse().unwrap();
        let mut peer = PeerShadow::new(shadow.clone(), &h.node.consensus, addr);
        peer.anchor(&at(tip));
        peer
    };
    let conway = due(Era::Conway);
    assert_eq!(gate(session(), EPOCH_LENGTH).await, conway, "counted");
    // An empty store in the place of ours, and ours back.
    let spare = tempfile::tempdir().unwrap();
    let mut spare_db = ChainDB::open(spare.path()).unwrap();
    macro_rules! swap_store {
        () => {
            std::mem::swap(&mut *h.node.chain_db.write().await, &mut spare_db)
        };
    }
    swap_store!();
    assert_eq!(
        gate(session(), EPOCH_LENGTH).await,
        conway,
        "control: the count of our tip is kept, the store is not asked again"
    );
    swap_store!();

    // More counts than are kept, each for a block of its own on our tip.
    let cbor = h.node.chain_db.read().await.get_block(&tip.1).unwrap();
    let cbor = cbor.expect("our tip is stored");
    let number = h.decode(&cbor).unwrap().block_number().0 + 1;
    let number = dugite_primitives::time::BlockNo(number);
    for n in 1..=70_u8 {
        let other = HeaderTip {
            slot: SlotNo(tip.0 + 1),
            hash: Hash32::from_bytes([n; 32]),
            block_no: number,
        };
        let mut db = h.node.chain_db.write().await;
        db.add_block(other.hash, other.slot, number, tip.1, cbor.clone())
            .unwrap();
        drop(db);
        assert!(shadow.count_votes(other).await, "control: {n} is counted");
    }
    // The count of our tip went with the others: with the empty store the same shadow
    // cannot tell any more, where it could before the 70.
    swap_store!();
    assert_eq!(
        gate(session(), EPOCH_LENGTH).await,
        None,
        "the count of our tip was dropped"
    );
    swap_store!();
    assert_eq!(gate(session(), EPOCH_LENGTH).await, conway, "counted again");
}

/// A slot that is inside the forecast range of our chain, and for which our era
/// history has no time. cardano-node cannot be there: its times and its forecast
/// come from one ledger state (`checkTime`, ouroboros-consensus 5.5.0.0
/// `MiniProtocol/ChainSync/Client.hs` L1725-1781), and it disconnects with
/// `CandidateTooSparse` only when the FORECAST fails (L1840-1857, L1876). So a gap
/// in our era history is ours: the header waits, and the session ends as our own
/// failure when our chain has stood still for [`OWN_CHAIN_STALL`]. The peer here has
/// nothing better than we have, so `TooSparse` would have blamed it.
///
/// The state is built on a runtime of its own, because the wait runs on a paused
/// clock.
#[test]
fn a_slot_in_the_forecast_range_without_a_time_waits_and_blames_nobody() {
    use dugite_consensus::era_history::{EraHistory, EraParams};

    let built = std::thread::spawn(|| {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let mut h =
                Harness::new_with(CONWAY.1, K, dugite_storage::StorageConfig::default()).await;
            let tip = h.bootstrap(CONWAY.0, CONWAY.1).await;
            let (tip, block) = won_block(&h, CONWAY, tip.0.max(59) + 1, 2, tip.1).await;
            h.deliver(&block).await;
            assert_eq!(h.ledger_tip_point().await, at(tip), "control: it applies");
            let loaded = restarted_ledger(&h).await;
            let start = &h.node.shelley_genesis.as_ref().unwrap().system_start;
            let start = DateTime::parse_from_rfc3339(start).unwrap();
            (
                loaded,
                h.node.consensus.clone(),
                tip,
                start.with_timezone(&Utc),
            )
        })
    });
    let (loaded, consensus, tip, utc_time) = built.join().unwrap();
    assert!((60..EPOCH_LENGTH).contains(&tip.0), "control: {}", tip.0);
    // The next epoch begins inside the forecast range of our tip.
    let no_time = EPOCH_LENGTH;
    let range_end = tip.0 + 1 + WINDOW;
    assert!(no_time < range_end, "control");

    let paused = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    paused.block_on(async {
        // An era history whose times end with the epoch of our tip: a safe zone of one
        // slot, where the chain's is 3k/f.
        let era = |safe_zone| EraParams {
            epoch_size: EPOCH_LENGTH,
            slot_length_ms: 1_000,
            safe_zone,
            genesis_window: safe_zone,
        };
        let short = EraHistory::from_genesis(era(1), era(1), 0);
        let system_start = dugite_primitives::time::SystemStart { utc_time };
        let summary = short.summary_at_tip(Some(SlotNo(tip.0)));
        assert!(
            summary
                .slot_to_wallclock(SlotNo(no_time - 1), &system_start)
                .is_ok()
                && summary
                    .slot_to_wallclock(SlotNo(no_time), &system_start)
                    .is_err(),
            "control: the times end where the next epoch begins"
        );
        let shadow = HeaderShadow::new(Arc::new(NodeMetrics::new())).with_slot_times(Some(
            super::header_shadow::SlotTimes {
                era_history: Arc::new(tokio::sync::RwLock::new(short)),
                system_start,
            },
        ));
        shadow.publish(&loaded);
        let mut peer =
            PeerShadow::new(Arc::new(shadow), &consensus, "127.0.0.1:1".parse().unwrap());
        peer.anchor(&at(tip));
        let cancel = CancellationToken::new();

        assert_eq!(wait(&mut peer, tip.0 + 1, &cancel).await, READY, "control");
        let start = tokio::time::Instant::now();
        let gate = wait(&mut peer, no_time, &cancel).await;
        assert_eq!((gate, start.elapsed()), (Gate::Stalled, OWN_CHAIN_STALL));
        // Past the forecast range the same peer is too sparse, as in cardano-node.
        assert_eq!(
            wait(&mut peer, range_end, &cancel).await,
            Gate::TooSparse,
            "control"
        );
    });
}

/// A header check that was given no slot times, as that of a node without a Shelley
/// genesis is, judges no header by the clock: one whose slot begins in an hour is ready
/// at once. With the times of the same chain it is refused as too early. cardano-node
/// cannot run without the system start; here the node says so when it starts ("No
/// Shelley genesis is configured"), and every node that has the genesis has the times
/// (`a_header_is_early_by_the_time_the_client_gets_to_it` checks that on a built node).
#[tokio::test(flavor = "multi_thread")]
async fn without_slot_times_no_header_is_too_early() {
    let (h, tip, _) = node().await;
    let slot = tip.0 + 20;
    let hour = chrono::Duration::hours(1);
    let arrived = onset(&h, slot) - hour;

    let timed = session(&h, &at(tip));
    assert_eq!(
        arrives(timed, slot, arrived).await,
        Some(Gate::TooEarly { by: hour }),
        "control: by the node's own times"
    );

    let shadow = HeaderShadow::new(Arc::new(NodeMetrics::new()));
    assert!(shadow.slot_times().is_none(), "control");
    shadow.publish(&*h.node.ledger_state.read().await);
    let addr = "127.0.0.1:1".parse().unwrap();
    let mut untimed = PeerShadow::new(Arc::new(shadow), &h.node.consensus, addr);
    untimed.anchor(&at(tip));
    assert_eq!(arrives(untimed, slot, arrived).await, Some(READY));
}

/// How the wait ends for a header at `slot` that arrived at `arrived`, by a clock that
/// stands at that time.
async fn arrives(mut peer: PeerShadow, slot: u64, arrived: DateTime<Utc>) -> Option<Gate> {
    let cancel = CancellationToken::new();
    let mut waiting = Box::pin(wait_for_header(
        &mut peer,
        "127.0.0.1:1".parse().unwrap(),
        SlotNo(slot),
        arrived,
        move || arrived,
        None,
        &cancel,
        pending(),
    ));
    over(&mut waiting).await
}
