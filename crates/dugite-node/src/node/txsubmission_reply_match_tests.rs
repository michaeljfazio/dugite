//! The N2N TxSubmission2 inbound side matches a `MsgReplyTxs` to the requested txids the way
//! Haskell's V1 inbound does (ouroboros-network-2.0.0.0 `TxSubmission/Inbound/V1.hs`
//! `handleReply`, `CollectTxs`, L255-336): as a SET keyed by the txid COMPUTED from each body,
//! never by position.
//!
//! Every test drives the real server path (`run_n2n_txsubmission_server`: the real codec over a
//! `MuxChannel`, the real validator and mempool, real signed txs). The peer plays Haskell's
//! `txSubmissionOutbound`: it replies to `MsgRequestTxs` with `mapMaybe mempoolLookupTx`, so
//! any subset of the requested txs, in any order, and it enforces the outbound side's own
//! protocol checks (`Outbound.hs`): a txid may not be requested while it is already requested
//! and unacknowledged (`ProtocolErrorDuplicateTxIds`, ouroboros-network 2.1.1.0), nor
//! acknowledged beyond what was announced, and the window and blocking rules of the
//! `MsgRequestTxIds` it receives (`ProtocolErrorRequestedTooManyTxids`, `RequestedNothing`,
//! `RequestBlocking`, `RequestNonBlocking`). All of them are modelled per index, as
//! `Outbound.hs` L97-104, L113-122, L159-162, L183-186 and L214-249 do.

use std::collections::{HashSet, VecDeque};

/// `maxUnacked` of the outbound side: the default `maxUnacknowledgedTxIds` of the tx decision
/// policy (`Inbound/V2/Policy.hs` L94).
const MAX_UNACKED: usize = 10;
use std::sync::Arc;
use std::time::Duration;

use dugite_network::protocol::txsubmission::server::TxSubmissionStats;
use dugite_network::protocol::txsubmission::{
    decode_message, encode_message, TxIdAndSize, TxSubmissionMessage,
};
use dugite_network::{ProtocolError, TxValidator};
use dugite_primitives::hash::Hash32;
use tokio::task::JoinHandle;
use tokio_util::bytes::Bytes;

use super::mempool_capacity_tests::{
    fixture, ledger_with_funds, params, tx_bytes, Fixture, Shape, CONWAY,
};
use super::serve::LedgerTxValidator;

type Id = [u8; 32];

fn shape() -> Shape {
    Shape {
        fee: 1_000_000,
        ex_units: None,
        reference_inputs: 0,
        datum_len: 30,
    }
}

/// A valid signed tx (the `i`-th funding input) and the id of its body.
fn tx(i: u32) -> (Id, Vec<u8>) {
    let bytes = tx_bytes(i, shape(), &params());
    let id = dugite_serialization::decode_transaction(CONWAY, &bytes)
        .expect("decodes")
        .hash;
    (*id.as_bytes(), bytes)
}

fn announced(txs: &[&(Id, Vec<u8>)]) -> Vec<TxIdAndSize> {
    txs.iter()
        .map(|(id, bytes)| TxIdAndSize {
            era_id: CONWAY as u8,
            tx_id: *id,
            size_in_bytes: bytes.len() as u32 + 8,
        })
        .collect()
}

/// A Haskell outbound peer talking to the node's real N2N TxSubmission2 server.
struct Peer {
    ingress: tokio::sync::mpsc::Sender<Bytes>,
    egress: tokio::sync::mpsc::Receiver<(u16, dugite_network::Direction, Bytes)>,
    server: Option<JoinHandle<Result<TxSubmissionStats, ProtocolError>>>,
    /// Announced and not yet acknowledged, in announcement order, each with the index of its
    /// entry (`unackedSeq :: StrictSeq (txid, idx)`; one txid can have several entries).
    unacked: VecDeque<(Id, u64)>,
    /// The next fresh entry index.
    next_idx: u64,
    /// The indices of the unacknowledged entries that were requested (`requestedIdxs`).
    requested_idxs: HashSet<u64>,
    /// Every `MsgRequestTxs` the server sent.
    requests: Vec<Vec<Id>>,
    /// Every `MsgRequestTxIds` the server sent: `(blocking, ack_count)`.
    id_requests: Vec<(bool, u16)>,
}

impl Peer {
    /// Spawn the server, send `MsgInit` and take its first request.
    async fn start(f: &Fixture) -> Peer {
        let (egress_tx, egress) = tokio::sync::mpsc::channel(64);
        let (ingress, ingress_rx) = tokio::sync::mpsc::channel(64);
        let mut channel = dugite_network::MuxChannel::new(
            4,
            dugite_network::Direction::ResponderDir,
            egress_tx,
            ingress_rx,
            8 * 1024 * 1024,
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        let validator: Arc<dyn TxValidator> = Arc::new(LedgerTxValidator {
            ledger: f.validator.ledger.clone(),
            slot_config: f.validator.slot_config,
            metrics: f.metrics.clone(),
            mempool: Some(f.mempool.clone()),
            network: dugite_primitives::network::NetworkId::Testnet,
            era_history: f.validator.era_history.clone(),
        });
        let (mempool, metrics) = (f.mempool.clone(), f.metrics.clone());
        let server = tokio::spawn(async move {
            super::connection_lifecycle::run_n2n_txsubmission_server(
                "127.0.0.1:3001".parse().unwrap(),
                &mut channel,
                mempool,
                metrics,
                validator,
                // `NoTxSubmissionInitDelay`: these tests are not about the wait.
                std::time::Duration::ZERO,
            )
            .await
        });
        let mut peer = Peer {
            ingress,
            egress,
            server: Some(server),
            unacked: VecDeque::new(),
            next_idx: 0,
            requested_idxs: HashSet::new(),
            requests: Vec::new(),
            id_requests: Vec::new(),
        };
        peer.send(TxSubmissionMessage::MsgInit).await;
        match peer.recv().await {
            TxSubmissionMessage::MsgRequestTxIds {
                blocking: true,
                ack_count: 0,
                ..
            } => {}
            other => panic!("first request: {other:?}"),
        }
        peer
    }

    async fn send(&self, msg: TxSubmissionMessage) {
        self.ingress
            .send(Bytes::from(encode_message(&msg)))
            .await
            .expect("the server is listening");
    }

    /// The next server message with the outbound side's checks applied, or the server's own
    /// end (panic with its result).
    async fn recv(&mut self) -> TxSubmissionMessage {
        let got = tokio::time::timeout(Duration::from_secs(20), self.egress.recv())
            .await
            .expect("the server answers");
        let Some((_, _, bytes)) = got else {
            let result = self.server.take().expect("running").await;
            panic!("the server ended instead of sending a message: {result:?}");
        };
        let msg = decode_message(bytes.as_ref()).expect("a message");
        match &msg {
            TxSubmissionMessage::MsgRequestTxIds {
                blocking,
                ack_count,
                req_count,
            } => {
                let (ack, req) = (usize::from(*ack_count), usize::from(*req_count));
                assert!(
                    ack <= self.unacked.len(),
                    "ProtocolErrorAckedTooManyTxids: acknowledges {ack} of {} announced",
                    self.unacked.len()
                );
                assert!(
                    self.unacked.len() - ack + req <= MAX_UNACKED,
                    "ProtocolErrorRequestedTooManyTxids: {} unacknowledged - {ack} + {req} \
                     requested > maxUnacked {MAX_UNACKED}",
                    self.unacked.len()
                );
                for _ in 0..ack {
                    let (_, idx) = self.unacked.pop_front().expect("checked");
                    self.requested_idxs.remove(&idx);
                }
                if *blocking {
                    assert!(req != 0, "ProtocolErrorRequestedNothing (blocking)");
                    assert!(
                        self.unacked.is_empty(),
                        "ProtocolErrorRequestBlocking: a blocking request with {} \
                         unacknowledged ids",
                        self.unacked.len()
                    );
                } else {
                    assert!(
                        !(req == 0 && ack == 0),
                        "ProtocolErrorRequestedNothing (non-blocking)"
                    );
                    assert!(
                        !self.unacked.is_empty(),
                        "ProtocolErrorRequestNonBlocking: nothing is unacknowledged"
                    );
                }
                self.id_requests.push((*blocking, *ack_count));
            }
            TxSubmissionMessage::MsgRequestTxs(ids) => {
                let ids: Vec<Id> = ids.iter().map(|(_, id)| *id).collect();
                let mut seen: HashSet<Id> = HashSet::new();
                let mut idxs: Vec<u64> = Vec::new();
                for id in &ids {
                    // `Outbound.hs` 2.1.1.0 L214-249: a repeat inside one request is
                    // `ProtocolErrorDuplicateTxIds`; each entry of a txid can be requested
                    // once, a txid all of whose entries were requested is
                    // `ProtocolErrorDuplicateTxIds` (commit 3b6f40fc29), a txid with no entry
                    // `ProtocolErrorRequestedUnavailableTx`.
                    assert!(
                        seen.insert(*id),
                        "ProtocolErrorDuplicateTxIds: {} is named twice in one request",
                        hex::encode(id)
                    );
                    let free = self
                        .unacked
                        .iter()
                        .find(|(t, i)| t == id && !self.requested_idxs.contains(i));
                    match free {
                        Some((_, idx)) => idxs.push(*idx),
                        None if self.unacked.iter().any(|(t, _)| t == id) => panic!(
                            "ProtocolErrorDuplicateTxIds: {} is requested again while requested \
                             and unacknowledged",
                            hex::encode(id)
                        ),
                        None => panic!(
                            "ProtocolErrorRequestedUnavailableTx: {} is not unacknowledged",
                            hex::encode(id)
                        ),
                    }
                }
                self.requested_idxs.extend(idxs);
                self.requests.push(ids);
            }
            other => panic!("unexpected server message {other:?}"),
        }
        msg
    }

    async fn announce(&mut self, txs: &[&(Id, Vec<u8>)]) {
        self.announce_as(CONWAY as u8, txs).await;
    }

    /// Announce `txs` tagged with `era` (the era of the announcement need not be the era of
    /// the body later delivered).
    async fn announce_as(&mut self, era: u8, txs: &[&(Id, Vec<u8>)]) {
        for t in txs {
            self.unacked.push_back((t.0, self.next_idx));
            self.next_idx += 1;
        }
        let mut ids = announced(txs);
        for id in &mut ids {
            id.era_id = era;
        }
        self.send(TxSubmissionMessage::MsgReplyTxIds(ids)).await;
    }

    /// The server's `MsgRequestTxs`, as a set of ids.
    async fn expect_request_txs(&mut self) -> HashSet<Id> {
        match self.recv().await {
            TxSubmissionMessage::MsgRequestTxs(ids) => ids.into_iter().map(|(_, id)| id).collect(),
            other => panic!("expected MsgRequestTxs: {other:?}"),
        }
    }

    /// The server's next blocking `MsgRequestTxIds`, and how many ids it and the non-blocking
    /// ones before it acknowledge. Those were sent behind a `MsgRequestTxs`; the peer has
    /// nothing more to announce and says so.
    async fn expect_request_txids(&mut self) -> (bool, u16) {
        let (requested, acked) = self.serve(&[]).await;
        assert!(requested.is_empty(), "expected MsgRequestTxIds only");
        (true, acked)
    }

    /// Answer the server until it blocks for new ids: a `MsgRequestTxs` with the `bodies` it
    /// names, in the order of `bodies`. Returns every id requested and how many ids were
    /// acknowledged.
    async fn serve(&mut self, bodies: &[&(Id, Vec<u8>)]) -> (HashSet<Id>, u16) {
        let mut requested = HashSet::new();
        let mut acked = 0;
        loop {
            match self.recv().await {
                TxSubmissionMessage::MsgRequestTxs(ids) => {
                    let named = |id: &Id| ids.iter().any(|(_, r)| r == id);
                    let named: Vec<_> = bodies.iter().copied().filter(|b| named(&b.0)).collect();
                    self.reply(&named).await;
                    requested.extend(ids.iter().map(|(_, id)| *id));
                }
                TxSubmissionMessage::MsgRequestTxIds {
                    blocking,
                    ack_count,
                    ..
                } => {
                    acked += ack_count;
                    if blocking {
                        return (requested, acked);
                    }
                    self.announce(&[]).await;
                }
                other => panic!("unexpected server message {other:?}"),
            }
        }
    }

    async fn reply(&self, bodies: &[&(Id, Vec<u8>)]) {
        self.send(TxSubmissionMessage::MsgReplyTxs(
            bodies
                .iter()
                .map(|(_, b)| (CONWAY as u8, b.clone()))
                .collect(),
        ))
        .await;
    }

    /// The peer ends the protocol (legal in a blocking request) and the server finishes.
    async fn done(mut self) -> TxSubmissionStats {
        self.send(TxSubmissionMessage::MsgDone).await;
        self.server
            .take()
            .expect("running")
            .await
            .expect("joined")
            .expect("the server ends cleanly on MsgDone")
    }

    /// The server tears the connection down: it sends nothing more and returns its error.
    async fn server_ends_with_error(mut self) -> ProtocolError {
        // One request for ids can be there already, sent behind the one for the txs.
        let mut ahead = 1;
        while let Some((_, _, bytes)) =
            tokio::time::timeout(Duration::from_secs(20), self.egress.recv())
                .await
                .expect("the server reacts")
        {
            let msg = decode_message(bytes.as_ref()).expect("a message");
            let sent_ahead = matches!(
                msg,
                TxSubmissionMessage::MsgRequestTxIds {
                    blocking: false,
                    ack_count: 0,
                    ..
                }
            );
            assert!(
                sent_ahead && ahead > 0,
                "the server carried on instead of ending the connection: {msg:?}"
            );
            ahead -= 1;
        }
        self.server
            .take()
            .expect("running")
            .await
            .expect("joined")
            .expect_err("a protocol error ends the connection")
    }
}

fn funded() -> Fixture {
    fixture(ledger_with_funds(8, 0, 0, &params()))
}

fn received(f: &Fixture) -> u64 {
    f.metrics
        .transactions_received
        .load(std::sync::atomic::Ordering::Relaxed)
}

/// (a) A peer replying with a strict subset (the first of three requested is gone from its
/// mempool) is not convicted: the other two are admitted under their own ids and the omitted
/// one is acknowledged with them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reply_omitting_the_first_requested_tx_convicts_nobody_and_admits_the_rest() {
    let f = funded();
    let (a, b, c) = (tx(0), tx(1), tx(2));
    let mut peer = Peer::start(&f).await;
    peer.announce(&[&a, &b, &c]).await;
    let (requested, ack) = peer.serve(&[&b, &c]).await;
    assert_eq!(requested, HashSet::from([a.0, b.0, c.0]));
    assert_eq!(ack, 3, "all three announced ids are acknowledged");
    assert!(!f.mempool.contains(&Hash32::from_bytes(a.0)));
    assert!(f.mempool.contains(&Hash32::from_bytes(b.0)));
    assert!(f.mempool.contains(&Hash32::from_bytes(c.0)));
    assert_eq!(f.mempool.len(), 2);
    let stats = peer.done().await;
    assert_eq!(stats.txs_accepted, 2);
}

/// (b) A reply in any order is matched by id, and the txs are admitted in ANNOUNCEMENT order
/// (`txsReady` folds over `acknowledgedTxIds`, `V1.hs` L295-296).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_out_of_order_reply_is_admitted_in_announcement_order() {
    let f = funded();
    let (a, b, c) = (tx(0), tx(1), tx(2));
    let mut peer = Peer::start(&f).await;
    peer.announce(&[&a, &b, &c]).await;
    let (_, ack) = peer.serve(&[&c, &a, &b]).await;
    assert_eq!(ack, 3);
    let order: Vec<Id> = f
        .mempool
        .tx_hashes_ordered()
        .iter()
        .map(|h| *h.as_bytes())
        .collect();
    assert_eq!(order, vec![a.0, b.0, c.0]);
    peer.done().await;
}

/// (c) A body whose COMPUTED id was not requested is `ProtocolErrorTxNotRequested`: the
/// connection ends, and nothing of that message is admitted (the check precedes
/// `mempoolAddTxs`, `V1.hs` L268-269 against L314).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_body_whose_computed_id_was_not_requested_ends_the_connection_and_admits_nothing() {
    let f = funded();
    let (a, b, x) = (tx(0), tx(1), tx(5));
    let mut peer = Peer::start(&f).await;
    peer.announce(&[&a, &b]).await;
    peer.expect_request_txs().await;
    // The first body is a requested one, the second is a valid tx nobody asked for.
    peer.reply(&[&a, &x]).await;

    match peer.server_ends_with_error().await {
        ProtocolError::TxNotRequested { tx_id, .. } => assert_eq!(tx_id, x.0),
        other => panic!("expected TxNotRequested, got {other:?}"),
    }
    assert_eq!(f.mempool.len(), 0, "nothing of the message is admitted");
    assert_eq!(received(&f), 0);
}

/// (c, extra body) More bodies than were requested, the extra one unrequested: the same error,
/// nothing admitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_extra_unrequested_body_after_all_requested_ones_ends_the_connection() {
    let f = funded();
    let (a, b, x) = (tx(0), tx(1), tx(5));
    let mut peer = Peer::start(&f).await;
    peer.announce(&[&a, &b]).await;
    peer.expect_request_txs().await;
    peer.reply(&[&a, &b, &x]).await;

    match peer.server_ends_with_error().await {
        ProtocolError::TxNotRequested { tx_id, .. } => assert_eq!(tx_id, x.0),
        other => panic!("expected TxNotRequested, got {other:?}"),
    }
    assert_eq!(f.mempool.len(), 0, "nothing of the message is admitted");
}

/// (d1) An omitted id is acknowledged and never requested again: across the following rounds
/// no `MsgRequestTxs` names a txid that is already requested and unacknowledged (the peer
/// raises `ProtocolErrorDuplicateTxIds` for that, as ouroboros-network 2.1.1.0's outbound
/// does), and the omitted id is not named again unless the peer announces it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_omitted_id_is_acknowledged_and_no_later_request_ever_names_it_duplicate_txids() {
    let f = funded();
    let (a, b, c, d, e) = (tx(0), tx(1), tx(2), tx(3), tx(4));
    let mut peer = Peer::start(&f).await;
    peer.announce(&[&a, &b, &c]).await;
    let (_, ack) = peer.serve(&[&b]).await; // a and c omitted
    let first_round = peer.requests.len();
    assert_eq!(
        ack, 3,
        "the omitted ids are acknowledged with the delivered one"
    );
    peer.announce(&[&d]).await;
    assert_eq!(peer.expect_request_txs().await, HashSet::from([d.0]));
    peer.reply(&[&d]).await;
    let (_, ack) = peer.expect_request_txids().await;
    assert_eq!(ack, 1);
    peer.announce(&[&e]).await;
    assert_eq!(peer.expect_request_txs().await, HashSet::from([e.0]));
    peer.reply(&[&e]).await;
    peer.expect_request_txids().await;

    assert!(peer.requests.len() > first_round);
    for r in &peer.requests[first_round..] {
        assert!(
            !r.contains(&a.0) && !r.contains(&c.0),
            "an omitted id was requested again without being announced again"
        );
    }
    assert_eq!(f.mempool.len(), 3);
    peer.done().await;
}

/// (d2) An id still in flight: announced twice in one reply it is requested once, and a
/// later announcement of an id the peer omitted (so acknowledged and released) is fetched
/// again exactly once, as Haskell does (`acknowledgeTxIds` filters only against the
/// unacknowledged ids, `V1.hs` L367-370). No request names an id already requested and
/// unacknowledged (`ProtocolErrorDuplicateTxIds`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_id_in_flight_is_never_requested_twice_and_an_omitted_one_is_fetched_when_reannounced_duplicate_txids(
) {
    let f = funded();
    let (a, b, c) = (tx(0), tx(1), tx(2));
    let mut peer = Peer::start(&f).await;
    // `a` is announced twice in one reply while it is in flight.
    peer.announce(&[&a, &a, &b]).await;
    assert_eq!(peer.expect_request_txs().await, HashSet::from([a.0, b.0]));
    peer.reply(&[&b]).await; // `a` is omitted: released from flight and acknowledged
    let (_, ack) = peer.expect_request_txids().await;
    assert_eq!(ack, 3, "every announcement, the repeated one too");

    // The peer announces `a` again (it is back in its mempool) together with `c`.
    peer.announce(&[&c, &a]).await;
    assert_eq!(peer.expect_request_txs().await, HashSet::from([a.0, c.0]));
    peer.reply(&[&a, &c]).await;
    let (_, ack) = peer.expect_request_txids().await;
    assert_eq!(ack, 2);
    assert_eq!(f.mempool.len(), 3);
    peer.done().await;
}

/// (e) A body repeated in one reply collapses (`Map.fromList`, `V1.hs` L262-263) and is
/// admitted once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_body_repeated_in_one_reply_is_admitted_once() {
    let f = funded();
    let (a, b) = (tx(0), tx(1));
    let mut peer = Peer::start(&f).await;
    peer.announce(&[&a, &b]).await;
    peer.expect_request_txs().await;
    peer.reply(&[&a, &a, &b]).await;

    let (_, ack) = peer.expect_request_txids().await;
    assert_eq!(ack, 2);
    assert_eq!(f.mempool.len(), 2);
    assert_eq!(received(&f), 2, "each distinct tx is judged once");
    let stats = peer.done().await;
    assert_eq!(stats.txs_accepted, 2);
}

/// A tx that got into the pool from elsewhere between the request and the reply is refused, as
/// cardano-node refuses it, and that is no offence: the connection goes on and the next tx is
/// admitted. The refusal is counted once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_body_that_is_in_the_pool_by_now_is_refused_and_the_connection_stays() {
    let f = funded();
    let (a, b) = (tx(0), tx(1));
    let mut peer = Peer::start(&f).await;
    peer.announce(&[&a]).await;
    assert_eq!(peer.expect_request_txs().await, HashSet::from([a.0]));
    f.submit_n2c(&a.1).expect("a client was faster");
    peer.reply(&[&a]).await;
    let (_, ack) = peer.expect_request_txids().await;
    assert_eq!(ack, 1, "handled, so acknowledged");

    peer.announce(&[&b]).await;
    assert_eq!(peer.expect_request_txs().await, HashSet::from([b.0]));
    peer.reply(&[&b]).await;
    peer.expect_request_txids().await;
    assert_eq!(f.mempool.len(), 2);
    assert_eq!(
        f.metrics
            .transactions_rejected
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    let stats = peer.done().await;
    assert_eq!((stats.txs_accepted, stats.txs_rejected), (1, 1));
}

/// V1 compares no delivered body with its advertised size (only V2 does, within 32 bytes); the
/// only bound is the codec's per-message limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_body_larger_than_its_advertised_size_is_not_an_error() {
    let f = funded();
    let a = tx(0);
    let mut peer = Peer::start(&f).await;
    peer.unacked.push_back((a.0, peer.next_idx));
    peer.next_idx += 1;
    peer.send(TxSubmissionMessage::MsgReplyTxIds(vec![TxIdAndSize {
        era_id: CONWAY as u8,
        tx_id: a.0,
        size_in_bytes: 1,
    }]))
    .await;
    peer.expect_request_txs().await;
    peer.reply(&[&a]).await;
    peer.expect_request_txids().await;
    assert_eq!(f.mempool.len(), 1);
    peer.done().await;
}

/// A blocking `MsgReplyTxIds` with no ids is a codec failure in Haskell
/// (`TxSubmission2/Codec.hs` L416-425: "MsgReplyTxIds: empty list not permitted"), which ends
/// the connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_empty_reply_to_a_blocking_request_ends_the_connection() {
    let f = funded();
    let peer = Peer::start(&f).await;
    peer.send(TxSubmissionMessage::MsgReplyTxIds(vec![])).await;
    assert!(matches!(
        peer.server_ends_with_error().await,
        ProtocolError::CborDecode { .. }
    ));
}

/// An omitted id does not stay in flight for the life of the connection: the peer omits the
/// LAST requested tx (so nothing is mis-attributed), later announces it again, and it is
/// fetched. With the id leaked in `inflight` it would be filtered as "already requested" for
/// ever, and would count toward the in-flight cap.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_omitted_last_id_is_released_from_flight_and_fetched_when_reannounced() {
    let f = funded();
    let (a, b) = (tx(0), tx(1));
    let mut peer = Peer::start(&f).await;
    peer.announce(&[&a, &b]).await;
    peer.expect_request_txs().await;
    peer.reply(&[&a]).await; // b omitted
    let (_, ack) = peer.expect_request_txids().await;
    assert_eq!(ack, 2);
    assert_eq!(f.mempool.len(), 1);

    peer.announce(&[&b]).await;
    assert_eq!(
        peer.expect_request_txs().await,
        HashSet::from([b.0]),
        "b was acknowledged, not in flight: a new announcement is fetched"
    );
    peer.reply(&[&b]).await;
    peer.expect_request_txids().await;
    assert_eq!(f.mempool.len(), 2);
    peer.done().await;
}

/// One undecodable body fails the whole `MsgReplyTxs` (Haskell decodes the entire message in
/// its codec, `Codec.hs` L432-436): a codec failure, and the valid tx before it is not admitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_undecodable_body_fails_the_whole_reply_and_admits_nothing() {
    let f = funded();
    let (a, b) = (tx(0), tx(1));
    let mut peer = Peer::start(&f).await;
    peer.announce(&[&a, &b]).await;
    peer.expect_request_txs().await;
    peer.send(TxSubmissionMessage::MsgReplyTxs(vec![
        (CONWAY as u8, a.1.clone()),
        (CONWAY as u8, vec![0xff, 0x00, 0x01]),
    ]))
    .await;
    assert!(matches!(
        peer.server_ends_with_error().await,
        ProtocolError::CborDecode { .. }
    ));
    assert_eq!(f.mempool.len(), 0, "nothing of the message is admitted");
    assert_eq!(received(&f), 0);
}

/// Haskell compares an announced id with a delivered body's id "ignoring the era"
/// (`AcrossEras.hs` L449-463): a body announced under one era and delivered tagged with
/// another matches, and is admitted in the era it carries.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_body_tagged_with_another_era_than_announced_is_matched_and_admitted() {
    let f = funded();
    let a = tx(0);
    let mut peer = Peer::start(&f).await;
    let babbage = (CONWAY - 1) as u8;
    peer.announce_as(babbage, &[&a]).await;
    match peer.recv().await {
        TxSubmissionMessage::MsgRequestTxs(ids) => assert_eq!(ids, vec![(babbage, a.0)]),
        other => panic!("expected MsgRequestTxs: {other:?}"),
    }
    peer.reply(&[&a]).await; // tagged Conway
    peer.expect_request_txids().await;
    assert!(f.mempool.contains(&Hash32::from_bytes(a.0)));
    peer.done().await;
}
