//! The BlockFetch client takes only the blocks it asked for.
//!
//! cardano-node compares each block with the header it asked for and ends the
//! connection when they differ (ouroboros-network 2.1.1.0 `BlockFetch/Client.hs`
//! L253-299: `WrongBlock`, `InvalidBody`, `TooFewBlocks`, `TooManyBlocks`). The
//! era is part of that comparison (`blockMatchesHeader`, ouroboros-consensus
//! 5.5.0.0 `HardFork/Combinator/Block.hs` L62-71): the header hash does not cover
//! it, so another peer's honest copy would count as stored already.

use super::client_error_tests::Log;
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

/// The violation `why` ends the connection and counts a failure. The `good` blocks
/// before it are handed on, as `addFetchedBlock` adds them, and nothing after them. The
/// node has to run on this thread, whose log names the cause.
async fn refused(
    why: &str,
    good: usize,
    answer: impl FnOnce(&[TestBlock]) -> Vec<BlockFetchMessage>,
) -> (Net, Vec<TestBlock>) {
    let (log, _guard) = Log::capture();
    let (mut net, blocks) = asked_for_three().await;
    net.answer(&answer(&blocks[1..])).await;
    let closed = async {
        while net.peer().await.0 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(SOON, closed)
        .await
        .expect("the connection is closed");
    assert_eq!(net.peer().await, (false, 1));
    let causes = log.lines_with("client protocol failed");
    assert_eq!(causes.len(), 1, "{causes:?}");
    for part in ["blockfetch", why] {
        assert!(causes[0].contains(part), "{part}: {}", causes[0]);
    }
    // They are on their way before the connection ends.
    let handed_on: Vec<_> = std::iter::from_fn(|| net.fetched.try_recv().ok())
        .map(|fetched| *fetched.block.hash())
        .collect();
    assert_eq!(handed_on, hashes(&blocks[1..=good]));
    (net, blocks)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_blocks_we_asked_for_are_taken() {
    let (mut net, blocks) = asked_for_three().await;
    net.answer(&batch(&blocks[1..])).await;
    assert_eq!(received(&mut net, 3).await, hashes(&blocks[1..]));
    assert_eq!(net.peer().await, (true, 0));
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
    assert_eq!(net.peer().await, (true, 0));
}

/// An honest block with the tag of the next era: the header, and so the hash, is
/// the one we asked for.
#[tokio::test]
async fn a_block_relabelled_with_another_era_is_refused() {
    let (mut net, blocks) = refused("is of era Conway", 1, |blocks| {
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

    // Nothing of it stays behind: the honest blocks come from the next peer. So do those
    // that were handed on, for the test did not store them.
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
    assert_eq!(net.peer().await, (true, 0), "the next peer is no liar");
}

/// Another block of the same slot, parent and leader.
#[tokio::test]
async fn a_block_we_did_not_ask_for_is_refused() {
    refused("was asked for", 1, |blocks| {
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

/// The header we asked for, with a body that it does not name: `InvalidBody`. The hash
/// is the right one, so the node would take it for the block.
#[tokio::test]
async fn a_block_with_another_body_is_refused() {
    refused("does not match its header", 1, |blocks| {
        let mut other = blocks.to_vec();
        // The last segment, `[]`, in its indefinite form.
        assert_eq!(other[1].cbor.pop(), Some(0x80));
        other[1].cbor.extend([0x9f, 0xff]);
        let decoded =
            dugite_serialization::decode_block_with_byron_epoch_length(&other[1].cbor, 21_600)
                .expect("it decodes");
        assert_eq!(*decoded.hash(), blocks[1].hash());
        batch(&other)
    })
    .await;
}

#[tokio::test]
async fn blocks_in_another_order_are_refused() {
    refused("was asked for", 0, |blocks| {
        batch(&[blocks[1].clone(), blocks[0].clone(), blocks[2].clone()])
    })
    .await;
}

#[tokio::test]
async fn too_few_blocks_are_refused() {
    refused("the batch ended 1 blocks before", 2, |blocks| {
        batch(&blocks[..2])
    })
    .await;
}

#[tokio::test]
async fn a_batch_without_blocks_is_refused() {
    refused("MsgBatchDone", 0, |_| batch(&[])).await;
}

#[tokio::test]
async fn too_many_blocks_are_refused() {
    refused("after the last block of the range", 3, |blocks| {
        let mut more = blocks.to_vec();
        more.push(blocks[2].clone());
        batch(&more)
    })
    .await;
}

/// Our check against real blocks of every era: it must take each block for the
/// header that a cardano-node, or we, send for it.
mod every_era {
    use super::super::connection_lifecycle::tests::has_its_body;
    use super::super::connection_lifecycle::{
        decode_fetched_block, select_fetch_runs, ExpectedBlocks, PendingHeader,
    };
    use super::super::wire_header::WireHeader;
    use dugite_network::protocol::chainsync::server::extract_header_for_chainsync;
    use dugite_primitives::block::Block;
    use dugite_primitives::era::Era;

    const BYRON_EPOCH_SLOTS: u64 = 21_600;

    /// Stored blocks around every era change of preprod up to Conway, in order:
    /// each even one is the last of its era, the odd one after it its child.
    fn era_changes() -> Vec<Vec<u8>> {
        include_str!("../../tests/fixtures/preprod_era_changes/preprod_era_changes.txt")
            .lines()
            .filter(|l| !l.starts_with('#'))
            .map(|l| hex::decode(l.rsplit(' ').next().unwrap()).unwrap())
            .collect()
    }

    /// No chain has a Dijkstra block yet: cardano-node's golden header, and an
    /// empty body.
    fn dijkstra_block() -> Vec<u8> {
        let golden =
            include_str!("../../../dugite-network/tests/fixtures/cardano_node_headers.txt");
        let line = golden.lines().find(|l| l.starts_with("Dijkstra ")).unwrap();
        let wire = hex::decode(line.rsplit(' ').next().unwrap()).unwrap();
        let mut d = minicbor::Decoder::new(&wire);
        d.array().unwrap();
        d.u64().unwrap();
        d.tag().unwrap();
        let header = d.bytes().unwrap();
        [&[0x82, 8, 0x85], header, &[0x80, 0x80, 0xa0, 0x80]].concat()
    }

    /// Stored blocks of an era. A new era needs its own.
    fn blocks_of(era: Era) -> Vec<Vec<u8>> {
        let tagged = |tag: u8| -> Vec<Vec<u8>> {
            era_changes().into_iter().filter(|b| b[1] == tag).collect()
        };
        match era {
            Era::Byron => super::super::block_no_tests::preprod_byron_era(),
            Era::Shelley => tagged(2),
            Era::Allegra => tagged(3),
            Era::Mary => tagged(4),
            Era::Alonzo => tagged(5),
            Era::Babbage => tagged(6),
            Era::Conway => tagged(7),
            Era::Dijkstra => vec![dijkstra_block()],
        }
    }

    /// The header as cardano-node sends it (`dugite-network`'s
    /// `served_header_forms.rs` has its golden files), with the HFC index `index`.
    fn cardano_node_header(era: Era, index: u8, block: &[u8]) -> Vec<u8> {
        let (start, end) = dugite_serialization::block_header_span(block).unwrap();
        let mut wire = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut wire);
        enc.array(2).unwrap().u8(index).unwrap();
        if era == Era::Byron {
            enc.array(2).unwrap().array(2).unwrap();
            enc.u8(block[1]).unwrap().u64(block.len() as u64).unwrap();
        }
        enc.tag(minicbor::data::Tag::new(24)).unwrap();
        enc.bytes(&block[start..end]).unwrap();
        wire
    }

    fn hfc_index(era: Era) -> u8 {
        match era {
            Era::Byron => 0,
            Era::Shelley => 1,
            Era::Allegra => 2,
            Era::Mary => 3,
            Era::Alonzo => 4,
            Era::Babbage => 5,
            Era::Conway => 6,
            Era::Dijkstra => 7,
        }
    }

    /// What the ChainSync client keeps of a header.
    fn pending(header_cbor: Vec<u8>) -> PendingHeader {
        let read = WireHeader::read(&header_cbor, BYRON_EPOCH_SLOTS).expect("the client reads it");
        PendingHeader {
            slot: read.facts.slot,
            hash: read.facts.hash,
            header_cbor,
            body_size: read.body_size(),
            prev_hash: Some(read.facts.prev_hash),
            block_no: None,
            is_ebb: false,
        }
    }

    fn decode(stored: &[u8]) -> Block {
        decode_fetched_block(stored, BYRON_EPOCH_SLOTS).expect("a stored block decodes")
    }

    #[test]
    fn a_block_of_any_era_matches_its_header() {
        let eras: Vec<Era> = (0..).map_while(Era::from_era_index).collect();
        assert_eq!(eras.len(), 8, "a new era goes into this table");
        for era in eras {
            let index = hfc_index(era);
            assert!(!blocks_of(era).is_empty(), "{era:?}");
            for (i, stored) in blocks_of(era).iter().enumerate() {
                let case = format!("{era:?}, block {i}");
                let block = decode(stored);
                assert_eq!(block.era, era, "{case}");
                let theirs = cardano_node_header(era, index, stored);
                let ours = extract_header_for_chainsync(stored).unwrap();
                assert_eq!(hex::encode(&ours), hex::encode(&theirs), "{case}");

                let header = [pending(ours)];
                assert_eq!(header[0].slot, block.slot().0, "{case}");
                assert_eq!(&header[0].hash, block.hash().as_bytes(), "{case}");
                assert_eq!(
                    header[0].prev_hash,
                    Some(*block.prev_hash().as_bytes()),
                    "{case}"
                );
                let mut expected = ExpectedBlocks::new(&header);
                assert!(expected.finish().is_err(), "{case}: nothing came yet");
                expected
                    .check(&block)
                    .unwrap_or_else(|e| panic!("{case}: {e}"));
                expected.finish().unwrap_or_else(|e| panic!("{case}: {e}"));
                // The golden header is not that of the empty body we gave it.
                assert_eq!(has_its_body(&block), era != Era::Dijkstra, "{case}");

                // The same header, said to be of a neighbouring era.
                for other in [index.wrapping_sub(1), index + 1] {
                    let mut relabelled = header[0].clone();
                    relabelled.header_cbor[1] = other;
                    assert!(
                        ExpectedBlocks::new(&[relabelled]).check(&block).is_err(),
                        "{case}, as era index {other}"
                    );
                }
            }
        }
    }

    /// One range over an era change: the last block of an era and the first one of
    /// the next, and all of Byron with the first Shelley block.
    #[test]
    fn a_range_over_an_era_change_is_taken() {
        let changes = era_changes();
        assert_eq!(changes.len(), 12);
        let mut ranges: Vec<Vec<Vec<u8>>> = changes.chunks(2).map(<[_]>::to_vec).collect();
        let mut byron = blocks_of(Era::Byron);
        assert_eq!(byron.last(), changes.first(), "the last Byron block");
        byron.push(changes[1].clone());
        ranges.push(byron);
        for stored in ranges {
            let headers: Vec<PendingHeader> = stored
                .iter()
                .map(|b| pending(extract_header_for_chainsync(b).unwrap()))
                .collect();
            let blocks: Vec<Block> = stored.iter().map(|b| decode(b)).collect();
            let [.., last, first] = &blocks[..] else {
                panic!("two blocks");
            };
            assert_ne!(last.era, first.era);
            let case = format!("{:?} to {:?}", last.era, first.era);
            let runs = select_fetch_runs(&headers, |_| false);
            assert_eq!(runs.len(), 1, "{case}: one range");
            let mut expected = ExpectedBlocks::new(&runs[0]);
            for block in &blocks {
                expected
                    .check(block)
                    .unwrap_or_else(|e| panic!("{case}: {e}"));
            }
            expected.finish().unwrap_or_else(|e| panic!("{case}: {e}"));
        }
    }
}
