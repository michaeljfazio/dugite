//! A header or a block under the tag of another era, from a peer over TCP to a real node:
//! its own ChainSync and BlockFetch clients, header checks, ledger and store.
//!
//! The tag is not covered by the header's hash. A copy with a wrong one that is stored
//! counts as the honest block, which is then never fetched. cardano-node stores neither:
//! a header of another era than its slot's is `HardForkEnvelopeErrWrongEra`
//! (ouroboros-consensus 5.5.0.0 `HardFork/Combinator/Ledger.hs` L395-403), a block of
//! another era than its header's fails `blockMatchesHeader`
//! (`HardFork/Combinator/Block.hs` L62-71), and both end the connection.

use super::connection_lifecycle::tests::lifecycle_of;
use super::connection_lifecycle::{ConnectionLifecycleManager, PeerFailureKind};
use super::era_tag_tests::{Harness, EPOCH_LENGTH};
use super::fetch_test_net::{dial, SOON};
use super::header_check_tests::wins;
use super::networking::{NodePeerManager, PeerManagerConfig};
use super::vrf_output_tests::{conway_wire_header, signed_block};
use dugite_network::codec::Point as Wire;
use dugite_network::protocol::blockfetch::{self, BlockFetchMessage};
use dugite_network::protocol::chainsync::{self, ChainSyncMessage};
use dugite_network::MuxChannel;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Era, protocol version, tag of a stored block. A header on the wire has one less.
const CONWAY: (Era, u64, u8) = (Era::Conway, 10, 7);

/// Where the peer's chain lies against ours. It leaves ours at our first block.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Window {
    /// On our tip.
    OnTheTip,
    /// Beside a block of ours in the same epoch.
    SameEpoch,
    /// In the epoch before our tip's, which has just begun.
    EpochBefore,
}

/// A block as a peer serves it.
#[derive(Clone)]
struct Served {
    slot: u64,
    hash: Hash32,
    header: Vec<u8>,
    block: Vec<u8>,
}

impl Served {
    fn wire(&self) -> Wire {
        Wire::Specific(self.slot, *self.hash.as_bytes())
    }

    fn point(&self) -> Point {
        Point::Specific(SlotNo(self.slot), self.hash)
    }
}

/// The block at `position` on `parent` in the first slot from `from` on that the pool wins.
async fn won(h: &Harness, from: u64, position: u64, parent: Hash32) -> Served {
    for slot in from.. {
        let mut won = false;
        let block = signed_block(h, CONWAY, slot, position, parent, |header| {
            won = wins(header);
        })
        .await;
        if won {
            return Served {
                slot,
                hash: *h.decode(&block).expect("it decodes").hash(),
                header: conway_wire_header(&block),
                block,
            };
        }
    }
    unreachable!()
}

/// Serve the headers of `chain`, which leaves the node's at `from`.
async fn serve_headers(mut channel: MuxChannel, from: Wire, chain: Vec<Served>) {
    let last = chain.last().expect("a chain");
    let (tip_slot, tip_hash) = (last.slot, *last.hash.as_bytes());
    let tip_block_number = chain.len() as u64;
    let mut headers = chain.iter();
    let (mut rolled_back, mut waiting) = (false, false);
    while let Ok(message) = channel.recv().await {
        let reply = match chainsync::decode_message(&message).unwrap() {
            ChainSyncMessage::MsgFindIntersect(points) => {
                assert!(points.contains(&from), "the node offers the fork point");
                ChainSyncMessage::MsgIntersectFound {
                    point: from.clone(),
                    tip_slot,
                    tip_hash,
                    tip_block_number,
                }
            }
            ChainSyncMessage::MsgRequestNext if !rolled_back => {
                rolled_back = true;
                ChainSyncMessage::MsgRollBackward {
                    point: from.clone(),
                    tip_slot,
                    tip_hash,
                    tip_block_number,
                }
            }
            ChainSyncMessage::MsgRequestNext => match headers.next() {
                Some(next) => ChainSyncMessage::MsgRollForward {
                    header: next.header.clone(),
                    tip_slot,
                    tip_hash,
                    tip_block_number,
                },
                // One await answers the oldest request; the others stay open.
                None if waiting => continue,
                None => {
                    waiting = true;
                    ChainSyncMessage::MsgAwaitReply
                }
            },
            _ => return,
        };
        if channel
            .send(chainsync::encode_message(&reply))
            .await
            .is_err()
        {
            return;
        }
    }
}

/// Serve every range that the node asks for.
async fn serve_blocks(mut channel: MuxChannel, chain: Vec<Served>) {
    while let Ok(message) = channel.recv().await {
        let BlockFetchMessage::MsgRequestRange { from, to } =
            blockfetch::decode_message(&message).unwrap()
        else {
            return;
        };
        let at = |point: Wire| {
            let found = chain.iter().position(|b| b.wire() == point);
            found.expect("a block of this chain")
        };
        let mut answer = vec![BlockFetchMessage::MsgStartBatch];
        for b in &chain[at(from)..=at(to)] {
            answer.push(BlockFetchMessage::MsgBlock(b.block.clone()));
        }
        answer.push(BlockFetchMessage::MsgBatchDone);
        for message in answer {
            let sent = channel.send(blockfetch::encode_message(&message)).await;
            if sent.is_err() {
                return;
            }
        }
    }
}

/// A node with its connections.
struct Us {
    h: Harness,
    lc: ConnectionLifecycleManager,
    /// Nobody reads the reports; the channel stays open.
    _failures: mpsc::Receiver<(SocketAddr, PeerFailureKind)>,
    fetched: mpsc::Receiver<super::forge_task::ToApply>,
    pm: NodePeerManager,
    /// Where the peers' chain leaves ours.
    fork: Wire,
}

impl Us {
    /// The node, and the honest chain of two blocks that is better than its own.
    async fn new(window: Window) -> (Self, Vec<Served>) {
        let storage = dugite_storage::StorageConfig::default();
        let mut h = Harness::new_with(CONWAY.1, 40, storage).await;
        h.node.consensus.set_strict_verification(true);
        let (slot, hash) = h.bootstrap(CONWAY.0, CONWAY.1).await;
        // The harness puts its pool into the live ledger only. Going back to the fork has to
        // find it too.
        h.node.reanchor_ledger_seq("the state with the pool").await;

        // Ours may take the slots before the peer's first.
        let first = won(&h, slot + 20, 2, hash).await;
        let second = won(&h, first.slot + 1, 3, first.hash).await;
        assert!(second.slot < EPOCH_LENGTH, "control: all in epoch 0");
        let ours = match window {
            Window::OnTheTip => None,
            Window::SameEpoch => Some(won(&h, slot + 1, 2, hash).await),
            Window::EpochBefore => Some(won(&h, EPOCH_LENGTH, 2, hash).await),
        };
        if let Some(ours) = ours {
            assert_ne!(ours.hash, first.hash, "control: a fork");
            h.deliver(&ours.block).await;
            assert_eq!(h.ledger_tip_point().await, ours.point(), "control");
        }
        let epoch = u64::from(window == Window::EpochBefore);
        assert_eq!(h.ledger_epoch().await, epoch, "control");

        let (lc, failures, fetched) = lifecycle_of(&mut h.node);
        let us = Self {
            h,
            lc,
            _failures: failures,
            fetched,
            pm: NodePeerManager::new(PeerManagerConfig::default()),
            fork: Wire::Specific(slot, *hash.as_bytes()),
        };
        (us, vec![first, second])
    }

    /// Connect to a new peer with this chain.
    async fn follow(&mut self, chain: &[Served]) -> SocketAddr {
        let (addr, mut conn) = dial(&mut self.lc, &mut self.pm).await;
        let headers = conn.chainsync_server_channel.take().unwrap();
        let blocks = conn.blockfetch_server_channel.take().unwrap();
        let (from, chain) = (self.fork.clone(), chain.to_vec());
        tokio::spawn(async move {
            let _open = conn;
            tokio::join!(
                serve_headers(headers, from, chain.clone()),
                serve_blocks(blocks, chain)
            );
        });
        addr
    }

    /// Whether the connection to a peer lives, and how many failures it has.
    async fn peer(&mut self, addr: SocketAddr) -> (bool, u32) {
        self.lc.cleanup_dead_connections(&mut self.pm).await;
        let failures = self.pm.inner.get_peer(&addr).unwrap().failure_count;
        (self.lc.has_connection(&addr), failures)
    }

    /// The tips of the ledger and of the store.
    async fn tips(&self) -> [Point; 2] {
        [
            self.h.ledger_tip_point().await,
            self.h.chain_db_tip_point().await,
        ]
    }

    async fn stored(&self, block: &Served) -> Option<Vec<u8>> {
        let db = self.h.node.chain_db.read().await;
        db.get_block(&block.hash).unwrap()
    }

    /// A peer with this chain is disconnected, and nothing it sent gets as far as the
    /// ledger or the store.
    async fn refuses(&mut self, chain: &[Served], case: &str) {
        let before = self.tips().await;
        let addr = self.follow(chain).await;
        let start = Instant::now();
        while self.peer(addr).await.0 {
            assert!(start.elapsed() < SOON, "{case}: still connected");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(self.peer(addr).await, (false, 1), "{case}");
        assert!(self.fetched.try_recv().is_err(), "{case}: a block came");
        assert_eq!(self.tips().await, before, "{case}");
        assert_eq!(self.stored(&chain[0]).await, None, "{case}");
    }

    /// The chain of a peer is adopted, and the peer stays.
    async fn adopts(&mut self, chain: &[Served], case: &str) {
        let tip = chain.last().unwrap().point();
        let addr = self.follow(chain).await;
        let start = Instant::now();
        while self.tips().await != [tip.clone(), tip.clone()] {
            assert!(start.elapsed() < SOON, "{case}: at {:?}", self.tips().await);
            while let Ok(fetched) = self.fetched.try_recv() {
                self.h.node.apply_fetched_block(fetched.fetched()).await;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for b in chain {
            assert_eq!(self.stored(b).await.as_ref(), Some(&b.block), "{case}");
            assert!(!self.h.is_marked_invalid(&b.hash).await, "{case}");
        }
        assert_eq!(self.peer(addr).await, (true, 0), "{case}");
    }
}

/// One peer relabels the first block of its chain, which then differs from its header.
/// The next one relabels the header as well. Both are disconnected with nothing stored,
/// and the honest copies are then taken from another peer.
#[tokio::test(flavor = "multi_thread")]
async fn a_relabelled_copy_does_not_keep_the_honest_one_out() {
    for window in [Window::OnTheTip, Window::SameEpoch, Window::EpochBefore] {
        let (mut us, honest) = Us::new(window).await;
        for other in [CONWAY.2 - 1, CONWAY.2 + 1] {
            let mut liar = honest.clone();
            assert_eq!(liar[0].block[..2], [0x82, CONWAY.2]);
            liar[0].block[1] = other;
            let relabelled = us.h.decode(&liar[0].block).ok();
            assert_eq!(
                relabelled.is_some(),
                other != 8,
                "Dijkstra has another block"
            );
            if let Some(relabelled) = relabelled {
                assert_eq!(*relabelled.hash(), honest[0].hash, "control: the same hash");
            }
            us.refuses(&liar, &format!("{window:?}: block tagged {other}"))
                .await;

            assert_eq!(liar[0].header[..2], [0x82, CONWAY.2 - 1]);
            liar[0].header[1] = other - 1;
            us.refuses(&liar, &format!("{window:?}: both tagged {other}"))
                .await;
        }
        us.adopts(&honest, &format!("{window:?}")).await;
    }
}
