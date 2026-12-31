//! What the check of the ChainSync headers ([`super::header_shadow`]) counts:
//! every header that arrives, once, and every disagreement with the ledger,
//! whatever another peer sends.

use std::future::pending;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dugite_consensus::ConsensusError;
use dugite_ledger::state::header_state::HeaderTip;
use dugite_primitives::block::{BlockHeader, Point};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};
use tokio_util::sync::CancellationToken;

use super::era_tag_tests::{Harness, EPOCH_LENGTH};
use super::header_check::Wait;
use super::header_check_tests::{eventually, node, read, wins, CONWAY, K};
use super::header_shadow::{Finding, HeaderShadow, LeftOut, PeerShadow, Unfinished, HELD};
use super::header_wait::OWN_CHAIN_STALL;
use super::sync::HeaderFacts;
use super::vrf_output_tests::{conway_wire_header, signed_block};
use super::wire_header::WireHeader;
use crate::metrics::NodeMetrics;

pub(super) fn session(h: &Harness, at: &Point) -> PeerShadow {
    let mut p = PeerShadow::new(
        h.node.header_shadow.clone(),
        &h.node.consensus,
        "127.0.0.1:1".parse().unwrap(),
    );
    p.anchor(at);
    p
}

pub(super) fn at(p: (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(p.0), p.1)
}

pub(super) fn header_of(wrapped: &[u8]) -> BlockHeader {
    dugite_serialization::decode_wire_wrapped_block_header(wrapped).expect("a header")
}

/// The next header of a peer that stays, and what was found of it.
pub(super) async fn send_wire(peer: &mut PeerShadow, arrived: &WireHeader) -> Finding {
    peer.roll_forward(arrived, &CancellationToken::new(), pending())
        .await
        .expect("the check ends")
        .finding()
}

pub(super) async fn send(peer: &mut PeerShadow, wrapped: &[u8]) -> Finding {
    let arrived = WireHeader::read(wrapped, 0).expect("a header");
    send_wire(peer, &arrived).await
}

/// A Byron header that says no more than this.
pub(super) fn byron(tip: HeaderTip, parent: Hash32) -> WireHeader {
    WireHeader {
        facts: HeaderFacts {
            slot: tip.slot.0,
            hash: *tip.hash.as_bytes(),
            prev_hash: *parent.as_bytes(),
            block_no: tip.block_no.0,
            byron: true,
            byron_ebb: false,
        },
        era: Era::Byron,
        size: 0,
        header: None,
    }
}

/// The same header with another signature, and so another hash.
pub(super) fn sibling(wrapped: &[u8], i: usize) -> Vec<u8> {
    let mut other = wrapped.to_vec();
    let end = other.len() - 4;
    other[end..].copy_from_slice(&(i as u32).to_be_bytes());
    other
}

pub(super) fn tagged(wrapped: &[u8], tag: u8) -> Vec<u8> {
    assert_eq!((wrapped[0], wrapped[1]), (0x82, 6));
    let mut other = wrapped.to_vec();
    other[1] = tag;
    other
}

/// `n` blocks of the pool on top of `tip`, block `number` first: the bytes of the
/// block and of its header.
pub(super) async fn chain(
    h: &Harness,
    tip: (u64, Hash32),
    mut number: u64,
    n: usize,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    let (mut prev, mut blocks) = (tip.1, Vec::new());
    for slot in tip.0 + 1.. {
        let mut won = false;
        let cbor = signed_block(h, CONWAY, slot, number, prev, |hd| won = wins(hd)).await;
        if won {
            let wrapped = conway_wire_header(&cbor);
            prev = header_of(&wrapped).header_hash;
            number += 1;
            blocks.push((cbor, wrapped));
        }
        if blocks.len() == n {
            break;
        }
    }
    blocks
}

/// Everything a header that arrived can be counted as.
fn outcomes(m: &NodeMetrics) -> [(&'static str, &AtomicU64); 9] {
    [
        ("accepted", &m.header_check_accepted_total),
        ("refused", &m.header_check_refused_total),
        ("repeated", &m.header_check_repeated_total),
        ("out of place", &m.header_check_out_of_place_total),
        ("no state", &m.header_check_unmeasured_no_state_total),
        ("wait", &m.header_check_unmeasured_wait_total),
        ("unfinished", &m.header_check_unmeasured_unfinished_total),
        ("byron", &m.header_check_unmeasured_byron_total),
        ("older era", &m.header_check_unmeasured_older_era_total),
    ]
}

/// The outcomes counted so far that are not 0. Their sum is the number of headers
/// that arrived.
#[track_caller]
fn counted(m: &NodeMetrics) -> Vec<(&'static str, u64)> {
    let counted: Vec<_> = outcomes(m)
        .into_iter()
        .map(|(name, n)| (name, read(n)))
        .filter(|(_, n)| *n > 0)
        .collect();
    assert_eq!(
        counted.iter().map(|(_, n)| n).sum::<u64>(),
        read(&m.header_check_received_total),
        "every header is counted once: {counted:?}"
    );
    counted
}

fn alarms(m: &NodeMetrics) -> (u64, u64, u64) {
    (
        read(&m.header_check_false_refusals_total),
        read(&m.header_check_missed_total),
        read(&m.header_check_state_mismatches_total),
    )
}

/// A header that is followed is counted by what was found of it, each finding by itself.
#[test]
fn every_finding_of_a_followed_header_has_its_own_count() {
    let metrics = NodeMetrics::new();
    for (n, (finding, _)) in Finding::ALL.into_iter().enumerate() {
        for _ in 0..=n {
            metrics.record_chainsync_header_followed(finding);
        }
    }
    let text = metrics.to_prometheus();
    let labels = [
        "passed",
        "refused",
        "out_of_place",
        "no_state",
        "wait",
        "byron",
        "older_era",
    ];
    for (n, check) in labels.into_iter().enumerate() {
        let line = format!(
            "dugite_chainsync_headers_followed_total{{check=\"{check}\"}} {}\n",
            n + 1
        );
        assert!(text.contains(&line), "{line}");
    }
}

/// The session is told what was found, and what was not judged is not a pass.
#[tokio::test(flavor = "multi_thread")]
async fn a_header_that_is_not_judged_has_not_passed() {
    let (h, tip, _) = node().await;
    let blocks = chain(&h, tip, 2, 3).await;
    let header = |i: usize| blocks[i].1.as_slice();
    let not = Finding::LeftOut;

    let mut peer = session(&h, &at(tip));
    assert_eq!(send(&mut peer, header(0)).await, Finding::Passed);
    assert_eq!(send(&mut peer, header(2)).await, not(LeftOut::OutOfPlace));
    // Nothing is known after it.
    assert_eq!(send(&mut peer, header(1)).await, not(LeftOut::NoState));

    // Accepted before, and accepted again.
    let mut peer = session(&h, &at(tip));
    assert_eq!(send(&mut peer, header(0)).await, Finding::Passed);
    peer.anchor(&at(tip));
    let forged = sibling(header(0), 1);
    assert_eq!(send(&mut peer, &forged).await, Finding::Refused);

    let far = signed_block(&h, CONWAY, tip.0 + 1 + 6 * K, 2, tip.1, |_| {}).await;
    peer.anchor(&at(tip));
    let found = send(&mut peer, &conway_wire_header(&far)).await;
    assert_eq!(found, not(LeftOut::Wait));
}

/// One session after another, with every way a header can go.
#[tokio::test(flavor = "multi_thread")]
async fn every_header_that_arrives_is_counted_once() {
    let (h, tip, _) = node().await;
    let m = h.node.metrics.clone();
    let blocks = chain(&h, tip, 2, 3).await;
    let header = |i: usize| blocks[i].1.as_slice();

    // Good, forged, again, and out of place.
    let mut peer = session(&h, &at(tip));
    send(&mut peer, header(0)).await;
    send(&mut peer, header(2)).await;
    let mut peer = session(&h, &at(tip));
    send(&mut peer, header(0)).await;
    peer.anchor(&at(tip));
    send(&mut peer, &sibling(header(0), 1)).await;
    // Refused before the cryptography: the wrong era, also Byron's.
    peer.anchor(&at(tip));
    send(&mut peer, &tagged(header(0), 5)).await;
    peer.anchor(&at(tip));
    let first = header_of(header(0));
    send_wire(&mut peer, &byron(HeaderTip::from(&first), first.prev_hash)).await;
    // Nothing is known after a refusal.
    send(&mut peer, header(1)).await;
    // Past the forecast range, and what follows.
    let far = signed_block(&h, CONWAY, tip.0 + 1 + 6 * K, 2, tip.1, |_| {}).await;
    peer.anchor(&at(tip));
    send(&mut peer, &conway_wire_header(&far)).await;
    send(&mut peer, header(1)).await;
    assert_eq!(
        counted(&m),
        [
            ("accepted", 1),
            ("refused", 3),
            ("repeated", 1),
            ("out of place", 1),
            ("no state", 2),
            ("wait", 1),
        ]
    );
    assert_eq!(alarms(&m), (0, 0, 0));
}

/// The honest header out of place, or with another tag, in one session does not
/// touch what is known of it from another: neither an alarm at will, nor a real one
/// hidden.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_cannot_change_the_verdict_on_a_header_of_another() {
    for hostile_first in [true, false] {
        let (mut h, tip, _) = node().await;
        let m = h.node.metrics.clone();
        let blocks = chain(&h, tip, 2, 2).await;
        let mut honest = session(&h, &at(tip));
        let mut hostile = session(&h, &at(tip));
        let mut attack = async || {
            // The second header first, then each with a tag that is not its own.
            send(&mut hostile, &blocks[1].1).await;
            for (_, header) in &blocks {
                hostile.anchor(&at(tip));
                send(&mut hostile, &tagged(header, 5)).await;
            }
        };
        if hostile_first {
            attack().await;
        }
        for (_, header) in &blocks {
            send(&mut honest, header).await;
        }
        if !hostile_first {
            attack().await;
        }
        assert_eq!(read(&m.header_check_accepted_total), 2);

        h.deliver(&blocks[0].0).await;
        assert_eq!(alarms(&m), (0, 0, 0));
        assert_eq!(read(&m.header_check_confirmed_total), 1);
        // The ledger refuses the second: a real alarm.
        let second = header_of(&blocks[1].1).header_hash;
        h.node.header_shadow.refused_by_ledger(
            second,
            Era::Conway,
            &ConsensusError::InvalidKesSignature,
        );
        assert_eq!(alarms(&m), (0, 1, 0));
        counted(&m);
    }
}

/// A session keeps as many results as [`HELD`]. More push out its own oldest, which
/// is counted, never another session's; the end of the session lets go of the rest.
#[tokio::test(flavor = "multi_thread")]
async fn junk_pushes_out_only_the_senders_own_results() {
    let (mut h, tip, _) = node().await;
    let m = h.node.metrics.clone();
    let (block, good) = chain(&h, tip, 2, 1).await.remove(0);
    let mut honest = session(&h, &at(tip));
    send(&mut honest, &good).await;

    // The wrong tag is refused before the cryptography.
    let mut hostile = session(&h, &at(tip));
    for i in 0..HELD + 5 {
        hostile.anchor(&at(tip));
        send(&mut hostile, &tagged(&sibling(&good, i), 5)).await;
    }
    assert_eq!(h.node.header_shadow.kept(), HELD + 1);
    assert_eq!(read(&m.header_check_unconfirmed_total), 5);

    // The honest header's result is still there to compare.
    h.deliver(&block).await;
    assert_eq!(read(&m.header_check_confirmed_total), 1);
    assert_eq!(alarms(&m), (0, 0, 0));
    drop(hostile);
    assert_eq!(h.node.header_shadow.kept(), 1);
    assert_eq!(read(&m.header_check_unconfirmed_total), HELD as u64 + 5);
    drop(honest);
    assert_eq!(h.node.header_shadow.kept(), 0);
    assert_eq!(read(&m.header_check_unconfirmed_total), HELD as u64 + 5);
    counted(&m);
}

/// What a full session lets go of is its oldest result: the newest is still there
/// when the ledger applies the block.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_session_forgets_its_oldest_result_first() {
    for (good_first, confirmed) in [(true, 0), (false, 1)] {
        let (mut h, tip, _) = node().await;
        let m = h.node.metrics.clone();
        let (block, good) = chain(&h, tip, 2, 1).await.remove(0);
        let mut peer = session(&h, &at(tip));
        if good_first {
            send(&mut peer, &good).await;
        }
        for i in 0..HELD {
            peer.anchor(&at(tip));
            send(&mut peer, &tagged(&sibling(&good, i), 5)).await;
        }
        if !good_first {
            peer.anchor(&at(tip));
            send(&mut peer, &good).await;
        }
        assert_eq!(h.node.header_shadow.kept(), HELD);
        h.deliver(&block).await;
        assert_eq!(
            read(&m.header_check_confirmed_total),
            confirmed,
            "the good header first: {good_first}"
        );
        assert_eq!(alarms(&m), (0, 0, 0));
    }
}

/// A header held by two sessions stays known until both let go.
#[tokio::test(flavor = "multi_thread")]
async fn a_result_stays_as_long_as_a_session_holds_it() {
    let (mut h, tip, _) = node().await;
    let m = h.node.metrics.clone();
    let (block, good) = chain(&h, tip, 2, 1).await.remove(0);
    let mut first = session(&h, &at(tip));
    let mut second = session(&h, &at(tip));
    send(&mut first, &good).await;
    send(&mut second, &good).await;
    drop(first);
    h.deliver(&block).await;
    assert_eq!(read(&m.header_check_confirmed_total), 1);
    assert_eq!(counted(&m), [("accepted", 1), ("repeated", 1)]);
}

/// The counter a header is judged by is the one after its predecessor, not the one
/// at our own tip: the pool's second certificate is known only from the peer.
#[tokio::test(flavor = "multi_thread")]
async fn the_opcert_counter_follows_the_peers_chain() {
    let (h, tip, _) = node().await;
    let m = h.node.metrics.clone();
    let issue = |n: u64| {
        let sigma = super::era_tag_tests::pool_credentials_with_counter(n)
            .0
            .opcert_sigma
            .clone();
        move |hd: &mut BlockHeader| {
            hd.operational_cert.sequence_number = n;
            hd.operational_cert.sigma = sigma.clone();
        }
    };
    let slots: Vec<u64> = {
        let mut slots = Vec::new();
        for slot in tip.0 + 1.. {
            let mut won = false;
            signed_block(&h, CONWAY, slot, 2, tip.1, |hd| won = wins(hd)).await;
            if won {
                slots.push(slot);
            }
            if slots.len() == 2 {
                break;
            }
        }
        slots
    };
    let first = signed_block(&h, CONWAY, slots[0], 2, tip.1, issue(1)).await;
    let first = conway_wire_header(&first);
    let parent = header_of(&first).header_hash;
    // Our own chain has 0: 2 would be one too many there, and 0 right. The sessions
    // stay, or the first header would be forgotten with each.
    let mut sessions = Vec::new();
    for (n, accepted) in [(2, 2), (0, 2), (3, 2), (1, 3)] {
        let second = signed_block(&h, CONWAY, slots[1], 3, parent, issue(n)).await;
        let mut peer = session(&h, &at(tip));
        send(&mut peer, &first).await;
        send(&mut peer, &conway_wire_header(&second)).await;
        sessions.push(peer);
        assert_eq!(read(&m.header_check_accepted_total), accepted, "issue {n}");
    }
    assert_eq!(
        counted(&m),
        [("accepted", 3), ("refused", 2), ("repeated", 3)]
    );
}

/// From an empty chain: the first header has number 0 and names no block. Nothing
/// says which era it is in, so a peer that gives the wrong one is followed, but
/// what is concluded from it is dropped when our own chain tells.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_from_origin() {
    let mut h = Harness::new_with(CONWAY.1, K, dugite_storage::StorageConfig::default()).await;
    h.node.consensus.set_strict_verification(true);
    h.node.publish_view_now().await;
    let m = h.node.metrics.clone();
    let blocks = chain(&h, (0, Hash32::ZERO), 1, 4).await;

    let mut honest = session(&h, &Point::Origin);
    send(&mut honest, &blocks[0].1).await;
    send(&mut honest, &blocks[1].1).await;
    assert_eq!(counted(&m), [("accepted", 2)]);

    // The wrong first number, and a first header that names a block.
    let slot = header_of(&blocks[0].1).slot.0;
    let numbered = signed_block(&h, CONWAY, slot, 2, Hash32::ZERO, |_| {}).await;
    send(
        &mut session(&h, &Point::Origin),
        &conway_wire_header(&numbered),
    )
    .await;
    let named = signed_block(&h, CONWAY, slot, 1, Hash32::from_bytes([1; 32]), |_| {}).await;
    send(
        &mut session(&h, &Point::Origin),
        &conway_wire_header(&named),
    )
    .await;
    assert_eq!(
        counted(&m),
        [("accepted", 2), ("refused", 1), ("out of place", 1)]
    );

    // The wrong tag, and then the right one.
    let mut liar = session(&h, &Point::Origin);
    send(&mut liar, &tagged(&blocks[0].1, 5)).await;
    send(&mut liar, &blocks[1].1).await;
    let mut consistent = session(&h, &Point::Origin);
    send(&mut consistent, &tagged(&blocks[0].1, 5)).await;
    assert_eq!(read(&m.header_check_unmeasured_no_state_total), 1);

    // With our own first blocks the states of both start again from them.
    h.deliver(&blocks[0].0).await;
    h.deliver(&blocks[1].0).await;
    for peer in [&mut liar, &mut consistent] {
        peer.anchor(&at((
            header_of(&blocks[1].1).slot.0,
            header_of(&blocks[1].1).header_hash,
        )));
        send(peer, &blocks[2].1).await;
    }
    send(&mut honest, &blocks[2].1).await;
    send(&mut honest, &blocks[3].1).await;
    assert_eq!(read(&m.header_check_unmeasured_no_state_total), 1);
    assert_eq!(read(&m.header_check_states_compared_total), 2);
    assert_eq!(alarms(&m), (0, 0, 0));
    counted(&m);
}

/// Our configuration tells the era in which the chain starts, so with an empty chain
/// of our own a first header with another tag is refused, and the honest one is not.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_header_of_a_chain_needs_the_tag_of_its_start_era() {
    let mut h = Harness::new_with(CONWAY.1, K, dugite_storage::StorageConfig::default()).await;
    h.node.consensus.set_strict_verification(true);
    h.node.publish_view_now().await;
    let m = h.node.metrics.clone();
    let blocks = chain(&h, (0, Hash32::ZERO), 1, 2).await;

    let mut liar = session(&h, &Point::Origin);
    send(&mut liar, &tagged(&blocks[0].1, 5)).await;
    assert_eq!(counted(&m), [("refused", 1)]);

    let mut peer = session(&h, &Point::Origin);
    send(&mut peer, &blocks[0].1).await;
    h.deliver(&blocks[0].0).await;
    send(&mut peer, &blocks[1].1).await;
    eventually("both judged", || read(&m.header_check_accepted_total) == 2).await;
    assert_eq!(counted(&m), [("accepted", 2), ("refused", 1)]);
    assert_eq!(alarms(&m), (0, 0, 0));
}

/// A ledger that was given no configuration cannot tell the era of the first epoch
/// while our own chain is empty, and the peer's tag is believed. (A node always has
/// one.) Once we have the peer's blocks, states made with
/// another era are dropped, not held against the ledger's: Babbage's candidate
/// nonce still takes the first header here, Conway's does not.
#[tokio::test(flavor = "multi_thread")]
async fn states_made_with_a_wrong_era_are_dropped_when_ours_is_known() {
    let mut h = Harness::new_with(CONWAY.1, K, dugite_storage::StorageConfig::default()).await;
    h.node.consensus.set_strict_verification(true);
    h.node.ledger_state.write().await.genesis_config = None;
    h.node.publish_view_now().await;
    let m = h.node.metrics.clone();
    let blocks = chain(&h, (0, Hash32::ZERO), 1, 3).await;
    // Active slots coefficient 1/2: 3k/f is 90 slots of the epoch's 100, 4k/f 120.
    let first = header_of(&blocks[0].1).slot.0;
    assert!(first + 6 * K < EPOCH_LENGTH && EPOCH_LENGTH < first + 8 * K);

    let mut peer = session(&h, &Point::Origin);
    send(&mut peer, &tagged(&blocks[0].1, 5)).await;
    h.deliver(&blocks[0].0).await;
    // The peer goes on. No rollback makes its states start again.
    send(&mut peer, &blocks[1].1).await;
    h.deliver(&blocks[1].0).await;
    send(&mut peer, &blocks[2].1).await;

    eventually("all judged", || read(&m.header_check_accepted_total) == 3).await;
    assert_eq!(counted(&m), [("accepted", 3)]);
    assert_eq!(read(&m.header_check_states_compared_total), 1);
    assert_eq!(alarms(&m), (0, 0, 0));
}

/// Each path on which the ledger refuses the header of a block, after the check
/// accepted it: our own state is changed in between.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_by_the_ledger_is_compared_on_every_path() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Path {
        Live,
        LiveWrongEra,
        ForkReplay,
        ForkReplayWrongEra,
        GapBridge,
        StartupReplay,
        StoredBlockNumber,
        StoredWrongEra,
    }
    use Path::*;
    for path in [
        Live,
        LiveWrongEra,
        ForkReplay,
        ForkReplayWrongEra,
        GapBridge,
        StartupReplay,
        StoredBlockNumber,
        StoredWrongEra,
    ] {
        let (mut h, tip, _) = node().await;
        let m = h.node.metrics.clone();
        let (cbor, header) = chain(&h, tip, 2, 1).await.remove(0);
        let block = h.decode(&cbor).unwrap();
        let hash = *block.hash();
        let mut peer = session(&h, &at(tip));
        send(&mut peer, &header).await;
        eventually("accepted", || read(&m.header_check_accepted_total) == 1).await;

        {
            let mut ls = h.node.ledger_state.write().await;
            match path {
                LiveWrongEra | ForkReplayWrongEra => ls.era = Era::Babbage,
                _ => {
                    let pool = h.creds.pool_id;
                    ls.consensus.opcert_counters.insert(pool, 5);
                }
            }
        }
        if !matches!(path, Live | LiveWrongEra) {
            let mut db = h.node.chain_db.write().await;
            db.add_block(
                hash,
                block.slot(),
                block.block_number(),
                *block.prev_hash(),
                cbor.clone(),
            )
            .expect("store");
            if matches!(path, ForkReplay | ForkReplayWrongEra) {
                db.rollback_to_point(&at(tip)).unwrap();
            }
        }
        match path {
            Live | LiveWrongEra => {
                h.deliver(&cbor).await;
            }
            ForkReplay | ForkReplayWrongEra => {
                h.node
                    .apply_fork_switch_plan(None, tip.1, SlotNo(tip.0), Vec::new(), vec![hash])
                    .await;
            }
            GapBridge => {
                h.node
                    .handle_ledger_rollback(&at((block.slot().0, hash)))
                    .await;
            }
            StartupReplay => {
                let (_stop, stopped) = tokio::sync::watch::channel(false);
                h.node.replay_ledger_from_storage(stopped).await;
            }
            // These two alone, for the reason they give.
            StoredBlockNumber | StoredWrongEra => {
                use dugite_ledger::state::LedgerError;
                let error = if path == StoredBlockNumber {
                    LedgerError::UnexpectedBlockNo {
                        expected: 7,
                        actual: 1,
                    }
                } else {
                    h.node.ledger_state.write().await.era = Era::Babbage;
                    let ls = h.node.ledger_state.read().await;
                    ls.check_block_era(&block).expect_err("another era")
                };
                h.node
                    .reject_stored_block(&block, &cbor, &error, &at(tip), "test")
                    .await;
            }
        }
        assert_eq!(
            h.ledger_tip_point().await,
            at(tip),
            "{path:?}: control, the ledger did not apply it"
        );
        assert_eq!(alarms(&m), (0, 1, 0), "{path:?}");
    }
}

/// The ledger refuses a block before any session brings its header: the header is
/// compared when it comes, whatever the check says of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_before_the_header_comes_is_compared() {
    let (h, tip, _) = node().await;
    let m = h.node.metrics.clone();
    let good = chain(&h, tip, 2, 1).await.remove(0).1;
    let forged = sibling(&good, 1);
    for header in [&good, &forged] {
        h.node.header_shadow.refused_by_ledger(
            header_of(header).header_hash,
            Era::Conway,
            &ConsensusError::InvalidKesSignature,
        );
    }
    let mut peer = session(&h, &at(tip));
    send(&mut peer, &good).await;
    peer.anchor(&at(tip));
    send(&mut peer, &forged).await;
    assert_eq!(counted(&m), [("accepted", 1), ("refused", 1)]);
    assert_eq!(
        alarms(&m),
        (0, 1, 0),
        "the ledger refused what was accepted"
    );
    assert_eq!(read(&m.header_check_confirmed_total), 1);
}

#[derive(Clone, Default)]
pub(super) struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    /// Collect what this thread logs from `INFO` on, until the guard is dropped.
    pub(super) fn start() -> (Self, tracing::subscriber::DefaultGuard) {
        let log = Self::default();
        let to = log.clone();
        crate::test_log::keep_callsites_live();
        let guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(move || to.clone())
                .with_ansi(false)
                .with_max_level(tracing::Level::INFO)
                .finish(),
        );
        tracing::callsite::rebuild_interest_cache();
        (log, guard)
    }

    pub(super) fn take(&self) -> String {
        String::from_utf8(std::mem::take(&mut *self.0.lock().unwrap())).unwrap()
    }
}

/// A refused header is one warning that names the peer and the header, not a second one
/// from the engine. The refusal of a block still is the engine's.
///
/// Which refusals the engine logs is taken from its source (`refusal!` in
/// `dugite-consensus/src/praos.rs`), one line each. An opcert signature, a KES
/// signature, a VRF output that is not the proof's and a slot that was not won have
/// none: the caller logs those.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_header_is_one_warning() {
    let (h, tip, slot) = node().await;
    let m = h.node.metrics.clone();
    let (log, _guard) = Log::start();

    /// Sign the certificate again with the cold key made from `seed`.
    fn certify(hd: &mut BlockHeader, seed: u8) {
        let key = dugite_crypto::keys::PaymentSigningKey::from_bytes(&[seed; 32]).unwrap();
        hd.issuer_vkey = key.verification_key().to_bytes().to_vec();
        let cert = &mut hd.operational_cert;
        cert.sigma = key.sign(&dugite_crypto::ocert::ocert_signable_bytes(
            &cert.hot_vkey,
            cert.sequence_number,
            cert.kes_period,
        ));
    }
    type Edit = fn(&mut BlockHeader);
    let edits: [(Edit, Option<&str>); 7] = [
        (
            |hd| hd.body_size = 90_113,
            Some("WARN Praos: block body size exceeds protocol limit"),
        ),
        (
            |hd| certify(hd, 0x44),
            Some("WARN Praos: block from unregistered pool"),
        ),
        (
            |hd| hd.vrf_result.proof[0] ^= 1,
            Some("ERROR VRF verification failed (fatal)"),
        ),
        (
            |hd| hd.vrf_vkey[0] ^= 1,
            Some("WARN Praos: VRF key hash mismatch"),
        ),
        (
            |hd| {
                hd.operational_cert.sequence_number = 2;
                certify(hd, 0x11);
            },
            Some("WARN Praos: opcert counter over-incremented"),
        ),
        (
            |hd| hd.operational_cert.kes_period = 1,
            Some("WARN Praos: KES period before cert start"),
        ),
        (|hd| hd.operational_cert.sigma[0] ^= 1, None),
    ];
    for (n, (edit, line)) in edits.into_iter().enumerate() {
        let what = line.unwrap_or("opcert signature");
        let cbor = signed_block(&h, CONWAY, slot, 2, tip.1, edit).await;
        log.take();
        let mut peer = session(&h, &at(tip));
        send(&mut peer, &conway_wire_header(&cbor)).await;
        assert_eq!(
            read(&m.header_check_refused_total),
            n as u64 + 1,
            "control: {what} is refused"
        );
        let logged = log.take();
        let hash = header_of(&conway_wire_header(&cbor)).header_hash.to_hex();
        assert_eq!(logged.lines().count(), 1, "{what}: {logged}");
        for part in [" WARN ", "refused a header", "127.0.0.1:1", &hash] {
            assert!(logged.contains(part), "{what}: {part}: {logged}");
        }

        // The ledger's check of the same block.
        let block = h.decode(&cbor).unwrap();
        let ls = h.node.ledger_state.read().await;
        h.node
            .validate_stored_header(&ls, &block, false)
            .expect_err(what);
        let logged = log.take();
        match line {
            None => assert_eq!(logged, "", "{what}"),
            Some(line) => {
                let (level, text) = line.split_once(' ').unwrap();
                assert_eq!(logged.lines().count(), 1, "{what}: {logged}");
                assert!(
                    logged.contains(&format!(" {level} ")) && logged.contains(text),
                    "{what}: {logged}"
                );
            }
        }
    }
}

/// Byron's headers are followed, not judged. A Byron tag past Byron's last slot is
/// refused, see [`every_header_that_arrives_is_counted_once`].
///
/// Which ones wait is Byron's `ledgerViewForecastAt` (ouroboros-consensus 5.5.0.0
/// `Byron/Ledger/Ledger.hs` L300-323): the first slot that is too far is
/// `lastSlot + 1 + 2 * k`, `lastSlot` being the last main block's (0 in the genesis
/// state, and an EBB does not change it). Preprod's k is 2160: from Origin a header
/// waits from slot 4321 on.
#[tokio::test(flavor = "multi_thread")]
async fn byron_headers_are_followed_and_wait_past_twice_k_slots() {
    const TOO_FAR: u64 = 1 + 2 * 2160;
    let mut h = super::block_no_tests::preprod_harness().await;
    h.node.publish_view_now().await;
    let m = h.node.metrics.clone();
    let raw = super::block_no_tests::preprod_byron_era();
    let headers: Vec<BlockHeader> = raw
        .iter()
        .map(|cbor| h.decode(cbor).expect("decodes").header)
        .collect();
    let slots: Vec<u64> = headers[..6].iter().map(|h| h.slot.0).collect();
    assert_eq!(slots, [0, 2, 2163, 4325, 6480, 8641], "control: the blocks");
    let send = async |peer: &mut PeerShadow, i: usize| {
        let arrived = byron(HeaderTip::from(&headers[i]), headers[i].prev_hash);
        send_wire(peer, &arrived).await;
    };

    // The first slot that is too far, and the one before it.
    for (slot, outcome) in [(TOO_FAR - 1, "byron"), (TOO_FAR, "wait")] {
        let before = counted(&m);
        let tip = HeaderTip {
            slot: SlotNo(slot),
            ..HeaderTip::from(&headers[0])
        };
        send_wire(
            &mut session(&h, &Point::Origin),
            &byron(tip, headers[0].prev_hash),
        )
        .await;
        let new: Vec<_> = counted(&m)
            .into_iter()
            .filter(|n| !before.contains(n))
            .collect();
        assert_eq!(new, [(outcome, 1)], "slot {slot}");
    }

    // From Origin blocks 0 to 2 are near enough and block 3, at 4325, is not.
    let mut peer = session(&h, &Point::Origin);
    for i in 0..4 {
        send(&mut peer, i).await;
    }
    assert_eq!(counted(&m), [("wait", 2), ("byron", 4)]);

    // The range goes with our own tip. A session that stays at `i` sees the header
    // after it, then the ones after that until one is too far.
    let (mut byron, mut wait) = (4, 2);
    for i in 0..5 {
        h.deliver(&raw[i]).await;
        let own = (headers[i].slot.0, headers[i].header_hash);
        assert_eq!(h.ledger_tip_point().await, at(own), "control: applied");
        let mut peer = session(&h, &at(own));
        for (next, header) in headers.iter().enumerate().skip(i + 1) {
            send(&mut peer, next).await;
            if header.slot.0 >= own.0 + TOO_FAR {
                wait += 1;
                break;
            }
            byron += 1;
        }
        assert_eq!(
            counted(&m),
            [("wait", wait), ("byron", byron)],
            "our tip is block {i}"
        );
    }
    // From the same tip a Shelley header is too far from `3k/f` slots after Shelley's first
    // one on: 86 400 + 129 600 (`Cardano/CanHardFork.hs` L434-477).
    let mut peer = session(&h, &h.ledger_tip_point().await);
    for (slot, too_far) in [(86_400, false), (215_999, false), (216_000, true)] {
        let standing = peer.standing(SlotNo(slot)).expect("at our own tip");
        let waits = standing.era == Err(Wait::ForecastRange);
        assert_eq!(waits, too_far, "slot {slot}: {:?}", standing.era);
    }
    // Block 6 does not follow block 4.
    send(&mut session(&h, &h.ledger_tip_point().await), 6).await;
    assert_eq!(
        counted(&m),
        [("out of place", 1), ("wait", wait), ("byron", byron)]
    );
    assert_eq!(alarms(&m), (0, 0, 0));
}

/// From Shelley to Alonzo the signatures are not judged.
#[tokio::test(flavor = "multi_thread")]
async fn headers_of_the_eras_before_babbage_are_followed_and_counted() {
    let mut h = Harness::new_with(6, K, dugite_storage::StorageConfig::default()).await;
    const ALONZO: (Era, u64, u8) = (Era::Alonzo, 6, 5);
    let mut tip = (0, Hash32::ZERO);
    for slot in 1..60 {
        let first = signed_block(&h, ALONZO, slot, 1, Hash32::ZERO, |_| {}).await;
        let block = h.deliver(&first).await;
        if h.ledger_tip_point().await == at((slot, *block.hash())) {
            tip = (slot, *block.hash());
            break;
        }
    }
    assert_ne!(tip.0, 0, "control: a first block");
    let m = h.node.metrics.clone();
    let mut prev = tip.1;
    let mut peer = session(&h, &at(tip));
    for i in 0..3 {
        let slot = tip.0 + 1 + i;
        let cbor = signed_block(&h, ALONZO, slot, 2 + i, prev, |_| {}).await;
        let wrapped = tagged(&conway_wire_header(&cbor), 4);
        prev = header_of(&wrapped).header_hash;
        send(&mut peer, &wrapped).await;
    }
    assert_eq!(counted(&m), [("older era", 3)]);
}

/// Header states that our ledger applied while the peer was silent are all compared
/// at its next header, however many there are, and those our history has lost are
/// counted.
#[tokio::test(flavor = "multi_thread")]
async fn every_state_is_compared_or_counted() {
    let (mut h, tip, _) = node().await;
    let m = h.node.metrics.clone();
    let n = K as usize + 6;
    let blocks = chain(&h, tip, 2, n).await;
    let mut peer = session(&h, &at(tip));
    for (_, header) in &blocks[..n - 1] {
        send(&mut peer, header).await;
    }
    for (cbor, _) in &blocks[..n - 1] {
        h.deliver(cbor).await;
    }
    send(&mut peer, &blocks[n - 1].1).await;
    let compared = read(&m.header_check_states_compared_total);
    let skipped = read(&m.header_check_states_skipped_total);
    assert_eq!(compared + skipped, n as u64 - 1);
    assert_eq!(compared, K + 1, "the last k and the one before them");
    assert_eq!(alarms(&m), (0, 0, 0));
}

/// After a restart the ledger has gone over the last blocks again, and a peer can
/// intersect with our chain in the epoch before the tip's. Its headers there are
/// judged as if the node had never stopped.
#[tokio::test(flavor = "multi_thread")]
async fn after_a_restart_the_views_of_the_epochs_gone_over_are_there() {
    let mut h = Harness::new_with(CONWAY.1, K, dugite_storage::StorageConfig::default()).await;
    // Late in its epoch, so that the forecast range from it, 3k/f = 90 slots, takes in the
    // first blocks of the next.
    let (from, to) = (EPOCH_LENGTH - 40, EPOCH_LENGTH - 20);
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, CONWAY.1, from, to, 1, Hash32::ZERO)
        .await;
    let tip = (slot, *h.deliver(&cbor).await.hash());
    assert_eq!(h.ledger_tip_point().await, at(tip), "control: applied");
    let range_end = tip.0 + 1 + 6 * K;
    // Stored, not applied: a sibling is left for the peer. The last one is in the
    // next epoch.
    let mut stored = None;
    for slot in EPOCH_LENGTH - 20..2 * EPOCH_LENGTH {
        let mut won = false;
        let cbor = signed_block(&h, CONWAY, slot, 2, tip.1, |hd| won = wins(hd)).await;
        if won && slot >= EPOCH_LENGTH {
            stored = Some(cbor);
            break;
        }
    }
    let block = h.decode(&stored.clone().unwrap()).unwrap();
    h.node
        .chain_db
        .write()
        .await
        .add_block(
            *block.hash(),
            block.slot(),
            block.block_number(),
            *block.prev_hash(),
            stored.unwrap(),
        )
        .expect("store");
    let sibling = chain(&h, tip, 2, 1).await.remove(0).1;
    assert!(
        header_of(&sibling).slot.0 < EPOCH_LENGTH,
        "control: in the epoch before"
    );
    // A node that starts from its snapshot at `tip`: what it published before is gone.
    let loaded = super::header_wait_tests::restarted_ledger(&h).await;
    assert_eq!(loaded.tip.point, at(tip), "control: before the boundary");
    *h.node.ledger_state.write().await = loaded;
    let m = h.node.metrics.clone();
    h.node.header_shadow = std::sync::Arc::new(super::header_shadow::HeaderShadow::new(m.clone()));
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    h.node.replay_ledger_from_storage(stopped).await;
    assert_eq!(
        h.ledger_tip_point().await,
        at((block.slot().0, *block.hash())),
        "control: replayed over the boundary"
    );

    let mut peer = session(&h, &at(tip));
    send(&mut peer, &sibling).await;
    assert_eq!(counted(&m), [("accepted", 1)]);

    // Our tip is the first block of its epoch. Another first block on the same parent is
    // judged too, up to the end of the forecast range from that parent.
    let mut other = None;
    for slot in block.slot().0 + 1..range_end {
        let mut won = false;
        let cbor = signed_block(&h, CONWAY, slot, 2, tip.1, |hd| won = wins(hd)).await;
        if won {
            other = Some((slot, conway_wire_header(&cbor)));
            break;
        }
    }
    let (slot, other) = other.expect("control: the pool wins a slot in the range");
    let mut peer = session(&h, &at(tip));
    let mut era_at = |slot| peer.standing(SlotNo(slot)).expect("placed").era;
    assert_eq!(era_at(range_end - 1), Ok(Some(Era::Conway)));
    assert_eq!(era_at(range_end), Err(Wait::ForecastRange));
    let standing = peer.standing(SlotNo(slot)).expect("our chain places it");
    assert_eq!(standing.era, Ok(Some(Era::Conway)));
    assert_eq!(send(&mut peer, &other).await, Finding::Passed);
    assert_eq!(counted(&m), [("accepted", 2)]);

    // The same with a table that saw nothing of the way: only the ledger at its end, so
    // without a view of the intersection's epoch.
    let alone = |ledger: &dugite_ledger::LedgerState| {
        let shadow = HeaderShadow::new(Arc::new(NodeMetrics::new()));
        shadow.publish(ledger);
        let addr = "127.0.0.1:1".parse().unwrap();
        let mut peer = PeerShadow::new(Arc::new(shadow), &h.node.consensus, addr);
        peer.anchor(&at(tip));
        peer
    };
    let mut peer = alone(&*h.node.ledger_state.read().await);
    let standing = peer.standing(SlotNo(slot)).expect("our chain places it");
    assert_eq!(standing.era, Ok(Some(Era::Conway)));
    assert_eq!(send(&mut peer, &other).await, Finding::Passed);

    // A snapshot of this very tip has no state of the block before it. No start leaves a
    // ledger so while a peer may leave our chain there: it begins with a snapshot k blocks
    // deep, or on the immutable chain, which no peer may leave.
    let loaded = super::header_wait_tests::restarted_ledger(&h).await;
    let mut peer = alone(&loaded);
    assert!(matches!(
        peer.standing(SlotNo(slot)),
        Err(super::header_shadow::Unplaced::NoState)
    ));
}

/// The header a rollback is judged by is the oldest one it takes away.
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_names_the_oldest_header_it_takes_away() {
    let (h, tip, _) = node().await;
    let mut peer = session(&h, &at(tip));
    let headers = chain(&h, tip, 2, 3).await;
    let tips: Vec<_> = headers
        .iter()
        .map(|(_, wrapped)| HeaderTip::from(&header_of(wrapped)))
        .collect();
    for (_, wrapped) in &headers {
        send(&mut peer, wrapped).await;
    }
    let point = |t: &HeaderTip| Point::Specific(t.slot, t.hash);
    assert_eq!(peer.oldest_rewound(&at(tip)), Some(tips[0]));
    assert_eq!(peer.oldest_rewound(&point(&tips[0])), Some(tips[1]));
    assert_eq!(peer.oldest_rewound(&point(&tips[2])), None, "nothing");
}

/// The same when the replay goes over several epochs. The first and the last ledger
/// state give the views of their own epochs and the next ones; those between come
/// from the ledger on its way.
#[tokio::test(flavor = "multi_thread")]
async fn a_replay_over_several_epochs_keeps_the_views_between() {
    // The pool and its stake are in the genesis, so that every epoch has them.
    async fn staked() -> Harness {
        let (creds, vrf) = super::era_tag_tests::pool_credentials();
        let (pool, vrf) = (creds.pool_id.to_hex(), vrf.to_hex());
        let (key, payment) = (hex::encode([0x22; 28]), hex::encode([0x33; 28]));
        let staking = format!(
            r#"
  "initialFunds": {{ "00{payment}{key}": 10000000000000 }},
  "staking": {{
    "pools": {{ "{pool}": {{
      "cost": 340000000, "margin": 0.1, "metadata": null, "owners": ["{key}"],
      "pledge": 0, "publicKey": "{pool}", "vrf": "{vrf}", "relays": [],
      "rewardAccount": {{ "credential": {{ "keyHash": "{key}" }}, "network": "Testnet" }}
    }} }},
    "stake": {{ "{key}": "{pool}" }}
  }},
  "updateQuorum""#
        );
        const UNSTAKED: &str = r#""initialFunds": {}, "updateQuorum""#;
        let mut h =
            Harness::new_with_genesis(CONWAY.1, K, dugite_storage::StorageConfig::default(), |g| {
                assert!(g.contains(UNSTAKED), "control: {g}");
                g.replacen(UNSTAKED, &staking, 1)
            })
            .await;
        h.node.consensus.set_strict_verification(true);
        h
    }

    // A node that was there: its blocks, and one a peer has in epoch 2 instead.
    let mut live = staked().await;
    let mut tip = (0, Hash32::ZERO);
    let (mut blocks, mut fork) = (Vec::new(), None);
    let half_epochs = (0..=3 * EPOCH_LENGTH).step_by(EPOCH_LENGTH as usize / 2);
    for (number, from) in (1..).zip(half_epochs) {
        let before = (tip.0.max(from.saturating_sub(1)), tip.1);
        let (cbor, _) = chain(&live, before, number, 1).await.remove(0);
        let block = live.deliver(&cbor).await;
        tip = (block.slot().0, *block.hash());
        assert_eq!(live.ledger_tip_point().await, at(tip), "control: applied");
        blocks.push(cbor);
        if from == 2 * EPOCH_LENGTH {
            fork = Some((tip, chain(&live, tip, number + 1, 1).await.remove(0).1));
        }
    }
    let (intersection, header) = fork.unwrap();
    let epoch = |slot: u64| slot / EPOCH_LENGTH;
    assert_eq!(epoch(intersection.0), 2, "control");
    assert_eq!(epoch(header_of(&header).slot.0), 2, "control");
    assert_eq!(epoch(tip.0), 3, "control");

    // One that starts in epoch 0 with the same blocks in its store.
    let mut h = staked().await;
    h.deliver(&blocks[0]).await;
    for cbor in &blocks[1..] {
        let block = h.decode(cbor).unwrap();
        h.node
            .chain_db
            .write()
            .await
            .add_block(
                *block.hash(),
                block.slot(),
                block.block_number(),
                *block.prev_hash(),
                cbor.clone(),
            )
            .expect("store");
    }
    let m = h.node.metrics.clone();
    h.node.header_shadow = Arc::new(HeaderShadow::new(m.clone()));
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    h.node.replay_ledger_from_storage(stopped).await;
    assert_eq!(h.ledger_tip_point().await, at(tip), "control: replayed");

    let mut peer = session(&h, &at(intersection));
    send(&mut peer, &header).await;
    assert_eq!(counted(&m), [("accepted", 1)]);
}

/// A copy the disk does not give back is not a missing block. One bit of the chunk
/// file is all that changes between a good read and a failed one, so it is that file
/// that is read. The fork replay that meets it keeps the copy.
#[tokio::test(flavor = "multi_thread")]
async fn a_stored_block_that_cannot_be_read_is_not_missing() {
    use super::StoredCopy;
    use std::os::unix::fs::FileExt;

    let (mut h, tip, _) = node().await;
    let (cbor, _) = chain(&h, tip, 2, 1).await.remove(0);
    let block = h.decode(&cbor).unwrap();
    let hash = *block.hash();
    {
        let mut db = h.node.chain_db.write().await;
        let first = db.get_block(&tip.1).unwrap().unwrap();
        // The second is in a later chunk: the first one's is then complete, and
        // read from the disk.
        let later = SlotNo(block.slot().0 + 1_000_000);
        let number = |n| BlockNo(block.block_number().0 + n);
        db.put_blocks_batch(&[
            (block.slot(), &hash, number(0), &cbor, false),
            (
                later,
                &Hash32::from_bytes([5; 32]),
                number(1),
                &first,
                false,
            ),
        ])
        .expect("immutable");
        db.persist().expect("flushed");
    }
    let read_copy = |h: &Harness| {
        let db = h.node.chain_db.clone();
        async move { StoredCopy::read(&*db.read().await, &hash) }
    };
    assert_eq!(
        read_copy(&h).await,
        StoredCopy::Bytes(cbor.clone()),
        "control: readable before the damage"
    );

    let immutable = h.dir.path().join("db").join("immutable");
    let mut damaged = 0;
    for entry in std::fs::read_dir(&immutable).expect("the immutable directory") {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "chunk") {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        if let Some(i) = bytes.windows(cbor.len()).position(|w| w == cbor) {
            // In place: the node has the file mapped.
            let last = i + cbor.len() - 1;
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .write_all_at(&[bytes[last] ^ 1], last as u64)
                .unwrap();
            damaged += 1;
        }
    }
    assert_eq!(damaged, 1, "control: the block is in one chunk file");
    let got = read_copy(&h).await;
    assert!(matches!(got, StoredCopy::Unreadable(_)), "{got:?}");
    {
        let db = h.node.chain_db.read().await;
        assert_eq!(
            StoredCopy::read(&db, &Hash32::from_bytes([1; 32])),
            StoredCopy::Missing
        );
    }

    let (log, guard) = Log::start();
    h.node
        .apply_fork_switch_plan(None, tip.1, SlotNo(tip.0), Vec::new(), vec![hash])
        .await;
    drop(guard);
    let log = log.take();
    assert!(
        log.contains("a stored block cannot be read")
            && !log.contains("is not in the ChainDB")
            && !log.contains("does not decode"),
        "the replay took it for unreadable, not for missing: {log}"
    );
    assert_eq!(h.ledger_tip_point().await, at(tip), "not applied");
    assert!(
        h.node.chain_db.read().await.has_block(&hash),
        "the copy is kept"
    );
    // The chain from before the switch may be the better one: the stored blocks are looked at
    // again though no block arrives.
    assert_eq!(h.node.unsettled_selections, 1);
    let again = h.node.reselect.requested();
    tokio::time::timeout(std::time::Duration::from_secs(30), again)
        .await
        .expect("a later selection is asked for");
    assert!(
        !h.is_marked_invalid(&hash).await,
        "nothing is held against the block"
    );
    // The block in the later chunk is on no chain of this ledger.
    let visible = &h.node.visible_chain;
    visible.assert_one_fault("does not connect");
}

/// More checks at once than there is room for: never more run than that, and every
/// one is run.
#[tokio::test(flavor = "multi_thread")]
async fn no_more_checks_run_at_once_than_there_are_permits() {
    const CHECKS: usize = 12;
    let shadow = Arc::new(HeaderShadow::new(Arc::new(NodeMetrics::new())).with_permits(3));
    let (running, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let mut checks = tokio::task::JoinSet::new();
    for n in 0..CHECKS {
        let (shadow, running, most) = (shadow.clone(), running.clone(), most.clone());
        checks.spawn(async move {
            let check = move || {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(30));
                running.fetch_sub(1, Ordering::SeqCst);
                n
            };
            let never = CancellationToken::new();
            shadow.run(check, &never, pending()).await.unwrap()
        });
    }
    let mut done = checks.join_all().await;
    done.sort_unstable();
    assert_eq!(done, (0..CHECKS).collect::<Vec<_>>());
    assert_eq!(most.load(Ordering::SeqCst), 3);
    assert_eq!(shadow.permits().available_permits(), 3);
}

/// Every session gets its verdict when more of them bring headers than checks can
/// run, whatever the others send. None waits for room for ever, and none goes on
/// before its header is judged.
#[tokio::test(flavor = "multi_thread")]
async fn every_header_is_judged_when_there_is_little_room() {
    const PEERS: usize = 10;
    let (mut h, tip, _) = node().await;
    let m = h.node.metrics.clone();
    let shadow = HeaderShadow::new(m.clone()).with_permits(1);
    h.node.header_shadow = Arc::new(shadow);
    h.node.publish_view_now().await;
    let good = chain(&h, tip, 2, 1).await.remove(0).1;

    let permits = h.node.header_shadow.permits();
    let held = permits.clone().acquire_owned().await.unwrap();
    let mut sessions = tokio::task::JoinSet::new();
    for n in 0..PEERS {
        let mut peer = session(&h, &at(tip));
        let header = if n % 2 == 0 {
            good.clone()
        } else {
            sibling(&good, n)
        };
        sessions.spawn(async move { send(&mut peer, &header).await });
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(counted(&m).is_empty(), "nobody goes on unjudged");
    drop(held);
    while let Some(done) = sessions.join_next().await {
        done.unwrap();
    }
    // The entry of the good header goes with the last session that holds it, so an
    // arrival after that is a first one again.
    let (accepted, again) = (
        read(&m.header_check_accepted_total),
        read(&m.header_check_repeated_total),
    );
    assert_eq!(accepted + again, PEERS as u64 / 2);
    assert_eq!(read(&m.header_check_refused_total), PEERS as u64 / 2);
    counted(&m);
    assert_eq!(permits.available_permits(), 1);
}

/// A check for which there is no room ends with its session or after
/// [`OWN_CHAIN_STALL`], and one that panics is no verdict. The permit comes back.
#[tokio::test(start_paused = true)]
async fn a_check_that_does_not_end_is_not_a_pass() {
    let shadow = HeaderShadow::new(Arc::new(NodeMetrics::new())).with_permits(1);
    let never = CancellationToken::new();
    let panics = || -> u8 { panic!("a defect of ours, wanted by the test") };
    let got = shadow.run(panics, &never, pending()).await;
    assert_eq!(got, Err(Unfinished::Failed));
    assert_eq!(shadow.run(|| 7, &never, pending()).await, Ok(7));

    let _held = shadow.permits().acquire_owned().await.unwrap();
    let start = tokio::time::Instant::now();
    let got = shadow.run(|| 7, &never, pending()).await;
    assert_eq!(
        (got, start.elapsed()),
        (Err(Unfinished::Stalled), OWN_CHAIN_STALL)
    );
    let got = shadow.run(|| 7, &never, async {}).await;
    assert_eq!(got, Err(Unfinished::Closed));
    let cancel = CancellationToken::new();
    let later = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        cancel.cancel();
    };
    let (got, ()) = tokio::join!(shadow.run(|| 7, &cancel, pending()), later);
    assert_eq!(got, Err(Unfinished::Cancelled));
}

/// The time a check waits for room is [`OWN_CHAIN_STALL`] from when it began to wait,
/// whatever our chain does meanwhile: unlike the wait for our own state it does not
/// start again when our chain moves. A check takes milliseconds, so room that does
/// not come in that time means our blocking pool hangs, and a chain that moves does not
/// say otherwise. The session then ends as our own failure, never as a pass and never
/// as a refusal. Room that comes one second before the end is taken.
/// cardano-node has no such wait: its client validates on its own thread.
#[tokio::test(start_paused = true)]
async fn the_wait_for_room_ends_after_its_time_also_while_our_chain_moves() {
    let shadow = HeaderShadow::new(Arc::new(NodeMetrics::new())).with_permits(1);
    let never = CancellationToken::new();
    let late = OWN_CHAIN_STALL - Duration::from_secs(1);

    let held = shadow.permits().acquire_owned().await.unwrap();
    let start = tokio::time::Instant::now();
    let (got, ()) = tokio::join!(shadow.run(|| 7, &never, pending()), async {
        // Our chain moves every 10 s.
        while start.elapsed() < late {
            tokio::time::sleep(Duration::from_secs(10)).await;
            shadow.touch();
        }
    });
    assert_eq!(
        (got, start.elapsed()),
        (Err(Unfinished::Stalled), OWN_CHAIN_STALL)
    );

    let start = tokio::time::Instant::now();
    let (got, ()) = tokio::join!(shadow.run(|| 7, &never, pending()), async {
        tokio::time::sleep(late).await;
        drop(held);
    });
    assert_eq!((got, start.elapsed()), (Ok(7), late));
    assert_eq!(shadow.permits().available_permits(), 1);
}

/// What the checks cost with 1, 2 and 20 peers that all send the same chain, for
/// several limits. Prints; decides nothing.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement: run it in release mode, on an idle machine"]
async fn measure_header_checks() {
    const HEADERS: usize = 30;
    const ROUNDS: usize = 40;
    fn cpu() -> Duration {
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) }, 0);
        let time = |t: libc::timeval| {
            Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
        };
        time(usage.ru_utime) + time(usage.ru_stime)
    }
    let (mut h, tip, _) = node().await;
    let headers: Arc<Vec<Vec<u8>>> = Arc::new(
        chain(&h, tip, 2, HEADERS)
            .await
            .into_iter()
            .map(|(_, header)| header)
            .collect(),
    );
    let cores = std::thread::available_parallelism().unwrap().get();
    println!("{cores} cores, {HEADERS} headers, {ROUNDS} rounds");
    for limit in [1, 2, cores / 2, cores] {
        for peers in [1, 2, 20] {
            let (mut wall, mut used) = (Duration::ZERO, Duration::ZERO);
            for _ in 0..ROUNDS {
                let m = Arc::new(NodeMetrics::new());
                let shadow = HeaderShadow::new(m.clone()).with_permits(limit.max(1));
                h.node.header_shadow = Arc::new(shadow);
                h.node.publish_view_now().await;
                let all: Vec<_> = (0..peers).map(|_| session(&h, &at(tip))).collect();
                let (start, before) = (std::time::Instant::now(), cpu());
                let mut running = tokio::task::JoinSet::new();
                for mut peer in all {
                    let headers = headers.clone();
                    running.spawn(async move {
                        for header in headers.iter() {
                            send(&mut peer, header).await;
                        }
                        peer
                    });
                }
                let _sessions = running.join_all().await;
                wall += start.elapsed();
                used += cpu() - before;
                let judged =
                    read(&m.header_check_accepted_total) + read(&m.header_check_repeated_total);
                assert_eq!(judged as usize, peers * HEADERS);
            }
            let arrivals = (peers * HEADERS * ROUNDS) as f64;
            println!(
                "limit {limit:2}, {peers:2} peers: {:7.0} headers/s a peer, CPU {:6.1} us an \
                 arrival, {:6.1} us a header",
                (HEADERS * ROUNDS) as f64 / wall.as_secs_f64(),
                used.as_secs_f64() * 1e6 / arrivals,
                used.as_secs_f64() * 1e6 / (HEADERS * ROUNDS) as f64,
            );
        }
    }
}
