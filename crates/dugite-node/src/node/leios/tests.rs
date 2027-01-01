//! What peers may tell us and send us of endorser blocks, against the ledger, the mempool and the
//! store of a node.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use chrono::Utc;
use dugite_network::protocol::leios_fetch::client::{ReplyHandler, Request};
use dugite_network::protocol::leios_fetch::server::EndorserBlockSource;
use dugite_network::protocol::leios_fetch::Bitmap;
use dugite_network::protocol::leios_notify::client::NotificationHandler;
use dugite_network::protocol::leios_notify::server::NotificationSource;
use dugite_network::protocol::leios_notify::Notification;
use dugite_primitives::leios::{EndorserBlockLimits, LeiosVote};
use dugite_storage::CertifyingBlock;
use tokio::sync::mpsc;

use super::*;
use crate::genesis_peer_state::{CandidateFragment, FragAnchor, FragEntry};
use crate::leios_headers::{Election, Headers};
use crate::node::header_shadow::Announcement;
use crate::node::leios::fetching::Fetching;
use crate::node::leios::notified::Notified;
use crate::node::leios::serving::{Reader, Stored};
use crate::node::leios::{LeiosNet, LeiosPeer};
use crate::node::refetch_tests::wire_header;
use crate::node::wire_header::WireHeader;

#[path = "certifying_tests.rs"]
mod certifying;
#[path = "own_tests.rs"]
mod own;
#[path = "voting_tests.rs"]
mod voting;

const LIMITS: EndorserBlockLimits = EndorserBlockLimits {
    max_references_size: 600_000,
    max_transactions_size: 12_000_000,
    max_transaction_size: 16_547,
    announcement_period_ms: 1_000,
    vote_period_ms: 4_000,
    diffusion_period_ms: 7_000,
};

/// A node whose chain began `ago`, and its side of the two protocols.
async fn net(ago: i64) -> (Harness, Arc<LeiosNet>) {
    net_with(40, ago).await
}

/// The same with this `k`.
async fn net_with(k: u64, ago: i64) -> (Harness, Arc<LeiosNet>) {
    let begun = Utc::now() - chrono::Duration::seconds(ago);
    let begin = |genesis: String| genesis.replace("2020-01-01T00:00:00Z", &begun.to_rfc3339());
    let storage = dugite_storage::StorageConfig::default();
    let mut h = Harness::new_with_config(PV, k, storage, begin, config).await;
    seat_the_committee(&mut h).await;
    let first = h.next(1, 1, Hash32::ZERO, PLAIN).await;
    h.deliver(&first).await;
    let node = &h.node;
    node.header_shadow.publish(&*node.ledger_state.read().await);
    let net = of_node(&h);
    (h, net)
}

fn of_node(h: &Harness) -> Arc<LeiosNet> {
    let node = &h.node;
    LeiosNet::new(
        node.endorser_blocks.clone().unwrap(),
        node.header_shadow.clone(),
        Arc::new(node.consensus.clone()),
        node.chain_db.clone(),
        node.mempool.clone(),
    )
}

/// The header of a block from slot `from` on, as it is on the wire, and what it announces.
async fn announcement(h: &Harness, from: u64, of: Announced) -> (Vec<u8>, LeiosPoint, Hash32) {
    let content = Content {
        announces: Some(of),
        ..PLAIN
    };
    let block = h.next(from, 2, Hash32::from_bytes([2; 32]), content).await;
    let wrapped = wire_header(&block);
    let header = WireHeader::read(&wrapped, 0).unwrap().header.unwrap();
    let hash = of.announcement().hash;
    let slot = header.slot;
    (wrapped, LeiosPoint { slot, hash }, header.header_hash)
}

fn refused<T: std::fmt::Debug>(got: Result<T, dugite_network::error::ProtocolError>, why: &str) {
    let got = got.expect_err(why).to_string();
    assert!(got.contains(why), "`{why}` in: {got}");
}

/// Whatever the peers are told now.
async fn told(net: &Arc<LeiosNet>) -> Vec<Notification> {
    let mut reader = Reader::new(Arc::clone(net));
    let mut told = Vec::new();
    while let Some(next) = reader.next().now_or_never() {
        told.push(next);
    }
    told
}

#[tokio::test(flavor = "multi_thread")]
async fn an_announcement_is_judged_and_passed_on() {
    let (h, net) = net(100).await;
    let (header, point, _) = announcement(&h, 60, Announced::Payments).await;
    let (peer, _requests) = net.start_peer();
    let mut told_by = Notified::new(peer);
    let announce = |header: &[u8]| Notification::Announcement(header.to_vec());

    refused(
        told_by.notified(Notification::Body(point, 9)).await,
        "has not announced",
    );
    told_by.notified(announce(&header)).await.unwrap();
    assert_eq!(told(&net).await, [announce(&header)]);
    refused(told_by.notified(announce(&header)).await, "ErrRepeat");
    // Another peer may say it too, but nobody is told again.
    let (other, _requests) = net.start_peer();
    let mut other = Notified::new(other);
    other.notified(announce(&header)).await.unwrap();
    assert_eq!(told(&net).await.len(), 1);

    let mut forged = header.clone();
    *forged.last_mut().unwrap() ^= 1;
    let (fresh, _requests) = net.start_peer();
    let mut fresh = Notified::new(fresh);
    refused(fresh.notified(announce(&forged)).await, "not valid");
    let plain = h.next(60, 2, Hash32::ZERO, PLAIN).await;
    let plain = wire_header(&plain);
    refused(fresh.notified(announce(&plain)).await, "announces nothing");
    let (far, ..) = announcement(&h, 130, Announced::Payments).await;
    refused(fresh.notified(announce(&far)).await, "FarFutureHeader");
    let large = Announced::OfSize(u32::MAX);
    let (large, ..) = announcement(&h, 61, large).await;
    refused(fresh.notified(announce(&large)).await, "not valid");
    net.last_final.store(point.slot.0 + 1, Ordering::Relaxed);
    refused(
        fresh.notified(announce(&header)).await,
        "SlotBeforeImmutableTip",
    );
    assert_eq!(told(&net).await.len(), 1);
}

/// A forecast from our last final block has to reach the present.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_is_asked_for_news_only_while_we_can_judge_them() {
    for (ago, may) in [(100, true), (1_000_000, false)] {
        let (_h, net) = net(ago).await;
        let (peer, _requests) = net.start_peer();
        let told_by = Notified::new(peer);
        let second = std::time::Duration::from_secs(1);
        let asked = tokio::time::timeout(second, told_by.may_ask()).await;
        assert_eq!(asked.is_ok(), may, "{ago}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pool_announces_twice_in_a_slot_and_not_more() {
    let (h, net) = net(100).await;
    let (first, point, _) = announcement(&h, 60, Announced::Payments).await;
    let (peer, _requests) = net.start_peer();
    let mut told_by = Notified::new(peer);
    let mut headers = vec![first];
    for size in [1, 2] {
        let (header, at, _) = announcement(&h, point.slot.0, Announced::OfSize(size)).await;
        assert_eq!(at.slot, point.slot, "control: one election");
        headers.push(header);
    }
    let last = headers.pop().unwrap();
    for header in &headers {
        let header = Notification::Announcement(header.clone());
        told_by.notified(header).await.unwrap();
    }
    assert_eq!(told(&net).await.len(), 2);
    let last = Notification::Announcement(last);
    refused(told_by.notified(last).await, "ErrThird");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_announcement_expires() {
    let (h, net) = net(700).await;
    let (peer, _requests) = net.start_peer();
    let mut told_by = Notified::new(peer);
    let (old, ..) = announcement(&h, 40, Announced::Payments).await;
    let old = Notification::Announcement(old);
    refused(told_by.notified(old).await, "ErrTooOld");
    // Of use to us, and not passed on.
    let (header, ..) = announcement(&h, 200, Announced::Payments).await;
    let header = Notification::Announcement(header);
    told_by.notified(header).await.unwrap();
    assert_eq!(told(&net).await, []);
}

#[tokio::test(flavor = "multi_thread")]
async fn each_part_of_an_endorser_block_is_offered_once() {
    let (h, net) = net(100).await;
    let (header, point, _) = announcement(&h, 60, Announced::Payments).await;
    let (peer, _requests) = net.start_peer();
    let mut told_by = Notified::new(peer);
    let header = Notification::Announcement(header);
    told_by.notified(header).await.unwrap();
    let most = net.limits_at(point.slot).unwrap().max_references_size as u32;
    let body = |size| Notification::Body(point, size);
    let transactions = || Notification::Transactions(point);
    refused(told_by.notified(body(0)).await, "of 0 bytes");
    refused(told_by.notified(body(most + 1)).await, "bytes is offered");
    let elsewhere = LeiosPoint {
        slot: SlotNo(point.slot.0 + 1),
        ..point
    };
    let elsewhere = Notification::Transactions(elsewhere);
    refused(told_by.notified(elsewhere).await, "has not announced");
    told_by.notified(transactions()).await.unwrap();
    told_by.notified(body(most)).await.unwrap();
    refused(told_by.notified(body(most)).await, "offered again");
    refused(told_by.notified(transactions()).await, "offered again");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vote_is_judged_and_passed_on() {
    // The genesis of each harness has another time, and so another schedule. The pool has to lead a
    // slot that began 4 to 12 s ago: only then is it the time of its votes.
    let (net, (header, point, announcing), _h) = loop {
        let (h, net) = net(100).await;
        let announced = announcement(&h, 88, Announced::Payments).await;
        if announced.1.slot.0 <= 96 {
            break (net, announced, h);
        }
    };
    let vote = |seat, signed: Hash32| LeiosVote {
        announcing_block: announcing,
        seat,
        signature: leios::sign(&leios::secret_of_seed(&VOTER), signed.as_ref()).unwrap(),
    };
    let votes = |vote| Notification::Votes(vec![vote]);
    let mut peers = Vec::new();
    for _ in 0..4 {
        let (peer, _requests) = net.start_peer();
        peers.push(Notified::new(peer));
    }
    let good = vote(0, announcing);
    refused(
        peers[0].notified(votes(good.clone())).await,
        "has not announced",
    );
    for peer in &mut peers {
        let header = Notification::Announcement(header.clone());
        peer.notified(header).await.unwrap();
    }
    let forged = vote(0, Hash32::ZERO);
    refused(peers[0].notified(votes(forged)).await, "not that of seat 0");
    let nobody = vote(1, announcing);
    refused(peers[1].notified(votes(nobody)).await, "does not exist");
    assert_eq!(told(&net).await.len(), 1);
    assert_eq!(net.votes.certificate(&announcing), None);
    peers[2].notified(votes(good.clone())).await.unwrap();
    // The only seat has all of the stake.
    let certificate = net.votes.certificate(&announcing).unwrap();
    let judge = net.shadow.certificate_judge(point.slot).unwrap();
    assert_eq!(judge(&announcing, &certificate), Ok(()));
    assert_eq!(told(&net).await[1..], [votes(good.clone())]);
    refused(peers[2].notified(votes(good.clone())).await, "second vote");
    peers[3].notified(votes(good)).await.unwrap();
    assert_eq!(told(&net).await.len(), 2, "passed on once");
}

/// No vote is cast before three announcement periods have passed.
#[tokio::test(flavor = "multi_thread")]
async fn a_vote_out_of_its_time_is_refused() {
    let (h, net) = net(200).await;
    let vote = |announcing_block| {
        Notification::Votes(vec![LeiosVote {
            announcing_block,
            seat: 0,
            signature: [0; 48],
        }])
    };
    let (peer, _requests) = net.start_peer();
    let mut told_by = Notified::new(peer);
    let (late, _, announcing) = announcement(&h, 100, Announced::Payments).await;
    let late = Notification::Announcement(late);
    told_by.notified(late).await.unwrap();
    refused(told_by.notified(vote(announcing)).await, "ms after");
}

/// The transactions of [`Announced::Payments`], which the endorser block has.
struct Fetched {
    point: LeiosPoint,
    body: Vec<u8>,
    transactions: Vec<Vec<u8>>,
}

fn fetched() -> Fetched {
    let (body, transactions) = Announced::Payments.endorser_block();
    let (slot, hash) = (SlotNo(60), blake2b_256(&body));
    Fetched {
        point: LeiosPoint { slot, hash },
        body,
        transactions,
    }
}

struct Asked {
    net: Arc<LeiosNet>,
    peer: Arc<LeiosPeer>,
    requests: mpsc::Receiver<Request>,
    replies: Fetching,
}

impl Asked {
    /// A peer that was asked for the body, of which it offered `size` bytes.
    fn for_a_body(net: &Arc<LeiosNet>, point: LeiosPoint, size: u32) -> Self {
        let mut asked = Self::with_an_offer(net, point, size);
        asked.decide(LIMITS);
        assert!(matches!(asked.requests.try_recv(), Ok(Request::Body(at)) if at == point));
        asked
    }

    fn with_an_offer(net: &Arc<LeiosNet>, point: LeiosPoint, size: u32) -> Self {
        let (peer, requests) = net.start_peer();
        net.certified(point);
        {
            let mut fetch = net.fetch.lock();
            fetch.offer_body(peer.run, point, size, None);
            fetch.offer_transactions(peer.run, point);
        }
        Self {
            net: Arc::clone(net),
            replies: Fetching::new(Arc::clone(&peer)),
            peer,
            requests,
        }
    }

    fn decide(&self, limits: EndorserBlockLimits) {
        self.net.fetch.lock().decide(|_| Some(limits), None);
    }

    /// The places of the transactions that it is asked for now.
    fn transactions(&mut self) -> Option<Bitmap> {
        self.decide(LIMITS);
        match self.requests.try_recv() {
            Ok(Request::Transactions(_, places)) => Some(places),
            Ok(Request::Body(_)) => panic!("a body"),
            Err(_) => None,
        }
    }
}

/// The peer knows the sizes from the body.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_for_more_than_a_message_holds_is_refused() {
    let (_h, net) = net(100).await;
    let transactions: Vec<Vec<u8>> = (0..12).map(|n| vec![n; 50_000]).collect();
    let references = transactions.iter().map(|tx| EbReference {
        tx_hash: blake2b_256(tx),
        size: 50_000,
    });
    let body = dugite_serialization::encode_endorser_block(&Vec::from_iter(references));
    let point = LeiosPoint {
        slot: SlotNo(60),
        hash: blake2b_256(&body),
    };
    let all: Vec<_> = transactions.iter().map(|tx| &tx[..]).enumerate().collect();
    let _ = net.store.put_body(point, &body).unwrap();
    let _ = net.store.put_transactions(point, &all).unwrap();
    let stored = Stored(net);
    let ask = |many| stored.transactions(point, Bitmap::new(0..many).unwrap());
    assert_eq!(ask(11).await, Ok(transactions[..11].to_vec()));
    assert!(ask(12)
        .await
        .unwrap_err()
        .contains("of more than 550000 bytes"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_endorser_block_is_fetched_stored_and_served() {
    let (_h, net) = net(100).await;
    let Fetched {
        point,
        body,
        transactions,
    } = fetched();
    net.log.announcement(point, b"header", Utc::now());
    let size = body.len() as u32;
    let mut asked = Asked::for_a_body(&net, point, size);
    let stored = Stored(Arc::clone(&net));
    assert!(stored.body(point).await.is_err());
    asked.replies.body(point, body.clone()).await.unwrap();
    assert_eq!(stored.body(point).await, Ok(body));
    let places = asked.transactions().expect("they are asked for");
    assert_eq!(places.count(), 2);
    let refused = stored.transactions(point, places.clone()).await;
    assert!(refused.unwrap_err().contains("do not have"));
    let sent = transactions.clone();
    let taken = asked.replies.transactions(point, places.clone(), sent);
    taken.await.unwrap();
    assert!(net.store.is_complete(point));
    assert_eq!(stored.transactions(point, places).await, Ok(transactions));
    let expected = [
        Notification::Body(point, size),
        Notification::Transactions(point),
    ];
    assert_eq!(told(&net).await[1..], expected);
    assert!(asked.transactions().is_none(), "nothing is left");
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_mempool_has_is_not_fetched() {
    let (h, net) = net(100).await;
    let Fetched {
        point,
        body,
        transactions,
    } = fetched();
    let [mut first, _] = payments();
    // As it comes to the mempool: without the flag that it has in a block.
    first = dugite_serialization::with_validity(first, true);
    assert_ne!(first.raw_cbor.as_ref(), Some(&transactions[0]), "control");
    let size = transactions[0].len();
    h.node.mempool.add_tx(first.hash, first, size).unwrap();
    let mut asked = Asked::for_a_body(&net, point, body.len() as u32);
    asked.replies.body(point, body).await.unwrap();
    let places = asked.transactions().expect("the other one is asked for");
    assert_eq!(places.indices().collect::<Vec<_>>(), [1]);
}

/// Nothing of it is stored or fetched: with one such block a pool could push out those of others.
#[tokio::test(flavor = "multi_thread")]
async fn a_body_past_the_limits_is_not_stored() {
    let (_h, net) = net(100).await;
    let Fetched {
        point,
        body,
        transactions,
    } = fetched();
    let total: usize = transactions.iter().map(Vec::len).sum();
    let largest = transactions.iter().map(Vec::len).max().unwrap();
    let too_low = [
        EndorserBlockLimits {
            max_references_size: body.len() as u64 - 1,
            ..LIMITS
        },
        EndorserBlockLimits {
            max_transactions_size: total as u64 - 1,
            ..LIMITS
        },
        EndorserBlockLimits {
            max_transaction_size: largest as u64 * 100 / 101 - 1,
            ..LIMITS
        },
    ];
    for (i, limits) in too_low.into_iter().enumerate() {
        let point = LeiosPoint {
            slot: SlotNo(point.slot.0 + i as u64),
            ..point
        };
        let mut asked = Asked::with_an_offer(&net, point, body.len() as u32);
        asked.decide(limits);
        assert!(asked.requests.try_recv().is_ok(), "control: asked for");
        let taken = asked.replies.body(point, body.clone()).await;
        refused(taken, "is not one that a pool may announce");
        assert_eq!(net.store.body(point).unwrap(), None, "{i}");
        assert!(asked.transactions().is_none(), "{i}");
    }
}

/// Its file cannot be read while the transactions come.
#[tokio::test(flavor = "multi_thread")]
async fn transactions_that_could_not_be_stored_are_asked_for_again() {
    let (h, net) = net(100).await;
    let have = fetched();
    let point = have.point;
    let mut asked = Asked::for_a_body(&net, point, have.body.len() as u32);
    asked.replies.body(point, have.body).await.unwrap();
    let places = asked.transactions().expect("they are asked for");
    let file = format!(
        "db/leios/volatile/{}-{}.eb",
        point.slot.0,
        point.hash.to_hex()
    );
    let file = h.dir.path().join(file);
    let away = file.with_extension("away");
    std::fs::rename(&file, &away).unwrap();
    let sent = have.transactions.clone();
    let taken = asked.replies.transactions(point, places, sent);
    taken.await.expect("not the peer's fault");
    std::fs::rename(&away, &file).unwrap();
    assert!(!net.store.is_complete(point));
    assert!(asked.transactions().is_none(), "not at once");
    net.fetch.lock().ask_again();
    let places = asked.transactions().expect("again");
    let taken = asked.replies.transactions(point, places, have.transactions);
    taken.await.unwrap();
    assert!(net.store.is_complete(point));
}

/// The store is full of newer ones, and this one gets its room when it is certified.
#[tokio::test(flavor = "multi_thread")]
async fn a_body_without_room_is_asked_for_again_when_it_is_certified() {
    let (_h, net) = net(100).await;
    let Fetched { point, body, .. } = fetched();
    const FILES: u64 = 4;
    net.store.limit_files(FILES as usize);
    for slot in 0..FILES {
        let slot = SlotNo(point.slot.0 + 1 + slot);
        let _ = net
            .store
            .put_body(LeiosPoint { slot, ..point }, &body)
            .unwrap();
    }
    let (peer, mut requests) = net.start_peer();
    let pool = dugite_primitives::hash::Hash28::ZERO;
    let slot = point.slot;
    let mut ask = || {
        net.fetch.lock().decide(|_| Some(LIMITS), None);
        matches!(requests.try_recv(), Ok(Request::Body(at)) if at == point)
    };
    {
        let mut fetch = net.fetch.lock();
        fetch.announced(Election { slot, pool }, point.hash, false);
        fetch.offer_body(peer.run, point, body.len() as u32, None);
    }
    assert!(ask());
    let mut replies = Fetching::new(Arc::clone(&peer));
    let taken = replies.body(point, body.clone()).await;
    taken.expect("not the peer's fault");
    assert_eq!(net.store.body(point), Ok(None), "control: it is full");
    net.fetch.lock().ask_again();
    assert!(!ask());
    net.certified(point);
    assert!(ask());
    replies.body(point, body.clone()).await.unwrap();
    assert_eq!(net.store.body(point), Ok(Some(body)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_body_is_the_peers_fault() {
    let (_h, net) = net(100).await;
    let Fetched { point, body, .. } = fetched();
    let size = body.len() as u32;
    let mut liar = Asked::for_a_body(&net, point, size);
    let mut honest = Asked::for_a_body(&net, point, size + 1);
    let mut other = body.clone();
    *other.last_mut().unwrap() ^= 1;
    let taken = liar.replies.body(point, other).await;
    refused(taken, "another endorser block");
    assert_eq!(net.store.body(point).unwrap(), None);
    // The body is right, and only the offer was not.
    let taken = honest.replies.body(point, body.clone()).await;
    refused(taken, "were offered");
    assert_eq!(net.store.body(point).unwrap(), Some(body));
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_transactions_are_the_peers_fault() {
    let (_h, net) = net(100).await;
    let Fetched {
        point,
        body,
        transactions,
    } = fetched();
    let size = body.len() as u32;
    let mut first = Asked::for_a_body(&net, point, size);
    first.replies.body(point, body).await.unwrap();
    let mut other = transactions.clone();
    other[1][5] ^= 1;
    let mut longer = transactions.clone();
    longer[0].push(0);
    for (sent, why) in [
        (transactions[..1].to_vec(), "instead of 2"),
        (longer, "another length"),
        (other, "transaction"),
    ] {
        let mut liar = Asked::with_an_offer(&net, point, size);
        let places = liar.transactions().expect("asked for");
        refused(liar.replies.transactions(point, places, sent).await, why);
        assert!(!net.store.is_complete(point), "{why}");
        assert_eq!(net.fetch.lock().owed(liar.peer.run), 0, "{why}");
    }
    let places = first.transactions().expect("still wanted");
    let taken = first.replies.transactions(point, places, transactions);
    taken.await.unwrap();
    assert!(net.store.is_complete(point));
}

/// The block that certifies names the endorser block of its predecessor, so its sender has it.
#[tokio::test(flavor = "multi_thread")]
async fn a_certificate_in_a_header_is_an_offer() {
    let (h, net) = net(100).await;
    let block = h.next(40, 2, Hash32::ZERO, ANNOUNCES).await;
    let wrapped = wire_header(&block);
    let first = WireHeader::read(&wrapped, 0).unwrap();
    let hash = Hash32::from_bytes(first.facts.hash);
    let cert = h.next(first.facts.slot + GAP, 3, hash, CERTIFIES).await;
    let cert = wire_header(&cert);
    let second = WireHeader::read(&cert, 0).unwrap();
    let (peer, mut requests) = net.start_peer();
    let mut before = Headers::default();
    let passed = net.header_passed(Some(&peer), &mut before, &first, &wrapped);
    passed.await.unwrap();
    net.fetch.lock().decide(|_| None, None);
    assert!(requests.try_recv().is_err(), "announced, and not offered");
    let passed = net.header_passed(Some(&peer), &mut before, &second, &cert);
    passed.await.unwrap();
    net.fetch.lock().decide(|_| None, None);
    let hash = Announced::Payments.announcement().hash;
    let slot = SlotNo(first.facts.slot);
    let point = LeiosPoint { slot, hash };
    assert!(matches!(requests.try_recv(), Ok(Request::Body(at)) if at == point));
}

/// A header that announces, and one after it that claims a certificate, each as it is on the wire.
async fn a_claim(h: &Harness, of: Announced) -> [Vec<u8>; 2] {
    let first = Content {
        announces: Some(of),
        ..PLAIN
    };
    let first = wire_header(&h.next(40, 2, Hash32::ZERO, first).await);
    let facts = WireHeader::read(&first, 0).unwrap().facts;
    let hash = Hash32::from_bytes(facts.hash);
    let second = h.next(facts.slot + GAP, 3, hash, CERTIFIES).await;
    [first, wire_header(&second)]
}

fn hash_of(wrapped: &[u8]) -> Hash32 {
    Hash32::from_bytes(WireHeader::read(wrapped, 0).unwrap().facts.hash)
}

/// These headers come from `peer`, one after the other. What a jump that follows it has.
async fn pass(
    net: &LeiosNet,
    peer: &LeiosPeer,
    wrapped: &[Vec<u8>],
) -> Result<(CandidateFragment, Headers), String> {
    let mut fragment = CandidateFragment::new(FragAnchor::Origin);
    let mut before = Headers::default();
    for (wrapped, block_no) in wrapped.iter().zip(2..) {
        let read = WireHeader::read(wrapped, 0).unwrap();
        net.header_passed(Some(peer), &mut before, &read, wrapped)
            .await?;
        fragment.entries.push_back(FragEntry {
            slot: read.facts.slot,
            hash: read.facts.hash,
            block_no,
        });
    }
    Ok((fragment, before))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_certificate_after_a_rollback_is_an_offer() {
    let (h, net) = net(100).await;
    let [first, second] = a_claim(&h, Announced::Payments).await;
    let other = h.next(41, 3, hash_of(&first), PLAIN).await;
    let (peer, mut requests) = net.start_peer();
    let chain = [first, wire_header(&other), second];
    pass(&net, &peer, &chain).await.unwrap();
    net.fetch.lock().decide(|_| None, None);
    assert!(matches!(requests.try_recv(), Ok(Request::Body(_))));
}

/// While we sync from one peer, the others only say that they have the same chain. They are asked
/// for its endorser blocks all the same, also if that peer has gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_jump_offers_what_its_headers_certify() {
    let (h, net) = net(100).await;
    let headers = a_claim(&h, Announced::Payments).await;
    let (dynamo, _to_dynamo) = net.start_peer();
    let (all, headers) = pass(&net, &dynamo, &headers).await.unwrap();
    drop(dynamo);
    let mut part = all.clone();
    part.entries.pop_back();
    let (jumper, mut requests) = net.start_peer();
    for (fragment, asked) in [(part, false), (all.clone(), true), (all, false)] {
        net.jumped(&jumper, &headers, &fragment).unwrap();
        net.fetch.lock().decide(|_| None, None);
        let request = requests.try_recv();
        assert_eq!(matches!(request, Ok(Request::Body(_))), asked);
    }
}

/// The pool of the announcement has signed three headers for its slot, and the chain has the
/// third. The peer that sent it goes, and one that jumped to it is followed from there on.
#[tokio::test(flavor = "multi_thread")]
async fn the_third_header_of_a_slot_goes_with_the_jump() {
    let (h, net) = net(100).await;
    let slot = |header: &[u8]| WireHeader::read(header, 0).unwrap().facts.slot;
    let headers = a_claim(&h, Announced::Payments).await;
    for size in [900, 901] {
        let other = a_claim(&h, Announced::OfSize(size)).await;
        assert_eq!(slot(&other[0]), slot(&headers[0]), "control: one election");
        let (peer, _requests) = net.start_peer();
        pass(&net, &peer, &other).await.unwrap();
    }
    // The first one that the election announced is in focus, and one with a valid certificate.
    let (at, hash) = (
        SlotNo(slot(&headers[0])),
        Announced::Payments.announcement().hash,
    );
    net.certified(LeiosPoint { slot: at, hash });
    for jump in [&headers[..], &headers[..1]] {
        let (dynamo, _to_dynamo) = net.start_peer();
        let jump = pass(&net, &dynamo, jump).await.unwrap();
        drop(dynamo);
        let (jumper, mut requests) = net.start_peer();
        let last = *jump.0.entries.last().unwrap();
        let mut its_headers =
            crate::node::sync::jump_once(jump, found(last), &h.node.chain_db, (&net, &jumper))
                .await;
        if last.slot == at.0 {
            net.fetch.lock().decide(|_| None, None);
            assert!(
                requests.try_recv().is_err(),
                "control: nothing certifies it yet"
            );
            let read = WireHeader::read(&headers[1], 0).unwrap();
            let passed = net.header_passed(Some(&jumper), &mut its_headers, &read, &headers[1]);
            passed.await.unwrap();
        }
        net.fetch.lock().decide(|_| None, None);
        assert!(matches!(requests.try_recv(), Ok(Request::Body(_))));
    }
}

fn found(at: FragEntry) -> dugite_network::protocol::chainsync::ChainSyncMessage {
    dugite_network::protocol::chainsync::ChainSyncMessage::MsgIntersectFound {
        point: dugite_network::codec::Point::Specific(at.slot, at.hash),
        tip_slot: at.slot,
        tip_hash: at.hash,
        tip_block_number: at.block_no,
    }
}

/// The jumper offers what the headers of a jump certify once its peer has said that it has them.
#[tokio::test(flavor = "multi_thread")]
async fn a_jumper_offers_after_the_answer_of_its_peer() {
    for accepts in [true, false] {
        let (h, net) = net(100).await;
        let headers = a_claim(&h, Announced::Payments).await;
        let (dynamo, _to_dynamo) = net.start_peer();
        let jump = pass(&net, &dynamo, &headers).await.unwrap();
        let last = *jump.0.entries.last().unwrap();
        let answer = match accepts {
            true => found(last),
            false => dugite_network::protocol::chainsync::ChainSyncMessage::MsgIntersectNotFound {
                tip_slot: last.slot,
                tip_hash: last.hash,
                tip_block_number: last.block_no,
            },
        };
        let (jumper, mut requests) = net.start_peer();
        crate::node::sync::jump_once(jump, answer, &h.node.chain_db, (&net, &jumper)).await;
        net.fetch.lock().decide(|_| None, None);
        let asked = matches!(requests.try_recv(), Ok(Request::Body(_)));
        assert_eq!(asked, accepts);
    }
}

/// (`ExnLeiosTwoCertificationClaims`)
#[tokio::test(flavor = "multi_thread")]
async fn two_claims_for_one_election_are_an_offence() {
    let (h, net) = net(100).await;
    let ours = a_claim(&h, Announced::Payments).await;
    let other = a_claim(&h, Announced::OfSize(900)).await;
    let slot = |header: &[u8]| WireHeader::read(header, 0).unwrap().facts.slot;
    assert_eq!(slot(&ours[0]), slot(&other[0]), "control: one election");
    let (dynamo, _to_dynamo) = net.start_peer();
    let (jumper, _to_jumper) = net.start_peer();
    let (fragment, headers) = pass(&net, &dynamo, &ours).await.unwrap();
    pass(&net, &jumper, &other).await.unwrap();
    let why = net.jumped(&jumper, &headers, &fragment);
    assert!(why.unwrap_err().contains("two endorser blocks of one pool"));
}

/// `minCertificationSlot`: 3 announcement periods of 1 s, 4 s to vote and 7 s to spread.
#[tokio::test(flavor = "multi_thread")]
async fn a_certificate_can_come_after_all_three_periods() {
    let (_h, net) = net(100).await;
    let (_, slots) = net.voting(Utc::now()).await.unwrap();
    assert_eq!(slots, 14);
}

/// The vote is not judged either: its sender did nothing wrong.
#[tokio::test(flavor = "multi_thread")]
async fn a_vote_for_what_we_could_not_judge_is_dropped() {
    let (_h, net) = net(100).await;
    let (peer, _requests) = net.start_peer();
    let mut told_by = Notified::new(peer);
    let (slot, hash) = (SlotNo(1_000_000_000), Hash32::ZERO);
    let announcing_block = Hash32::from_bytes([7; 32]);
    let by = (dugite_primitives::hash::Hash28::ZERO, announcing_block);
    told_by.note(by, LeiosPoint { slot, hash }, &Announcement::NotJudged);
    let vote = LeiosVote {
        announcing_block,
        seat: 0,
        signature: [0; 48],
    };
    let vote = || Notification::Votes(vec![vote.clone()]);
    told_by.notified(vote()).await.unwrap();
    assert!(told(&net).await.is_empty());
    refused(told_by.notified(vote()).await, "second vote");
}

/// After a restart nobody knows that it is certified, and the store could delete it to make room.
/// The block is not read at first, which says nothing of its certificate.
#[tokio::test(flavor = "multi_thread")]
async fn the_certificate_of_what_we_have_is_verified_too() {
    let (mut h, net) = net(100).await;
    let tip = *h.ledger_tip_point().await.hash().unwrap();
    let block = h.next(30, 2, tip, ANNOUNCES).await;
    let block = h.deliver(&block).await;
    let have = fetched();
    let point = LeiosPoint {
        slot: block.slot(),
        ..have.point
    };
    let all = have.transactions.iter().map(|tx| &tx[..]).enumerate();
    let all: Vec<_> = all.collect();
    let _ = net.store.put_body(point, &have.body).unwrap();
    let _ = net.store.put_transactions(point, &all).unwrap();
    assert!(net.store.is_complete(point));
    let next = h
        .next(point.slot.0 + GAP, 3, *block.hash(), CERTIFIES)
        .await;
    let certifying = CertifyingBlock {
        hash: *h.decode(&next).unwrap().hash(),
        announced_by: *block.hash(),
        certifies: point,
    };
    net.judge_certificates(vec![certifying]).await;
    assert!(!net.store.is_certified(point), "it cannot be read");
    h.store(&next).await;
    let blocks = h.node.chain_db.read().await.uncertain_certificates();
    assert_eq!(blocks, [certifying]);
    net.judge_certificates(blocks).await;
    assert!(net.store.is_certified(point));
    let blocks = h.node.chain_db.read().await.uncertain_certificates();
    assert_eq!(blocks, []);
    net.judge_certificates(blocks).await;

    // One of its transactions is damaged on the disk, which its first reader finds.
    let file = format!(
        "db/leios/volatile/{}-{}.eb",
        point.slot.0,
        point.hash.to_hex()
    );
    let file = h.dir.path().join(file);
    let mut bytes = std::fs::read(&file).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(&file, bytes).unwrap();
    let mut asked = Asked::with_an_offer(&net, point, have.body.len() as u32);
    asked.decide(LIMITS);
    assert!(asked.requests.try_recv().is_err(), "control: complete");
    assert_eq!(net.store.closure(point), Ok(None));
    let blocks = h.node.chain_db.read().await.uncertain_certificates();
    assert_eq!(blocks, [certifying]);
    net.judge_certificates(blocks).await;
    asked.decide(LIMITS);
    assert!(matches!(asked.requests.try_recv(), Ok(Request::Body(_))));
    asked.replies.body(point, have.body).await.unwrap();
    let places = asked.transactions().expect("the damaged one");
    let last = have.transactions.len() - 1;
    assert_eq!(places.indices().collect::<Vec<_>>(), [last]);
    let sent = vec![have.transactions[last].clone()];
    let taken = asked.replies.transactions(point, places, sent);
    taken.await.unwrap();
    assert!(net.store.closure(point).unwrap().is_some());
}

/// The chain has a block that announces, and one on it that certifies with `cert`. A peer offers
/// the endorser block, of which no header told us, as after a restart. What the peer is asked for
/// within three seconds.
async fn asked_for_with(cert: Cert) -> (Arc<LeiosNet>, LeiosPoint, Option<Request>) {
    let (mut h, net) = net(100).await;
    let tip = *h.ledger_tip_point().await.hash().unwrap();
    let block = h.next(30, 2, tip, ANNOUNCES).await;
    let block = h.deliver(&block).await;
    let (slot, hash) = (block.slot(), Announced::Payments.announcement().hash);
    let point = LeiosPoint { slot, hash };
    let (peer, mut requests) = net.start_peer();
    {
        let mut fetch = net.fetch.lock();
        fetch.offer_body(peer.run, point, 9, Some(LIMITS));
        fetch.decide(|_| Some(LIMITS), None);
    }
    assert!(requests.try_recv().is_err(), "control: nobody wants it");
    let content = Content {
        cert: Some(cert),
        ..CERTIFIES
    };
    let block = h.next(slot.0 + GAP, 3, *block.hash(), content).await;
    // Only stored: the ledger has no say in this.
    let block = h.store(&block).await;
    assert!(h.is_waiting(&block).await, "control");
    let asked = async {
        tokio::select! {
            () = Arc::clone(&net).run() => None,
            asked = requests.recv() => asked,
            () = tokio::time::sleep(std::time::Duration::from_secs(3)) => None,
        }
    };
    let asked = asked.await;
    (net, point, asked)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_valid_certificate_of_a_stored_block_makes_us_fetch() {
    let (net, point, asked) = asked_for_with(Cert::Valid).await;
    assert!(matches!(asked, Some(Request::Body(at)) if at == point));
    assert!(net.fetch.lock().is_certified(point));
}

/// With such a block a pool would get past the limit for all peers.
#[tokio::test(flavor = "multi_thread")]
async fn a_stored_block_with_an_invalid_certificate_gains_nothing() {
    let (net, point, asked) = asked_for_with(Cert::Bad).await;
    assert!(asked.is_none());
    assert!(!net.fetch.lock().is_certified(point));
}
