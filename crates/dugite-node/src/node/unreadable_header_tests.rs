//! A header that does not decode ends the session, on a node with its own ChainSync and
//! BlockFetch clients.
//!
//! In cardano-node the ChainSync codec decodes each header, by the era it is tagged with
//! (see [`super::wire_header`]), and a failure there ends the connection. That
//! `WireHeader::read` refuses such bytes is tested beside it; here, what becomes of the
//! peer, its chain and its blocks.

use super::client_error_tests::Log;
use super::fetch_test_net::{chain, Net, TestBlock, OUR_LEN, SOON, US};
use super::header_shadow::Finding;
use crate::genesis_peer_state::FragAnchor;
use dugite_network::protocol::blockfetch::BlockFetchMessage::{
    MsgBatchDone, MsgBlock, MsgStartBatch,
};
use dugite_network::protocol::chainsync::ChainSyncMessage;
use std::time::Duration;

/// How the log begins the cause, and how many headers the metrics call malformed: the header
/// is refused, or already the message it comes in.
type Cause = (&'static str, u64);
const UNREADABLE: Cause = ("sent a header that does not decode", 1);
const NO_MESSAGE: Cause = ("ChainSync decode failed", 0);

/// A peer whose first header is followed and its block fetched sends the next one as
/// `spoil` makes it. That ends the connection for `why` with one failure of the peer. The
/// header is in no candidate and no block is asked for. The node has to run on this thread,
/// whose log names the cause.
async fn ends_the_session(
    (cause, malformed): Cause,
    why: &str,
    spoil: impl FnOnce(&TestBlock) -> Vec<u8>,
) {
    let (log, _guard) = Log::capture();
    let mut net = Net::new(OUR_LEN).await;
    let (candidates, metrics, peer) = (net.candidates(), net.metrics(), net.peer_state());
    let addr = net.addr;
    let tip = net.ours[OUR_LEN as usize - 1].clone();
    let blocks = chain(Some(&tip), 2, US);
    let (good, next) = (&blocks[0], &blocks[1]);
    let followed = || -> u64 {
        let all = Finding::ALL.into_iter();
        all.map(|(finding, _)| metrics.chainsync_headers_followed(finding))
            .sum()
    };

    // Control: what the peer sends is followed and fetched.
    net.announce(good).await;
    assert_eq!(
        net.asked_for(SOON).await,
        Some((good.point(), good.point())),
        "control"
    );
    net.answer(&[MsgStartBatch, MsgBlock(good.cbor.clone()), MsgBatchDone])
        .await;
    let fetched = tokio::time::timeout(SOON, net.fetched.recv()).await;
    let fetched = fetched.expect("the block arrives").unwrap();
    assert_eq!(*fetched.block.hash(), good.hash(), "control");
    assert_eq!(net.peer().await, (true, 0), "control");

    let spoilt = spoil(next);
    assert_ne!(spoilt, next.wire_header, "control");
    net.tell(&ChainSyncMessage::MsgRollForward {
        header: spoilt,
        tip_slot: next.slot(),
        tip_hash: *next.hash().as_bytes(),
        tip_block_number: next.number(),
    })
    .await;
    let closed = async {
        while net.peer().await.0 {
            if let Some(candidate) = candidates.read().await.get(&addr) {
                let others = candidate.pending_headers.iter();
                let others = others.filter(|h| h.hash != *good.hash().as_bytes());
                assert_eq!(others.count(), 0, "the header is in the candidate");
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(SOON, closed)
        .await
        .expect("a header that does not decode ends the session");

    assert_eq!(net.peer().await, (false, 1), "one failure of the peer");
    let causes = log.lines_with("client protocol failed");
    assert_eq!(causes.len(), 1, "{causes:?}");
    for part in ["chainsync", cause, why] {
        assert!(causes[0].contains(part), "{part}: {}", causes[0]);
    }
    let counted =
        format!("dugite_chainsync_headers_refused_total{{reason=\"malformed\"}} {malformed}\n");
    assert!(metrics.to_prometheus().contains(&counted), "not {counted}");

    // These two keep what was there while the session ran.
    assert_eq!(
        peer.fragment_snapshot().head(),
        FragAnchor::Point(good.slot(), *good.hash().as_bytes()),
        "the header is in the peer's chain"
    );
    assert_eq!(followed(), 1, "the header was followed");
    let asked = net.asked_for_until_closed().await;
    assert!(asked.is_empty(), "a block was asked for: {asked:?}");
    assert!(net.fetched.try_recv().is_err(), "a block was handed on");
}

/// `[era, #6.24(header)]` with the parts of an honest header changed.
fn wrapped(block: &TestBlock, tag: u64, after: &[u8]) -> Vec<u8> {
    let (era, header) = dugite_serialization::unwrap_wire_header(&block.wire_header).unwrap();
    assert_eq!(era, 5, "tagged Babbage");
    let mut e = minicbor::Encoder::new(Vec::new());
    e.array(2).unwrap().u64(tag).unwrap();
    e.tag(minicbor::data::Tag::new(24)).unwrap();
    e.bytes(&[header, after].concat()).unwrap();
    e.into_writer()
}

/// `trailing bytes in CBOR-in-CBOR`. The block's hash would cover the byte.
#[tokio::test]
async fn a_header_with_a_trailing_byte_ends_the_session() {
    let why = "block header: 1 trailing byte(s)";
    ends_the_session(UNREADABLE, why, |block| wrapped(block, 5, &[0])).await;
}

/// Alonzo's header has two VRF results and another shape. (Conway's has the shape of
/// Babbage's: a wrong tag between those two is refused by the era of the slot.)
#[tokio::test]
async fn a_header_tagged_alonzo_ends_the_session() {
    let why = "shelley header_body: expected array(15), got array(10)";
    ends_the_session(UNREADABLE, why, |block| wrapped(block, 4, &[])).await;
}

/// Byron's envelope is another one, `[0, [[kind, size], #6.24(header)]]`, so the tag alone
/// is refused with the message that carries the header.
#[tokio::test]
async fn a_header_tagged_byron_ends_the_session() {
    let why = "Byron: expected array(2)";
    ends_the_session(NO_MESSAGE, why, |block| wrapped(block, 0, &[])).await;
}

/// The same header in Byron's envelope, as a main block's.
#[tokio::test]
async fn a_header_in_the_envelope_of_byron_ends_the_session() {
    ends_the_session(UNREADABLE, "a malformed Byron header", |block| {
        let (_, header) = dugite_serialization::unwrap_wire_header(&block.wire_header).unwrap();
        let mut e = minicbor::Encoder::new(Vec::new());
        e.array(2).unwrap().u64(0).unwrap();
        e.array(2).unwrap();
        e.array(2).unwrap().u64(1).unwrap().u64(1_000).unwrap();
        e.tag(minicbor::data::Tag::new(24)).unwrap();
        e.bytes(header).unwrap();
        e.into_writer()
    })
    .await;
}
