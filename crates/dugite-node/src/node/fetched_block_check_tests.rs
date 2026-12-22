//! The BlockFetch client takes only the blocks it asked for.
//!
//! cardano-node compares each block with the header it asked for and ends the
//! connection when they differ (ouroboros-network 2.1.1.0 `BlockFetch/Client.hs`
//! L255-296: `WrongBlock`, `InvalidBody`, `TooFewBlocks`, `TooManyBlocks`). The
//! era is part of that comparison (`blockMatchesHeader`, ouroboros-consensus
//! 5.5.0.0 `HardFork/Combinator/Block.hs` L62-71): the header hash does not cover
//! it, so another peer's honest copy would count as stored already.

use super::connection_lifecycle::PeerFailureKind;
use super::fetch_test_net::{block, chain, Leader, Net, TestBlock, OUR_LEN, SOON, US};
use dugite_network::protocol::blockfetch::BlockFetchMessage::{
    self, MsgBatchDone, MsgBlock, MsgNoBlocks, MsgStartBatch,
};

/// A peer that was asked for the last three of these four blocks in one range.
async fn asked_for_three() -> (Net, Vec<TestBlock>) {
    let mut net = Net::new(OUR_LEN).await;
    let tip = net.ours[OUR_LEN as usize - 1].clone();
    let blocks = chain(Some(&tip), 4, US);
    net.announce(&blocks[0]).await;
    let first = blocks[0].point();
    assert_eq!(net.asked_for(SOON).await, Some((first.clone(), first)));
    // The rest is announced before the first is answered, so it is one range.
    for b in &blocks[1..] {
        net.announce(b).await;
    }
    net.answer(&batch(&blocks[..1])).await;
    assert_eq!(received(&mut net, 1).await, hashes(&blocks[..1]));
    assert_eq!(
        net.asked_for(SOON).await,
        Some((blocks[1].point(), blocks[3].point()))
    );
    (net, blocks)
}

fn batch(blocks: &[TestBlock]) -> Vec<BlockFetchMessage> {
    let mut out = vec![MsgStartBatch];
    out.extend(blocks.iter().map(|b| MsgBlock(b.cbor.clone())));
    out.push(MsgBatchDone);
    out
}

fn hashes(blocks: &[TestBlock]) -> Vec<dugite_primitives::hash::Hash32> {
    blocks.iter().map(TestBlock::hash).collect()
}

async fn received(net: &mut Net, count: usize) -> Vec<dugite_primitives::hash::Hash32> {
    let mut out = Vec::new();
    for _ in 0..count {
        let fetched = tokio::time::timeout(SOON, net.fetched.recv())
            .await
            .expect("the block arrives")
            .unwrap();
        out.push(*fetched.block.hash());
    }
    out
}

/// The peer is reported for a protocol violation, which ends the connection, and
/// none of the range's blocks is handed on to storage.
async fn refused(
    answer: impl FnOnce(&[TestBlock]) -> Vec<BlockFetchMessage>,
) -> (Net, Vec<TestBlock>) {
    let (mut net, blocks) = asked_for_three().await;
    net.answer(&answer(&blocks[1..])).await;
    let failure = tokio::time::timeout(SOON, net.failures.recv())
        .await
        .expect("the peer is reported");
    assert_eq!(failure, Some((net.addr, PeerFailureKind::ProtocolFault)));
    assert!(net.fetched.try_recv().is_err(), "a block was handed on");
    (net, blocks)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_blocks_we_asked_for_are_taken() {
    let (mut net, blocks) = asked_for_three().await;
    net.answer(&batch(&blocks[1..])).await;
    assert_eq!(received(&mut net, 3).await, hashes(&blocks[1..]));
    assert!(net.failures.try_recv().is_err());
}

/// The peer may have left the chain it announced.
#[tokio::test(flavor = "multi_thread")]
async fn no_blocks_is_not_a_violation() {
    let (mut net, blocks) = asked_for_three().await;
    net.answer(&[MsgNoBlocks]).await;
    // The peer is asked again.
    assert_eq!(
        net.asked_for(SOON).await,
        Some((blocks[1].point(), blocks[3].point()))
    );
    assert!(net.failures.try_recv().is_err());
}

/// An honest block with the tag of the next era: the header, and so the hash, is
/// the one we asked for.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_relabelled_with_another_era_is_refused() {
    let (mut net, blocks) = refused(|blocks| {
        let mut relabelled = blocks.to_vec();
        assert_eq!(relabelled[1].cbor[..2], [0x82, 6], "stored as Babbage");
        relabelled[1].cbor[1] = 7;
        let conway =
            dugite_serialization::decode_block_with_byron_epoch_length(&relabelled[1].cbor, 21_600)
                .expect("it decodes as a Conway block");
        assert_eq!(*conway.hash(), blocks[1].hash());
        batch(&relabelled)
    })
    .await;

    // Nothing of it stays behind: the honest blocks come from the next peer.
    net.next_peer(OUR_LEN).await;
    for b in &blocks {
        net.announce(b).await;
    }
    let mut got = Vec::new();
    while got.len() < blocks.len() {
        let (from, to) = net.asked_for(SOON).await.expect("the next peer is asked");
        let at = |p| blocks.iter().position(|b| b.point() == p).unwrap();
        let range = &blocks[at(from)..=at(to)];
        net.answer(&batch(range)).await;
        got.extend(received(&mut net, range.len()).await);
    }
    assert_eq!(got, hashes(&blocks));
    while let Ok((addr, kind)) = net.failures.try_recv() {
        assert_ne!(addr, net.addr, "the next peer is reported: {kind:?}");
    }
}

/// Another block of the same slot, parent and leader.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_we_did_not_ask_for_is_refused() {
    refused(|blocks| {
        let mut other = blocks.to_vec();
        let (asked, parent) = (&blocks[1], blocks[0].hash());
        other[1] = block(
            asked.number(),
            asked.slot(),
            parent,
            Leader { salt: 1, ..US },
        );
        assert_ne!(other[1].hash(), asked.hash());
        batch(&other)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn blocks_in_another_order_are_refused() {
    refused(|blocks| batch(&[blocks[1].clone(), blocks[0].clone(), blocks[2].clone()])).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn too_few_blocks_are_refused() {
    refused(|blocks| batch(&blocks[..2])).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_batch_without_blocks_is_refused() {
    refused(|_| batch(&[])).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn too_many_blocks_are_refused() {
    refused(|blocks| {
        let mut more = blocks.to_vec();
        more.push(blocks[2].clone());
        batch(&more)
    })
    .await;
}
