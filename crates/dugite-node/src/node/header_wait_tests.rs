//! What a header waits for ([`super::header_wait`]): the forecast range of our own
//! chain, and the time of its slot by the node's own genesis and era history.

use std::future::{pending, Future};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use tokio_util::sync::CancellationToken;

use super::era_tag_tests::{Harness, EPOCH_LENGTH};
use super::header_check_tests::{node, CONWAY, K};
use super::header_shadow::{HeaderShadow, PeerShadow};
use super::header_shadow_tests::{at, chain, header_of, send, session, sibling};
use super::header_wait::{wait_for_header, Gate, OWN_CHAIN_STALL};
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
    let _queue = h.node.header_shadow.without_thread();
    let blocks = chain(&h, tip, 2, 12).await;
    let far = tip.0 + 1 + WINDOW + 8;
    let mut peer = session(&h, &at(tip));
    for (_, header) in &blocks {
        send(&mut peer, header);
    }
    let cancel = CancellationToken::new();
    let mut waiting = Box::pin(wait(&mut peer, far, &cancel));
    assert_eq!(over(&mut waiting).await, None);
    let mut waited = 0;
    for (block, header) in &blocks {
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
        waited += 1;
    }
    panic!("our chain never got there");
}

/// The first slot past the range waits and the one before does not
/// (`forecastFor`: `for < maxFor`), and the wait ends on a cancel or when the
/// connection closes.
#[tokio::test(flavor = "multi_thread")]
async fn the_wait_ends_on_a_cancel_and_on_a_closed_connection() {
    let (h, tip, _) = node().await;
    let _queue = h.node.header_shadow.without_thread();
    let mut peer = session(&h, &at(tip));
    send(&mut peer, &chain(&h, tip, 2, 1).await[0].1);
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
    let _queue = h.node.header_shadow.without_thread();
    let ours = chain(&h, tip, 2, 2).await;
    let end = tip.0 + 1 + WINDOW;
    let cancel = CancellationToken::new();
    // The peer is at our own tip.
    let mut same = session(&h, &at(tip));
    assert_eq!(wait(&mut same, end, &cancel).await, Gate::TooSparse);

    let mut fork = session(&h, &at(tip));
    send(&mut fork, &sibling(&ours[0].1, 1));
    let mut waiting = Box::pin(wait(&mut fork, end, &cancel));
    assert_eq!(over(&mut waiting).await, None, "one block more than ours");
    h.deliver(&ours[0].0).await;
    assert_eq!(over(&mut waiting).await, None, "as many as ours");
    h.deliver(&ours[1].0).await;
    assert_eq!(over(&mut waiting).await, Some(Gate::TooSparse));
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
    let _queue = h.node.header_shadow.without_thread();
    let mut peer = session(&h, &at(tip));
    send(&mut peer, &chain(&h, tip, 2, 1).await[0].1);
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
    let _queue = h.node.header_shadow.without_thread();
    h.node
        .header_shadow
        .publish(&*h.node.ledger_state.read().await);
    let mut peer = session(&h, &Point::Origin);
    send(&mut peer, &chain(&h, (0, Hash32::ZERO), 1, 1).await[0].1);
    let cancel = CancellationToken::new();
    let long = 10 * OWN_CHAIN_STALL;
    let end = tokio::time::timeout(long, wait(&mut peer, WINDOW, &cancel)).await;
    assert!(end.is_err(), "{end:?}");
}
