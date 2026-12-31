//! The ChainSync client compares each peer's chain with the chain we have now, not
//! with the one we had when the session began: Haskell's `intersectsWithCurrentChain`
//! (ouroboros-consensus 5.5.0.0 `ChainSync/Client.hs` L944-993), asked for every
//! header and while a header waits for our chain.

use super::connection_lifecycle::tests::{
    candidate_of, candidates_of, has_candidate, header_shadow_of, in_genesis_state,
    ledger_moved_to, pending_blocks, set_active_slots_and_csj, set_historicity_cutoff,
    show_our_chain, stop_chainsync,
};
use super::connection_lifecycle::PendingHeader;
use super::current_chain::CurrentChainCheck;
use super::forge_clock_tests::{capture_logs, one_log_test_at_a_time};
use super::intersection_tests::{hash, ours, peer_addr, Peer, Us, K};
use super::sync::ChainSyncClientResult;
use crate::csj::{CsjInstruction, CsjRegistry};
use crate::genesis_peer_state::{
    CandidateFragment, FragAnchor, FragEntry, PeerChainState, WithOrigin,
};
use crate::gsm::{GenesisSyncState, GsmSnapshot};
use dugite_ledger::state::header_state::HeaderTip;
use dugite_network::codec::Point as Wire;
use dugite_network::protocol::chainsync::ChainSyncMessage;
use dugite_primitives::block::Point;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

impl Us {
    /// Blocks `1..=len`, one per slot, all volatile, the ledger at the last one.
    fn at(len: u64) -> Self {
        Self::new(len, 0, (len, hash(0, len)))
    }

    /// Store block `n`, in slot `n`. It is adopted if it extends our tip. The sessions
    /// know the header states of our chain, and have not heard of a new ledger tip.
    async fn store(&mut self, n: u64, block: Hash32, parent: Hash32) {
        let mut db = self.db.write().await;
        db.add_block(block, SlotNo(n), BlockNo(n), parent, b"block".to_vec())
            .unwrap();
        db.shown();
        drop(db);
        show_our_chain(&self.lc);
    }

    /// Our own chain goes on up to block `len`.
    async fn grow(&mut self, from: u64, len: u64) {
        for n in from + 1..=len {
            self.store(n, hash(0, n), hash(0, n - 1)).await;
        }
        assert_eq!(self.tip().await, hash(0, len));
    }

    /// Our own chain takes over the peer's blocks after `from` up to `to`. `chain` has
    /// the hashes from block 100 on.
    async fn follow_with(&mut self, chain: &[Hash32], from: u64, to: u64) {
        let at = |n: u64| chain[(n - 100) as usize];
        for n in from + 1..=to {
            self.store(n, at(n), at(n - 1)).await;
        }
        assert_eq!(self.tip().await, at(to));
    }

    /// Switch to a chain that leaves ours after block `fork`: its blocks up to `len`.
    async fn switch(&mut self, fork: u64, len: u64) {
        let on = |n| hash(if n > fork { 7 } else { 0 }, n);
        for n in fork + 1..=len {
            self.store(n, on(n), on(n - 1)).await;
        }
        let mut db = self.db.write().await;
        db.switch_to_fork(&on(len), true).expect("a switch");
        db.shown();
        drop(db);
        show_our_chain(&self.lc);
        assert_eq!(self.tip().await, on(len));
    }

    /// Block `n` is no longer in our store.
    async fn lose(&mut self, block: Hash32) {
        let mut db = self.db.write().await;
        assert!(db.has_block(&block));
        db.remove_volatile_block(&block);
        assert!(!db.has_block(&block));
    }

    async fn tip(&self) -> Hash32 {
        self.db.read().await.get_tip_info().unwrap().1
    }

    fn candidate(&self) -> CandidateFragment {
        self.registry.get(&peer_addr()).unwrap().fragment_snapshot()
    }

    /// Start to follow a peer from our block `at` on. It sends one header per request.
    async fn follow_from(&mut self, at: u64) -> Peer {
        self.follow_from_at(peer_addr(), at).await
    }

    async fn follow_from_at(&mut self, addr: SocketAddr, at: u64) -> Peer {
        let mut peer = self.follow_at(addr);
        peer.tip = 0;
        peer.offer().await;
        peer.found(ours(at), ours(at)).await;
        peer.requested().await;
        peer.roll_back(ours(at)).await;
        peer.requested().await;
        peer
    }
}

impl Peer {
    /// Send headers `from + 1..=to`, one per slot, on top of `parent`.
    async fn headers(&mut self, from: u64, to: u64, mut parent: Hash32) -> Hash32 {
        for n in from + 1..=to {
            parent = Hash32::from_bytes(self.header(n, Some(*parent.as_bytes())).await);
            self.requested().await;
        }
        parent
    }

    /// The client asks for an intersection again; the peer has none.
    async fn has_none(&mut self) {
        self.offer().await;
        self.send(ChainSyncMessage::MsgIntersectNotFound {
            tip_slot: 1,
            tip_hash: [0x77; 32],
            tip_block_number: 1,
        })
        .await;
    }
}

/// Our chain grows until the block where the peer's leaves it is no longer one of
/// our last k or the one before them. The next header has the client ask again. A
/// peer that has none of the new points is left without a failure
/// (`NoMoreIntersection`), another one is followed from there.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_point_that_leaves_our_last_k_blocks_is_looked_for_again() {
    for (has_one, rolls_back) in [(false, false), (true, true), (true, false)] {
        let mut us = Us::at(100);
        let mut peer = us.follow_from(90).await;
        let last = peer.headers(90, 92, hash(0, 90)).await;

        us.grow(100, 90 + K).await;
        let last = peer.headers(92, 93, last).await;

        us.grow(90 + K, 91 + K).await;
        peer.header(94, Some(*last.as_bytes())).await;
        if !has_one {
            peer.has_none().await;
            assert_eq!(
                us.ended().await,
                Ok(ChainSyncClientResult::NoMoreIntersection)
            );
            continue;
        }
        let offer = peer.offer().await;
        assert_eq!(offer.first(), Some(&ours(91 + K)));
        let point = offer[2].clone();
        let Wire::Specific(slot, at) = point else {
            panic!("{point:?}")
        };
        assert_eq!(candidate_of(&us.lc, peer_addr()).await.1, 3, "test setup");
        peer.found(point.clone(), point.clone()).await;
        peer.requested().await;
        assert!(peer.is_silent().await, "one request opens the session");
        // Nothing of the old session is left, also before the first rollback.
        let c = us.candidate();
        assert_eq!((c.anchor, c.len()), (FragAnchor::Point(slot, at), 0));
        assert_eq!(candidate_of(&us.lc, peer_addr()).await, ((slot, at), 0));
        let latest = us.registry.get(&peer_addr()).unwrap().latest_slot();
        assert_eq!(latest, Some(WithOrigin::At(slot)));
        // dugite's server sent no rollback up to 2.8.0.
        if rolls_back {
            peer.roll_back(point).await;
            peer.requested().await;
        }
        let c = us.candidate();
        assert_eq!((c.anchor, c.len()), (FragAnchor::Point(slot, at), 0));
        // Its first header extends the new intersection.
        peer.headers(slot, slot + 2, Hash32::from_bytes(at)).await;
        assert_eq!(us.candidate().len(), 2);
        assert!(us.goes_on().await);
        assert!(has_candidate(&us.lc, peer_addr()).await);
    }
}

/// Our immutable tip passes the intersection before the peer's first message, as in a
/// fast sync. The first rollback, to that point, does not end the session, and the
/// first header has the client look for a new intersection at once: the peer is not
/// left alone for two minutes. One that has none of the new points is.
#[tokio::test(flavor = "multi_thread")]
async fn an_intersection_that_our_immutable_tip_has_passed_is_looked_for_again() {
    for has_one in [false, true] {
        let mut us = Us::new(100, 50, (100, hash(0, 100)));
        let mut peer = us.follow();
        peer.tip = 0;
        peer.offer().await;
        peer.found(ours(85), ours(85)).await;
        peer.requested().await;
        us.make_immutable(90).await;
        peer.roll_back(ours(85)).await;
        peer.requested().await;
        assert!(peer.is_silent().await, "nothing is asked before a header");
        assert!(us.goes_on().await);

        peer.header(86, Some(*hash(0, 85).as_bytes())).await;
        if !has_one {
            peer.has_none().await;
            assert_eq!(
                us.ended().await,
                Ok(ChainSyncClientResult::NoMoreIntersection)
            );
            continue;
        }
        assert_eq!(peer.offer().await.first(), Some(&ours(100)));
        peer.found(ours(95), ours(95)).await;
        peer.requested().await;
        peer.roll_back(ours(95)).await;
        peer.requested().await;
        // The new session does not remember the lost intersection.
        peer.headers(95, 97, hash(0, 95)).await;
        assert_eq!(us.candidate().len(), 2);
        assert!(us.goes_on().await);
        assert!(has_candidate(&us.lc, peer_addr()).await);
    }
}

/// A block is the tip of the ChainDB before the ledger has judged it. Our tip can so
/// go from X to X+1 and back to X. If that copy of X+1 was corrupt it is removed, and
/// a session that has started there in between must ask again: X+1 is not among the
/// headers after its intersection, so its blocks would never connect. That our chain
/// met the peer's at X before the new intersection says nothing about it.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_from_a_block_that_was_thrown_out_looks_for_a_new_intersection() {
    const X: u64 = 90 + K;
    let mut us = Us::at(100);
    let mut peer = us.follow_from(90).await;
    let last = peer.headers(90, 92, hash(0, 90)).await;
    us.grow(100, X).await;
    let last = peer.headers(92, 93, last).await;

    us.grow(X, X + 1).await;
    peer.header(94, Some(*last.as_bytes())).await;
    assert_eq!(peer.offer().await[0], ours(X + 1));
    peer.found(ours(X + 1), ours(X + 1)).await;
    peer.requested().await;
    {
        let mut db = us.db.write().await;
        let x = Point::Specific(SlotNo(X), hash(0, X));
        db.rollback_to_point(&x).unwrap();
        db.remove_volatile_block(&hash(0, X + 1));
    }
    assert_eq!(us.tip().await, hash(0, X), "the tip of the last comparison");

    peer.header(X + 2, Some(*hash(0, X + 1).as_bytes())).await;
    assert_eq!(peer.offer().await[0], ours(X));
    peer.found(ours(X), ours(X + 1)).await;
    peer.requested().await;
    peer.headers(X, X + 2, hash(0, X)).await;
    assert_eq!(us.candidate().len(), 2);
    assert!(us.goes_on().await);
}

/// Our node starts to sync while a peer owes us the new intersection. Its patience runs
/// from then on, though the peer sends nothing that would wake the client.
#[tokio::test(flavor = "multi_thread")]
async fn a_silent_peer_is_given_up_once_our_node_is_syncing() {
    let mut us = Us::at(100);
    // One and a half seconds.
    let states = in_genesis_state(&mut us.lc, GenesisSyncState::CaughtUp, Some((3, 2)));
    let mut peer = us.follow_from(90).await;
    let last = peer.headers(90, 92, hash(0, 90)).await;
    us.grow(100, 91 + K).await;
    peer.header(93, Some(*last.as_bytes())).await;
    peer.offer().await;
    tokio::time::sleep(Duration::from_millis(1_800)).await;
    assert!(us.goes_on().await, "no limit in `CaughtUp`");
    states.send_modify(|now| now.state = GenesisSyncState::Syncing);
    let end = us.ended().await;
    assert!(end.is_err(), "{end:?}");
}

/// The request after a new intersection counts: a client that is stopped then waits
/// for the reply before its `MsgDone`.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_stopped_after_a_new_intersection_waits_for_the_reply() {
    let mut us = Us::at(100);
    let mut peer = us.follow_from(90).await;
    let last = peer.headers(90, 92, hash(0, 90)).await;
    us.grow(100, 91 + K).await;
    peer.header(93, Some(*last.as_bytes())).await;
    let point = peer.offer().await[2].clone();
    peer.found(point.clone(), point.clone()).await;
    peer.requested().await;
    assert!(peer.is_silent().await, "one request opens the session");

    stop_chainsync(&us.lc, peer_addr());
    assert!(peer.is_silent().await, "one reply is owed");
    peer.roll_back(point).await;
    let msg = peer.next().await;
    assert!(matches!(msg, ChainSyncMessage::MsgDone), "{msg:?}");
    assert!(us.goes_on().await, "an end we asked for is not reported");
}

/// The point to which a peer that connects now is asked to jump.
fn next_jump(csj: &CsjRegistry) -> Option<(u64, [u8; 32])> {
    let new = "192.0.2.99:3001".parse().unwrap();
    let its_client = csj.register(new, false, WithOrigin::Origin);
    let instruction = csj.next_instruction(&new);
    csj.unregister(&new, &its_client);
    match instruction {
        CsjInstruction::Jump(jump) => jump.tip_point(),
        other => panic!("{other:?}"),
    }
}

/// The dynamo keeps its place across a new intersection and a rollback, and the
/// jumps that it starts go no further than its chain does (`updateJumpInfoSTM`,
/// `Client.hs` L1154, L1618). Before, they went to its last header, which is gone.
#[tokio::test(flavor = "multi_thread")]
async fn the_dynamo_offers_no_jump_to_a_header_that_is_gone() {
    let mut us = Us::at(100);
    in_genesis_state(&mut us.lc, GenesisSyncState::Syncing, None);
    let csj = CsjRegistry::new(true, 1_000);
    set_active_slots_and_csj(&mut us.lc, (1, 20), csj.clone());
    let mut peer = us.follow_from(90).await;
    let b91 = peer.headers(90, 91, hash(0, 90)).await;
    let last = peer.headers(91, 93, b91).await;
    assert_eq!(next_jump(&csj), Some((93, *last.as_bytes())));
    let back = (91, *b91.as_bytes());
    peer.roll_back(Wire::Specific(back.0, back.1)).await;
    peer.requested().await;
    assert_eq!(next_jump(&csj), Some(back));

    us.grow(100, 91 + K).await;
    peer.header(92, Some(back.1)).await;
    let point = peer.offer().await[2].clone();
    let Wire::Specific(slot, at) = point else {
        panic!("{point:?}")
    };
    peer.found(point.clone(), point.clone()).await;
    peer.requested().await;
    assert_eq!(csj.role_of(&peer_addr()), Some("dynamo"));
    assert_eq!(next_jump(&csj), Some((slot, at)));
    peer.roll_back(point).await;
    peer.requested().await;
    let last = peer.headers(slot, slot + 2, Hash32::from_bytes(at)).await;
    assert_eq!(csj.role_of(&peer_addr()), Some("dynamo"));
    assert_eq!(next_jump(&csj), Some((slot + 2, *last.as_bytes())));
}

/// Before the dynamo's first message, a jump goes to the intersection (`Client.hs`
/// L1154).
#[tokio::test(flavor = "multi_thread")]
async fn a_jump_before_the_first_header_goes_to_the_intersection() {
    let mut us = Us::at(100);
    in_genesis_state(&mut us.lc, GenesisSyncState::Syncing, None);
    let csj = CsjRegistry::new(true, 1_000);
    set_active_slots_and_csj(&mut us.lc, (1, 20), csj.clone());
    let mut peer = us.follow();
    peer.offer().await;
    peer.found(ours(90), ours(90)).await;
    peer.requested().await;
    assert_eq!(next_jump(&csj), Some((90, *hash(0, 90).as_bytes())));
}

/// An objector keeps its place across a new intersection too, until its server rolls
/// back before the point that it disputes (`onRollBackward`, `Jumping.hs` L527-541).
/// It is followed further either way.
#[tokio::test(flavor = "multi_thread")]
async fn an_objector_is_followed_from_a_new_intersection() {
    let mut us = Us::at(100);
    in_genesis_state(&mut us.lc, GenesisSyncState::Syncing, None);
    let csj = CsjRegistry::new(true, 1_000);
    set_active_slots_and_csj(&mut us.lc, (1, 20), csj.clone());
    // The dynamo has block 150 right after our block 90.
    let dynamo = "192.0.2.18:3001".parse().unwrap();
    csj.register(dynamo, false, WithOrigin::At(90));
    let mut its_chain = CandidateFragment::new(FragAnchor::Point(90, *hash(0, 90).as_bytes()));
    its_chain.entries.push_back(FragEntry {
        slot: 150,
        hash: [0x33; 32],
        block_no: 91,
    });
    csj.update_jump_info(&dynamo, its_chain, Default::default(), FragAnchor::Origin);

    let mut peer = us.follow();
    peer.tip = 0;
    peer.offer().await;
    peer.found(ours(90), ours(90)).await;
    assert_eq!(peer.offer().await, [Wire::Specific(150, [0x33; 32])]);
    peer.send(ChainSyncMessage::MsgIntersectNotFound {
        tip_slot: 1,
        tip_hash: [0x77; 32],
        tip_block_number: 1,
    })
    .await;
    assert_eq!(peer.offer().await, [ours(90)], "the last point they share");
    peer.found(ours(90), ours(90)).await;
    assert_eq!(peer.offer().await[0], ours(100), "it streams from here on");
    peer.found(ours(90), ours(90)).await;
    peer.requested().await;
    assert_eq!(csj.role_of(&peer_addr()), Some("objector"));

    let last = peer.headers(90, 92, hash(0, 90)).await;
    us.grow(100, 91 + K).await;
    peer.header(93, Some(*last.as_bytes())).await;
    let point = peer.offer().await[2].clone();
    let Wire::Specific(slot, at) = point else {
        panic!("{point:?}")
    };
    peer.found(point.clone(), point.clone()).await;
    peer.requested().await;
    assert_eq!(csj.role_of(&peer_addr()), Some("objector"));
    peer.roll_back(point).await;
    peer.requested().await;
    assert_eq!(csj.role_of(&peer_addr()), Some("disengaged"));
    peer.headers(slot, slot + 2, Hash32::from_bytes(at)).await;
    assert!(us.goes_on().await);
    assert_eq!(csj.role_of(&dynamo), Some("dynamo"));
}

/// We leave the block where the session began for a sibling. The chains still meet a
/// few blocks earlier, and the session goes on, until that point is too old as well.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_to_a_sibling_of_the_intersection_keeps_the_session() {
    let mut us = Us::at(100);
    let mut peer = us.follow_from(100).await;
    let last = peer.headers(100, 101, hash(0, 100)).await;
    us.switch(98, 98 + K).await;
    let last = peer.headers(101, 103, last).await;
    assert_eq!(us.candidate().len(), 3);

    let next = 99 + K;
    us.store(next, hash(7, next), hash(7, next - 1)).await;
    assert_eq!(us.tip().await, hash(7, next));
    peer.header(104, Some(*last.as_bytes())).await;
    peer.has_none().await;
    assert_eq!(
        us.ended().await,
        Ok(ChainSyncClientResult::NoMoreIntersection)
    );
}

/// A header past the forecast range waits for our chain. When that moves away from
/// the peer's, the client notices at once and asks the peer again.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_while_a_header_waits_is_noticed() {
    let mut us = Us::with_forecast_range(100, 0, (100, hash(0, 100)), 100);
    let mut peer = us.follow_from(90).await;
    // Its chain stays the better one.
    let last = peer.headers(90, 140, hash(0, 90)).await;
    peer.header_in_slot(141, 5_000, Some(*last.as_bytes()))
        .await;

    // Still within our last k blocks: it goes on waiting.
    us.grow(100, 90 + K).await;
    ledger_moved_to(&us.lc, 90 + K);
    assert!(us.goes_on().await);
    assert_eq!(us.candidate().len(), 50, "the last header waits");

    us.grow(90 + K, 91 + K).await;
    ledger_moved_to(&us.lc, 91 + K);
    peer.has_none().await;
    assert_eq!(
        us.ended().await,
        Ok(ChainSyncClientResult::NoMoreIntersection)
    );
}

/// Our ledger comes to the block where a session began, and with that the wait of its
/// first header ends. By then the store is so far ahead that our chain has left the
/// peer's, and it is busy: the wait ends before the client has compared the chains. It
/// still compares them.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_that_ends_the_wait_is_noticed() {
    let mut us = Us::new(100, 0, (80, hash(0, 80)));
    let mut peer = us.follow_from(90).await;
    peer.header(91, Some(*hash(0, 90).as_bytes())).await;
    assert!(us.goes_on().await);
    assert_eq!(us.candidate().len(), 0, "the header waits");

    let up_to_90 = (50..=90).map(|n| HeaderTip {
        slot: SlotNo(n),
        hash: hash(0, n),
        block_no: BlockNo(n),
    });
    let up_to_90: Vec<_> = up_to_90.collect();
    let mut db = us.db.write().await;
    for n in 101..=91 + K {
        let parent = hash(0, n - 1);
        db.add_block(hash(0, n), SlotNo(n), BlockNo(n), parent, b"block".to_vec())
            .unwrap();
    }
    db.shown();
    header_shadow_of(&us.lc).show_chain(&up_to_90);
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(db);
    peer.has_none().await;
    let end = Ok(ChainSyncClientResult::NoMoreIntersection);
    assert_eq!(us.ended().await, end);
}

fn check_on(
    us: &Us,
    peer: Arc<PeerChainState>,
    gsm: tokio::sync::watch::Receiver<GsmSnapshot>,
) -> CurrentChainCheck {
    CurrentChainCheck::new(peer_addr(), Default::default(), us.db.clone(), peer, gsm, K)
}

/// A candidate that starts at a block we do not store any more does not meet our
/// chain: that block is older than our volatile ones.
#[tokio::test]
async fn a_candidate_from_a_block_that_is_gone_does_not_meet_our_chain() {
    let us = Us::at(100);
    let snapshot = GsmSnapshot {
        state: GenesisSyncState::CaughtUp,
        loe_slot: None,
        genesis_mode: true,
    };
    for (at, meets) in [(hash(0, 90), true), (hash(9, 90), false)] {
        let peer = us
            .registry
            .register(peer_addr(), FragAnchor::Point(90, *at.as_bytes()));
        let gsm = tokio::sync::watch::channel(snapshot).1;
        let mut check = check_on(&us, peer, gsm);
        assert_eq!(check.intersects().await, meets);
    }
    // At one tip of ours it is asked once, but again for a new intersection.
    let peer = us
        .registry
        .register(peer_addr(), FragAnchor::Point(90, *hash(0, 90).as_bytes()));
    let gsm = tokio::sync::watch::channel(snapshot).1;
    let mut check = check_on(&us, peer.clone(), gsm);
    assert!(check.intersects().await);
    peer.set_anchor(FragAnchor::Point(90, *hash(9, 90).as_bytes()));
    assert!(check.intersects().await);
    check.start_again();
    assert!(!check.intersects().await);
}

/// Our chain is the visible one, as cardano-node's is: blocks that are selected and not
/// validated yet may still turn out invalid, and end no session.
#[tokio::test(start_paused = true)]
async fn a_block_counts_as_ours_once_it_is_validated() {
    let us = Us::at(100);
    let snapshot = GsmSnapshot {
        state: GenesisSyncState::CaughtUp,
        loe_slot: None,
        genesis_mode: true,
    };
    let at = FragAnchor::Point(90, *hash(0, 90).as_bytes());
    let peer = us.registry.register(peer_addr(), at);
    let gsm = tokio::sync::watch::channel(snapshot).1;
    let mut check = check_on(&us, peer.clone(), gsm.clone());
    assert!(check.intersects().await);
    let mut db = us.db.write().await;
    for n in 101..=91 + K {
        let (block, parent) = (hash(0, n), hash(0, n - 1));
        db.add_block(block, SlotNo(n), BlockNo(n), parent, b"block".to_vec())
            .unwrap();
    }
    assert_eq!(db.get_tip_info().unwrap().1, hash(0, 91 + K), "control");
    drop(db);
    assert!(check.intersects().await);
    assert!(check_on(&us, peer, gsm).intersects().await);
    {
        let ended = check.no_longer_intersects();
        tokio::pin!(ended);
        let soon = Duration::from_millis(100);
        assert!(tokio::time::timeout(soon, &mut ended).await.is_err());
        us.db.write().await.shown();
        let ended = futures::poll!(ended);
        assert!(ended.is_ready(), "it is woken, and does not wait to look");
    }
    assert!(!check.intersects().await);
}

/// The peer's patience does not run while its header waits for our chain. When our
/// chain ends that wait it runs again, also while the peer looks for the new
/// intersection: a peer that is silent then is disconnected, before it has answered
/// if it takes too long.
#[tokio::test(flavor = "multi_thread")]
async fn the_limit_on_patience_runs_on_after_a_wait_that_our_chain_ends() {
    for (slow, silent) in [(false, false), (true, false), (false, true)] {
        let mut us = Us::with_forecast_range(100, 0, (100, hash(0, 100)), 100);
        // One and a half seconds of silence.
        in_genesis_state(&mut us.lc, GenesisSyncState::Syncing, Some((3, 2)));
        let mut peer = us.follow_from(90).await;
        let last = peer.headers(90, 140, hash(0, 90)).await;
        peer.header_in_slot(141, 5_000, Some(*last.as_bytes()))
            .await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(us.goes_on().await, "patience must not run in the wait");

        us.grow(100, 91 + K).await;
        ledger_moved_to(&us.lc, 91 + K);
        let offer = peer.offer().await;
        if silent {
            let end = us.ended().await;
            assert!(end.is_err(), "{end:?}");
            continue;
        }
        if slow {
            tokio::time::sleep(Duration::from_millis(1_200)).await;
        }
        peer.found(offer[0].clone(), offer[0].clone()).await;
        peer.requested().await;
        let start = Instant::now();
        if !slow {
            assert!(us.goes_on().await, "the wait was not the peer's");
        }
        let end = us.ended().await;
        assert!(end.is_err(), "{end:?}");
        if slow {
            assert!(start.elapsed() < Duration::from_secs(1), "it ran on");
        }
    }
}

/// The replies to the requests on their way are collected before the client asks for
/// an intersection, all of them and no more. Asked to stop meanwhile, it ends there.
#[tokio::test(flavor = "multi_thread")]
async fn the_replies_on_their_way_are_collected_first() {
    const DEPTH: usize = 9;
    for stop in [false, true] {
        let mut us = Us::at(100);
        let mut peer = us.follow_from(90).await;
        peer.tip = 91 + DEPTH as u64;
        let mut last = Some(peer.header(91, Some(*hash(0, 90).as_bytes())).await);
        for _ in 0..DEPTH {
            peer.requested().await;
        }
        us.grow(100, 91 + K).await;
        for n in 92..92 + DEPTH as u64 - 1 {
            last = Some(peer.header(n, last).await);
        }
        peer.send(ChainSyncMessage::MsgAwaitReply).await;
        assert!(peer.is_silent().await, "one reply is owed");
        if stop {
            stop_chainsync(&us.lc, peer_addr());
            assert!(us.goes_on().await, "it collects the last reply too");
        }
        peer.header(91 + DEPTH as u64, last).await;
        if stop {
            let msg = peer.next().await;
            assert!(matches!(msg, ChainSyncMessage::MsgDone), "{msg:?}");
            assert!(us.goes_on().await, "an end we asked for is not reported");
        } else {
            peer.has_none().await;
            let end = Ok(ChainSyncClientResult::NoMoreIntersection);
            assert_eq!(us.ended().await, end);
        }
    }
}

/// The peer's patience runs while those replies come, and none of them adds to it: a
/// peer cannot hold its candidate where it is by answering slowly. `MsgAwaitReply`
/// stops it until the client goes on from the new intersection, and counts as at any
/// other time: the peer is idle, and refused if our chain is old.
///
/// The bucket runs in real time from the peer's first header on, so a case that expects
/// the peer to stay must not have its own set-up inside that time: on a loaded machine
/// the nine requests, our chain's growth and the second header took more than the one
/// and a half seconds, and the session ended, rightly, before `MsgAwaitReply` arrived.
/// That case is `Syncing` only once the peer is idle. The bucket is then full and
/// stopped, and the test's speed decides nothing: without the stop it would run dry
/// during the replies that follow.
#[tokio::test(flavor = "multi_thread")]
async fn slow_replies_on_their_way_use_up_the_patience() {
    use GenesisSyncState::{CaughtUp, PreSyncing, Syncing};
    const DEPTH: u64 = 9;
    for (before, then, awaits, stays) in [
        (Syncing, Syncing, false, false),
        (CaughtUp, Syncing, false, false),
        (CaughtUp, CaughtUp, false, true),
        (Syncing, Syncing, true, true),
        (CaughtUp, PreSyncing, true, false),
    ] {
        let case = format!("{before:?} {then:?} {awaits}");
        let mut us = Us::at(100);
        let syncing_once_idle = awaits && before == Syncing;
        let first = if syncing_once_idle { CaughtUp } else { before };
        // One and a half seconds.
        let states = in_genesis_state(&mut us.lc, first, Some((3, 2)));
        if then == PreSyncing {
            set_historicity_cutoff(&mut us.lc, 100);
        }
        let mut peer = us.follow_from(90).await;
        peer.tip = 91 + DEPTH;
        let mut last = Some(peer.header(91, Some(*hash(0, 90).as_bytes())).await);
        for _ in 0..DEPTH {
            peer.requested().await;
        }
        us.grow(100, 91 + K).await;
        last = Some(peer.header(92, last).await);
        tokio::time::sleep(Duration::from_millis(100)).await;
        if !syncing_once_idle {
            states.send_modify(|now| now.state = then);
        }
        if awaits {
            peer.send(ChainSyncMessage::MsgAwaitReply).await;
        }
        if syncing_once_idle {
            // The client marks the peer idle and stops the bucket in one step, and
            // looks at the state again only when it waits for the next reply.
            let state = us.registry.get(&peer_addr()).unwrap();
            let idle = async {
                while !state.is_idling() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            // Only so that a client that never gets there fails the test.
            let idle = tokio::time::timeout(Duration::from_secs(60), idle).await;
            assert!(idle.is_ok(), "{case}: the peer is not idle");
            states.send_modify(|now| now.state = then);
        }
        let trickle = async {
            for n in 93..=91 + DEPTH {
                tokio::time::sleep(Duration::from_millis(300)).await;
                last = Some(peer.header(n, last).await);
            }
            peer.offer_unless_gone().await
        };
        let (end, offer) = tokio::select! {
            end = us.ended() => (Some(end), vec![]),
            offer = trickle => (None, offer),
        };
        assert_eq!(end.is_none(), stays, "{case}: {end:?}");
        if let Some(end) = end {
            assert!(end.is_err(), "{case}: {end:?}");
        } else {
            let idle = us.registry.get(&peer_addr()).unwrap().is_idling();
            assert_eq!(idle, awaits, "{case}");
            if then == Syncing {
                // `nextStep` resumes the bucket, before the first message.
                peer.found(offer[0].clone(), offer[0].clone()).await;
                peer.requested().await;
                let end = us.ended().await;
                assert!(end.is_err(), "{case}: {end:?}");
            }
        }
    }
}

/// A peer at its tip is idle until its next header arrives, also when that one waits
/// for our ledger.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_whose_header_waits_is_not_idle() {
    let mut us = Us::with_forecast_range(100, 0, (100, hash(0, 100)), 100);
    let mut peer = us.follow_from(100).await;
    let state = us.registry.get(&peer_addr()).unwrap();
    // One block ahead of us: a peer that is not better is not waited for.
    let last = peer.headers(100, 101, hash(0, 100)).await;
    peer.send(ChainSyncMessage::MsgAwaitReply).await;
    assert!(us.goes_on().await);
    assert!(state.is_idling());
    peer.header_in_slot(102, 5_000, Some(*last.as_bytes()))
        .await;
    assert!(us.goes_on().await);
    assert_eq!(us.candidate().len(), 1, "the last header waits");
    assert!(!state.is_idling());
    assert_eq!(state.latest_slot(), Some(WithOrigin::At(5_000)));
}

/// While `Syncing` a sparse peer's next header lies past the forecast range. It waits
/// for our ledger, which waits for the peers to agree. The density rule knows its slot
/// already: it disconnects this peer, and our chain can
/// follow the honest one.
#[tokio::test(flavor = "multi_thread")]
async fn a_sparse_peer_whose_header_waits_is_disconnected_for_its_density() {
    let honest = "192.0.2.18:3001".parse().unwrap();
    let mut us = Us::with_forecast_range(100, 0, (100, hash(0, 100)), 100);
    let states = in_genesis_state(&mut us.lc, GenesisSyncState::Syncing, None);
    let mut sparse_peer = us.follow_from(100).await;
    let parent = Some(*hash(0, 100).as_bytes());
    let last = sparse_peer.header_in_slot(101, 110, parent).await;
    sparse_peer.requested().await;
    sparse_peer.header_in_slot(102, 5_000, Some(last)).await;
    let mut honest_peer = us.follow_from_at(honest, 100).await;
    let head = honest_peer.headers(100, 145, hash(0, 100)).await;
    assert!(us.goes_on().await, "both are followed");
    assert_eq!(us.candidate().len(), 1, "the last header waits");

    let dir = tempfile::tempdir().unwrap();
    let config = crate::gsm::GsmConfig {
        min_active_blp: 1,
        gdd_rate_limit_ms: 10,
        security_param_k: K,
        marker_path: dir.path().join("marker"),
        ..Default::default()
    };
    let params = dugite_consensus::EraParams {
        epoch_size: 10_000,
        slot_length_ms: 1_000,
        safe_zone: 2_000,
        genesis_window: 60,
    };
    let history = dugite_consensus::EraHistory::from_genesis(params.clone(), params, 0);
    let loe = Arc::new(arc_swap::ArcSwap::from_pointee(
        dugite_consensus::loe::LoeState::Disabled,
    ));
    let (events, event_rx) = tokio::sync::mpsc::channel(16);
    let (action_tx, mut actions) = tokio::sync::mpsc::channel(16);
    let governor = tokio::spawn(crate::gsm::run_gsm_actor(
        config,
        true,
        us.registry.clone(),
        us.db.clone(),
        crate::node::plausible_candidate::OurChain {
            chain_db: us.db.clone(),
            candidates: candidates_of(&us.lc),
            k: K,
        },
        Arc::new(tokio::sync::RwLock::new(history)),
        loe.clone(),
        Arc::new(crate::gsm::ReselectSignal::default()),
        Some(200_000),
        event_rx,
        states,
        action_tx,
    ));
    let status = crate::gsm::GsmEvent::SyncStatus {
        active_blp_count: 2,
        selection_block_no: 100,
        selection_hash: None,
        tip_age_secs: 200_000,
    };
    events.send(status).await.unwrap();
    let cut = tokio::time::timeout(Duration::from_secs(5), actions.recv()).await;
    let crate::gsm::GddAction::DisconnectPeer(addr, _) = cut.expect("one is cut").unwrap();
    assert_eq!(addr, peer_addr());
    let followed = tokio::time::timeout(Duration::from_secs(5), async {
        while loe.load().fragment_tip().map(|p| p.hash) != Some(*head.as_bytes()) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    followed
        .await
        .expect("our chain can follow the honest peer");
    assert!(actions.try_recv().is_err(), "the honest peer stays");
    governor.abort();
}

/// More than k blocks after the last jump, the dynamo's next header lies past the
/// forecast range. It waits for our ledger, which goes at most k blocks past the chain
/// that all peers share. So the jumper is asked right away to jump to the dynamo's last
/// checked header (`rollForward`, `Client.hs` L1502), and our ledger can go on to there.
#[tokio::test(flavor = "multi_thread")]
async fn a_header_that_waits_has_the_jumpers_follow() {
    const RANGE: u64 = 4 * K;
    const LAST: u64 = 100 + 2 * K;
    let mut us = Us::with_forecast_range(100, 0, (100, hash(0, 100)), RANGE);
    in_genesis_state(&mut us.lc, GenesisSyncState::Syncing, None);
    let csj = CsjRegistry::new(true, 2 * K);
    set_active_slots_and_csj(&mut us.lc, (1, 20), csj.clone());
    let mut dynamo = us.follow_from(100).await;
    let its_addr = "192.0.2.18:3001".parse().unwrap();
    let mut jumper = us.follow_at(its_addr);
    jumper.offer().await;
    jumper.found(ours(100), ours(100)).await;
    assert_eq!(jumper.offer().await, [ours(100)]);
    jumper.found(ours(100), ours(100)).await;
    let mut chain = vec![hash(0, 100)];
    for n in 101..=LAST {
        let parent = *chain.last().unwrap();
        chain.push(dynamo.headers(n - 1, n, parent).await);
    }
    let last = *chain.last().unwrap().as_bytes();
    assert!(jumper.is_silent().await, "no jump is due");
    let waits = dynamo
        .header_in_slot(LAST + 1, LAST + RANGE, Some(last))
        .await;

    let point = Wire::Specific(LAST, last);
    assert_eq!(jumper.offer().await, std::slice::from_ref(&point));
    jumper.found(point.clone(), point).await;
    assert!(jumper.is_silent().await);
    let from = (100, *hash(0, 100).as_bytes());
    let peers: Vec<_> = us
        .registry
        .all()
        .iter()
        .map(|(addr, state)| (*addr, state.fragment_snapshot()))
        .collect();
    let shared = crate::genesis_governor::shared_candidate_prefix(Some(from), &peers);
    assert_eq!(shared.prefix.last().map(|p| p.hash), Some(last));

    // As far as our ledger could go without the jump, and as far as it can now.
    us.follow_with(&chain, 100, 100 + K).await;
    ledger_moved_to(&us.lc, 100 + K);
    assert!(dynamo.is_silent().await, "the header still waits");
    us.follow_with(&chain, 100 + K, LAST).await;
    ledger_moved_to(&us.lc, LAST);
    dynamo.requested().await;
    let its_head = us.candidate().head();
    assert_eq!(its_head, FragAnchor::Point(LAST + RANGE, waits));
    assert_eq!(csj.role_of(&peer_addr()), Some("dynamo"));
    assert_eq!(csj.role_of(&its_addr), Some("jumper-happy"));
}

/// The headers of a chain that we follow too: the last k blocks and what is ahead of
/// us, however long it gets. While `Syncing` the density governor does the trimming.
#[tokio::test(flavor = "multi_thread")]
async fn the_header_list_of_a_peer_does_not_grow_with_the_chain() {
    const AHEAD: u64 = 5;
    for state in [
        GenesisSyncState::CaughtUp,
        GenesisSyncState::PreSyncing,
        GenesisSyncState::Syncing,
    ] {
        let mut us = Us::at(100);
        in_genesis_state(&mut us.lc, state, None);
        let mut peer = us.follow_from(100).await;
        let mut chain = vec![hash(0, 100)];
        for n in 101..=400 {
            let parent = *chain.last().unwrap();
            chain.push(peer.headers(n - 1, n, parent).await);
            if n > 100 + AHEAD {
                let i = (n - AHEAD - 100) as usize;
                us.store(n - AHEAD, chain[i], chain[i - 1]).await;
            }
            let c = us.candidate();
            let all = n - 100;
            let len = if state == GenesisSyncState::Syncing {
                all
            } else {
                // Our tip was one block back when the header came.
                all.min(K + AHEAD + 1)
            };
            assert_eq!(c.len() as u64, len, "{state:?} {n}");
            let before = (n - len - 100) as usize;
            let anchor = FragAnchor::Point(n - len, *chain[before].as_bytes());
            assert_eq!(c.anchor, anchor, "{state:?} {n}");
        }
        assert!(us.goes_on().await, "{state:?}");
    }
}

/// The peer rolls back to a header of its own that is older than our last k blocks.
/// We could not switch to what follows, so its next header has the client ask again.
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_before_our_last_k_blocks_is_noticed() {
    let mut us = Us::at(100);
    let mut peer = us.follow_from(100).await;
    let mut chain = vec![hash(0, 100)];
    for n in 101..=200 {
        let parent = *chain.last().unwrap();
        chain.push(peer.headers(n - 1, n, parent).await);
        us.store(n, *chain.last().unwrap(), parent).await;
    }
    peer.headers(200, 201, *chain.last().unwrap()).await;
    let back = *chain[55].as_bytes();
    assert!(us.candidate().position(155, &back).is_none(), "test setup");
    peer.roll_back(Wire::Specific(155, back)).await;
    peer.requested().await;
    peer.header_in_slot(156, 210, Some(back)).await;
    peer.has_none().await;
    let end = Ok(ChainSyncClientResult::NoMoreIntersection);
    assert_eq!(us.ended().await, end);
}

/// Our chain left the peer's some blocks ago. The list keeps the last k blocks of
/// OUR chain: the more of them come after the fork, the fewer of the shared ones.
#[tokio::test(flavor = "multi_thread")]
async fn the_header_list_of_a_peer_on_a_fork_starts_before_our_last_k_blocks() {
    let mut us = Us::at(100);
    let mut peer = us.follow_from(100).await;
    let mut chain = vec![hash(0, 100)];
    for n in 101..=200 {
        let parent = *chain.last().unwrap();
        chain.push(peer.headers(n - 1, n, parent).await);
        us.store(n, *chain.last().unwrap(), parent).await;
    }
    // Fifteen blocks of ours after the last one we share, 190.
    let mut parent = chain[90];
    let mut db = us.db.write().await;
    for n in 191..=205 {
        db.add_block(hash(7, n), SlotNo(n), BlockNo(n), parent, b"block".to_vec())
            .unwrap();
        parent = hash(7, n);
    }
    db.switch_to_fork(&parent, true).expect("a switch");
    db.shown();
    drop(db);
    assert_eq!(us.tip().await, hash(7, 205));

    peer.headers(200, 201, *chain.last().unwrap()).await;
    let c = us.candidate();
    let oldest = 205 - K;
    let anchor = FragAnchor::Point(oldest, *chain[(oldest - 100) as usize].as_bytes());
    assert_eq!((c.anchor, c.len() as u64), (anchor, 201 - oldest));
    assert!(us.goes_on().await);
}

/// The most that a peer can have us hold: a header in every slot, from the block
/// before our last k to the end of the forecast range of our tip, which is on its chain.
#[tokio::test(flavor = "multi_thread")]
async fn the_longest_list_has_a_header_in_every_slot_up_to_the_forecast_range() {
    const RANGE: u64 = 150;
    assert_eq!(std::mem::size_of::<FragEntry>(), 48);
    const START: u64 = 100 - K;
    let mut us = Us::with_forecast_range(START, 0, (START, hash(0, START)), RANGE);
    let mut peer = us.follow_from(START).await;
    let mut last = hash(0, START);
    for n in START + 1..=100 {
        let parent = last;
        last = peer.headers(n - 1, n, parent).await;
        us.store(n, last, parent).await;
    }
    assert_eq!(us.tip().await, last);
    ledger_moved_to(&us.lc, 100);
    let last = peer.headers(100, 100 + RANGE, last).await;
    peer.header(101 + RANGE, Some(*last.as_bytes())).await;
    assert!(us.goes_on().await);
    assert!(peer.is_silent().await);
    assert_eq!(us.candidate().len() as u64, K + RANGE);
}

/// Long enough for the client to look for missing blocks. The clock is paused.
async fn it_looks() {
    tokio::time::sleep(Duration::from_millis(1_500)).await;
}

/// The peer announces a fork of ours that leaves it after block `fork`: two blocks, of
/// which we have stored the first, so that BlockFetch is not going to ask for it.
async fn with_one_block_of_a_fork(us: &mut Us, peer: &mut Peer, fork: u64) -> [Hash32; 2] {
    let first = peer.headers(fork, fork + 1, hash(0, fork)).await;
    us.store(fork + 1, first, hash(0, fork)).await;
    peer.roll_back(ours(fork)).await;
    peer.requested().await;
    let again = peer.headers(fork, fork + 1, hash(0, fork)).await;
    assert_eq!(again, first);
    let second = peer.headers(fork + 1, fork + 2, first).await;
    let pending = pending_blocks(&us.lc, peer_addr()).await;
    assert_eq!(pending, [*second.as_bytes()]);
    [first, second]
}

/// A block of the peer's chain that we had is gone. BlockFetch is to ask for it again,
/// before its child, as often as it is lost. The peer is told nothing of it.
#[tokio::test(start_paused = true)]
async fn a_lost_block_that_the_peer_announced_is_to_be_fetched_again() {
    let mut us = Us::at(100);
    let mut peer = us.follow_from(99).await;
    let [first, second] = with_one_block_of_a_fork(&mut us, &mut peer, 99).await;
    for _ in 0..3 {
        it_looks().await;
        let pending = pending_blocks(&us.lc, peer_addr()).await;
        assert_eq!(pending, [*second.as_bytes()], "nothing is missing");
        us.lose(first).await;
        it_looks().await;
        let pending = pending_blocks(&us.lc, peer_addr()).await;
        assert_eq!(pending, [*first.as_bytes(), *second.as_bytes()]);

        // It is fetched, and the client notices that with the peer's next headers.
        us.store(100, first, hash(0, 99)).await;
        peer.roll_back(ours(99)).await;
        peer.requested().await;
        peer.headers(99, 101, hash(0, 99)).await;
    }
    assert!(peer.is_silent().await);
    assert!(us.goes_on().await);
}

/// The block was fetched after its header had come, as most are, and is lost then.
#[tokio::test(start_paused = true)]
async fn a_lost_block_that_was_fetched_in_this_session_is_to_be_fetched_again() {
    let mut us = Us::at(100);
    let mut peer = us.follow_from(99).await;
    let first = peer.headers(99, 100, hash(0, 99)).await;
    us.store(100, first, hash(0, 99)).await;
    // The client looks through its queue once in so many headers.
    let all = u64::from(super::sync::PENDING_PRUNE_INTERVAL);
    peer.headers(100, 99 + all, first).await;
    it_looks().await;
    let pending = pending_blocks(&us.lc, peer_addr()).await;
    assert_eq!(pending.len() as u64, all - 1);
    assert!(!pending.contains(first.as_bytes()));

    us.lose(first).await;
    it_looks().await;
    let pending = pending_blocks(&us.lc, peer_addr()).await;
    assert_eq!(pending.len() as u64, all);
    assert_eq!(pending[0], *first.as_bytes());
}

/// A header that the peer has taken back does not come back when its block is lost.
#[tokio::test(start_paused = true)]
async fn a_lost_block_that_the_peer_has_left_is_left_alone() {
    let mut us = Us::at(100);
    let mut peer = us.follow_from(99).await;
    let [first, _] = with_one_block_of_a_fork(&mut us, &mut peer, 99).await;
    peer.roll_back(ours(99)).await;
    peer.requested().await;
    us.lose(first).await;
    it_looks().await;
    assert!(pending_blocks(&us.lc, peer_addr()).await.is_empty());
}

/// Our store drops the blocks of a fork that is too old to switch to. They are not
/// fetched again, not even after a new intersection before their slot.
#[tokio::test(start_paused = true)]
async fn a_dropped_block_of_an_old_fork_is_left_alone() {
    let mut us = Us::at(100);
    let mut peer = us.follow_from(99).await;
    let mut first = Hash32::ZERO;
    for stored in [false, true] {
        let parent = Some(*hash(0, 99).as_bytes());
        first = Hash32::from_bytes(peer.header_in_slot(100, 130, parent).await);
        peer.requested().await;
        if !stored {
            let mut db = us.db.write().await;
            let block = b"block".to_vec();
            db.add_block(first, SlotNo(130), BlockNo(100), hash(0, 99), block)
                .unwrap();
            drop(db);
            peer.roll_back(ours(99)).await;
            peer.requested().await;
        }
    }
    let parent = Some(*first.as_bytes());
    let second = peer.header_in_slot(101, 131, parent).await;
    peer.requested().await;

    us.grow(100, 101 + K).await;
    us.lose(first).await;
    it_looks().await;
    assert_eq!(pending_blocks(&us.lc, peer_addr()).await, [second]);

    peer.header_in_slot(102, 132, Some(second)).await;
    peer.offer().await;
    peer.found(ours(101), ours(101)).await;
    peer.requested().await;
    it_looks().await;
    assert!(pending_blocks(&us.lc, peer_addr()).await.is_empty());
}

/// The block that is gone is one the peer never announced: we left the chain on which
/// the session began, and lost a block of it.
#[tokio::test(start_paused = true)]
async fn a_lost_block_from_before_the_session_has_the_client_ask_again() {
    let mut us = Us::at(100);
    let mut peer = us.follow_from(100).await;
    let last = peer.headers(100, 101, hash(0, 100)).await;
    us.switch(98, 110).await;
    let last = peer.headers(101, 102, last).await;
    it_looks().await;
    assert!(peer.is_silent().await, "nothing is missing yet");

    us.lose(hash(0, 99)).await;
    it_looks().await;
    peer.header(103, Some(*last.as_bytes())).await;
    peer.has_none().await;
    let end = Ok(ChainSyncClientResult::NoMoreIntersection);
    assert_eq!(us.ended().await, end);
}

/// A header waits for our chain, which cannot grow without the block that is gone.
#[tokio::test(start_paused = true)]
async fn a_lost_block_is_noticed_while_a_header_waits() {
    let mut us = Us::with_forecast_range(100, 0, (100, hash(0, 100)), 100);
    let mut peer = us.follow_from(99).await;
    let [first, second] = with_one_block_of_a_fork(&mut us, &mut peer, 99).await;
    peer.header_in_slot(102, 5_000, Some(*second.as_bytes()))
        .await;
    it_looks().await;
    let pending = pending_blocks(&us.lc, peer_addr()).await;
    assert_eq!(pending, [*second.as_bytes()], "nothing is missing");
    us.lose(first).await;
    it_looks().await;
    let pending = pending_blocks(&us.lc, peer_addr()).await;
    assert_eq!(pending, [*first.as_bytes(), *second.as_bytes()]);
    assert!(peer.is_silent().await, "it goes on waiting");
}

/// A peer's chain that leaves ours after block 99 with a block that is not stored. Its
/// header gives `block_no` as the number.
fn check_with_a_lost_block(us: &Us, block_no: u64) -> (CurrentChainCheck, Hash32) {
    let anchor = FragAnchor::Point(99, *hash(0, 99).as_bytes());
    let peer = us.registry.register(peer_addr(), anchor);
    let lost = hash(9, 100);
    peer.on_roll_forward(FragEntry {
        slot: 100,
        hash: *lost.as_bytes(),
        block_no,
    });
    let gsm = tokio::sync::watch::channel(GsmSnapshot {
        state: GenesisSyncState::CaughtUp,
        loe_slot: None,
        genesis_mode: true,
    });
    let (candidates, db) = (candidates_of(&us.lc), us.db.clone());
    let mut check = CurrentChainCheck::new(peer_addr(), candidates, db, peer, gsm.1, K);
    check.keep(PendingHeader {
        slot: 100,
        hash: *lost.as_bytes(),
        header_cbor: Vec::new(),
        body_size: None,
        prev_hash: Some(*hash(0, 99).as_bytes()),
        block_no: Some(block_no),
        is_ebb: false,
    });
    (check, lost)
}

/// A peer that is gone has nothing to be fetched from: nothing is logged either.
#[tokio::test]
async fn a_lost_block_is_logged_only_when_it_is_to_be_fetched_again() {
    let _alone = one_log_test_at_a_time().await;
    let us = Us::at(100);
    let (mut check, lost) = check_with_a_lost_block(&us, 100);
    let candidates = candidates_of(&us.lc);
    let (logs, _guard) = capture_logs();
    for known in [false, true] {
        if known {
            candidates.write().await.entry(peer_addr()).or_default();
        }
        check.look_for_lost_blocks().await;
        assert_eq!(logs.lines_with("WARN").len(), usize::from(known));
    }
    let pending = pending_blocks(&us.lc, peer_addr()).await;
    assert_eq!(pending, [*lost.as_bytes()]);
}

/// The store ignores a block whose number the ImmutableDB has reached, so its header is
/// neither put back, to be asked for again every second, nor reported.
#[tokio::test]
async fn a_block_too_old_for_the_store_is_not_lost() {
    let _alone = one_log_test_at_a_time().await;
    for (block_no, lost) in [(99, 0), (100, 1)] {
        let us = Us::new(100, 99, (100, hash(0, 100)));
        let imm = us.db.read().await.get_immutable_tip();
        assert_eq!(imm.block_number, BlockNo(99), "control");
        let (mut check, _) = check_with_a_lost_block(&us, block_no);
        let candidates = candidates_of(&us.lc);
        candidates.write().await.entry(peer_addr()).or_default();
        let (logs, _guard) = capture_logs();
        check.look_for_lost_blocks().await;
        let pending = pending_blocks(&us.lc, peer_addr()).await;
        assert_eq!(pending.len(), lost, "block number {block_no}");
        assert_eq!(
            logs.lines_with("WARN").len(),
            lost,
            "block number {block_no}"
        );
    }
}
