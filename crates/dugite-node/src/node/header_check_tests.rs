//! The full header check ([`super::header_check`]) and the way a session uses it
//! ([`super::header_shadow`]), on headers signed with a pool's real keys.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dugite_consensus::ConsensusError;
use dugite_ledger::state::header_state::{HeaderClock, HeaderTip, HeaderViews};
use dugite_primitives::block::{Block, BlockHeader, Point};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::EpochNo;

use super::era_tag_tests::{Harness, EPOCH_LENGTH};
use super::header_check::{prepare, Arrived, Chain, Prepared};
use super::header_shadow::{HeaderShadow, PeerShadow, WireHeader};
use super::vrf_output_tests::{conway_wire_header, signed_block};

const K: u64 = 15;
const CONWAY: (Era, u64, u8) = (Era::Conway, 10, 7);

fn read(n: &AtomicU64) -> u64 {
    n.load(Ordering::Relaxed)
}

fn wins(header: &BlockHeader) -> bool {
    let value = dugite_consensus::slot_leader::vrf_leader_value(&header.vrf_result.output);
    dugite_crypto::vrf::check_leader_value_full_rational(&value, 1, 1, 1, 2)
}

/// A node with one block, and the next slot its pool wins.
async fn node() -> (Harness, (u64, Hash32), u64) {
    let mut h = Harness::new_with(CONWAY.1, K, dugite_storage::StorageConfig::default()).await;
    h.node.consensus.set_strict_verification(true);
    let mut tip = None;
    for slot in 5.. {
        let mut won = false;
        let cbor = signed_block(&h, CONWAY, slot, tip.map_or(1, |_| 2), Hash32::ZERO, |hd| {
            won = wins(hd);
        })
        .await;
        match (won, tip) {
            (false, _) => {}
            (true, None) => {
                let block = h.deliver(&cbor).await;
                tip = Some((slot, *block.hash()));
            }
            (true, Some(tip)) => return (h, tip, slot),
        }
    }
    unreachable!()
}

async fn block(h: &Harness, tip: Hash32, slot: u64, edit: impl FnOnce(&mut BlockHeader)) -> Block {
    let cbor = signed_block(h, CONWAY, slot, 2, tip, edit).await;
    h.decode(&cbor).expect("decodes")
}

/// Judge `block` on top of the node's ledger.
async fn judge(h: &Harness, block: &Block, era: Era, size: u64) -> Result<(), ConsensusError> {
    let ls = h.node.ledger_state.read().await;
    let mut views = HeaderViews::default();
    views.update(&ls, EpochNo(0));
    let own = ls.header_history();
    match prepare(
        &HeaderClock::of(&ls),
        &views,
        ls.security_param,
        &h.node.consensus,
        &Chain {
            intersection: own.current().mark(),
            parent: own.current(),
        },
        &Arrived {
            header: &block.header,
            era,
            size,
        },
    ) {
        Prepared::Check(check) => check.run(&h.node.consensus),
        Prepared::Bad(e) => Err(e),
        Prepared::Wait(w) => panic!("waits: {w:?}"),
        Prepared::OlderEra => panic!("not a Praos header"),
    }
}

/// Each thing Haskell's `validateHeader` looks at, wrong on its own in a header
/// that is otherwise signed by its pool for a slot it won.
#[tokio::test(flavor = "multi_thread")]
async fn a_header_with_one_thing_wrong_is_refused_for_it() {
    let (h, tip, slot) = node().await;
    let good = block(&h, tip.1, slot, |_| {}).await;
    judge(&h, &good, Era::Conway, 900).await.expect("control");

    // What the signature covers: the pool signed the wrong value.
    let number = block(&h, tip.1, slot, |hd| hd.block_number.0 += 1).await;
    assert!(matches!(
        judge(&h, &number, Era::Conway, 900).await,
        Err(ConsensusError::UnexpectedBlockNo {
            expected: 1,
            actual: 2
        })
    ));
    let parent = block(&h, Hash32::from_bytes([9; 32]), slot, |_| {}).await;
    assert!(matches!(
        judge(&h, &parent, Era::Conway, 900).await,
        Err(ConsensusError::DoesNotExtendChain)
    ));
    let earlier = block(&h, tip.1, tip.0, |_| {}).await;
    assert!(matches!(
        judge(&h, &earlier, Era::Conway, 900).await,
        Err(ConsensusError::InvalidBlock(_))
    ));
    for body_size in [90_112, 90_113] {
        let big = block(&h, tip.1, slot, |hd| hd.body_size = body_size).await;
        let limit = {
            let ls = h.node.ledger_state.read().await;
            ls.block_capacity_after_tick(slot).0
        };
        let got = judge(&h, &big, Era::Conway, 900).await;
        assert_eq!(got.is_ok(), body_size <= limit, "{body_size}: {got:?}");
    }
    let stranger = block(&h, tip.1, slot, |hd| hd.issuer_vkey = vec![7; 32]).await;
    assert!(judge(&h, &stranger, Era::Conway, 900).await.is_err());

    // What the signature does not cover, or is the signature.
    assert!(matches!(
        judge(&h, &good, Era::Babbage, 900).await,
        Err(ConsensusError::WrongEra(_))
    ));
    assert!(matches!(
        judge(&h, &good, Era::Conway, 1_101).await,
        Err(ConsensusError::BlockHeaderTooLarge { .. })
    ));
    type Edit = fn(&mut BlockHeader);
    let edits: [(&str, Edit); 5] = [
        ("KES", |hd| hd.kes_signature[0] ^= 1),
        ("opcert", |hd| hd.operational_cert.sigma[0] ^= 1),
        ("VRF proof", |hd| hd.vrf_result.proof[0] ^= 1),
        ("VRF output", |hd| hd.vrf_result.output[63] ^= 1),
        ("VRF key", |hd| hd.vrf_vkey[0] ^= 1),
    ];
    for (what, edit) in edits {
        let mut bad = good.clone();
        edit(&mut bad.header);
        assert!(judge(&h, &bad, Era::Conway, 900).await.is_err(), "{what}");
    }
}

/// `currentIssueNo` (`Protocol/Praos.hs`): the counter of the PARENT's state
/// bounds the header's from below and, by one, from above; a pool without a
/// counter that is in the pool distribution counts as 0.
#[tokio::test(flavor = "multi_thread")]
async fn the_opcert_counter_is_judged_by_the_parents_state() {
    let (h, tip, slot) = node().await;
    let pool = h.creds.pool_id;
    for (recorded, got, accepted) in [
        (None, 0, true),
        (None, 1, true),
        (None, 2, false),
        (Some(0), 1, true),
        (Some(0), 2, false),
        (Some(464), 463, false),
        (Some(464), 464, true),
        (Some(464), 465, true),
        (Some(464), 466, false),
    ] {
        // The counter in the ledger, as a Mithril import puts it there (#911).
        {
            let mut ls = h.node.ledger_state.write().await;
            let counters = &mut ls.consensus.opcert_counters;
            match recorded {
                Some(n) => counters.insert(pool, n),
                None => counters.remove(&pool),
            };
            *ls = dugite_ledger::LedgerState::from(
                dugite_ledger::state::snapshot_format::LedgerStateSnapshot::from(&*ls),
            );
        }
        let (creds, _) = super::era_tag_tests::pool_credentials_with_counter(got);
        let b = block(&h, tip.1, slot, |hd| {
            hd.operational_cert.sequence_number = got;
            hd.operational_cert.sigma = creds.opcert_sigma.clone();
        })
        .await;
        let result = judge(&h, &b, Era::Conway, 900).await;
        match (accepted, &result) {
            (true, Ok(()))
            | (
                false,
                Err(
                    ConsensusError::OpcertCounterOverIncremented { .. }
                    | ConsensusError::OpcertSequenceRegression { .. },
                ),
            ) => {}
            _ => panic!("recorded {recorded:?}, header has {got}: {result:?}"),
        }
    }
}

/// `ShelleyHFC.hs`: `guard $ shelleyAfterVoting >= fromIntegral k`. Before k
/// blocks followed the voting deadline the hard fork is not known at the
/// intersection, and the first header of the new era is refused there.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_era_is_known_once_k_blocks_followed_the_voting_deadline() {
    const K: u64 = 17;
    let mut h = Harness::new_with(8, K, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Babbage, 8).await;
    h.schedule_hard_fork(9).await;
    let mut headers = Vec::new();
    for tag in [(Era::Babbage, 8, 6), (Era::Conway, 9, 7)] {
        let cbor = signed_block(&h, tag, EPOCH_LENGTH, 2, tip.1, |_| {}).await;
        headers.push(h.decode(&cbor).expect("decodes"));
    }

    let ls = h.node.ledger_state.read().await;
    let mut views = HeaderViews::default();
    views.update(&ls, EpochNo(0));
    let own = ls.header_history();
    for (blocks, exact, due) in [
        (K - 1, true, Era::Babbage),
        (K, true, Era::Conway),
        // Loaded after the deadline: the count may be short.
        (0, false, Era::Conway),
    ] {
        let mut intersection = own.current().mark();
        intersection.after_voting.blocks = blocks;
        intersection.after_voting.exact = exact;
        for b in &headers {
            let got = prepare(
                &HeaderClock::of(&ls),
                &views,
                ls.security_param,
                &h.node.consensus,
                &Chain {
                    intersection,
                    parent: own.current(),
                },
                &Arrived {
                    header: &b.header,
                    era: b.era,
                    size: 900,
                },
            );
            let case = format!("{blocks} blocks, exact {exact}, a {} header", b.era);
            match got {
                Prepared::Check(_) => assert_eq!(b.era, due, "{case}"),
                Prepared::Bad(ConsensusError::WrongEra(_)) => assert_ne!(b.era, due, "{case}"),
                Prepared::Bad(e) => panic!("{case}: {e}"),
                Prepared::Wait(w) => panic!("{case}: waits, {w:?}"),
                Prepared::OlderEra => panic!("{case}: not a Praos header"),
            }
        }
    }
}

fn wire(h: &Harness, cbor: &[u8]) -> (HeaderTip, Vec<u8>) {
    let block = h.decode(cbor).expect("decodes");
    (HeaderTip::from(&block.header), conway_wire_header(cbor))
}

async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The alarms work: a refused header whose block the ledger then applies is
/// counted, whichever of the two comes first, and so is an accepted one whose
/// block the ledger refuses.
#[tokio::test(flavor = "multi_thread")]
async fn a_disagreement_with_the_ledger_is_counted_once() {
    for ledger_first in [false, true] {
        let (mut h, tip, slot) = node().await;
        let m = h.node.metrics.clone();
        let cbor = signed_block(&h, CONWAY, slot, 2, tip.1, |_| {}).await;
        let (at, header) = wire(&h, &cbor);

        // A session whose check is wrong: its engine allows no protocol version.
        let mut wrong = h.node.consensus.clone();
        wrong.max_major_prot_ver = 1;
        let mut peer = PeerShadow::new(
            h.node.header_shadow.clone(),
            Arc::new(wrong),
            "127.0.0.1:1".parse().unwrap(),
        );
        peer.anchor(&Point::Specific(
            dugite_primitives::time::SlotNo(tip.0),
            tip.1,
        ));
        if ledger_first {
            h.deliver(&cbor).await;
        }
        peer.roll_forward(&WireHeader {
            tip: at,
            wrapped: &header,
        });
        eventually("refused", || read(&m.header_check_refused_total) == 1).await;
        if !ledger_first {
            assert_eq!(read(&m.header_check_false_refusals_total), 0);
            h.deliver(&cbor).await;
        }
        assert_eq!(h.ledger_tip_point().await.slot().unwrap().0, slot);
        eventually("the alarm", || {
            read(&m.header_check_false_refusals_total) == 1
        })
        .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(read(&m.header_check_false_refusals_total), 1);
    }

    let (h, tip, slot) = node().await;
    let m = h.node.metrics.clone();
    let cbor = signed_block(&h, CONWAY, slot, 2, tip.1, |_| {}).await;
    let (at, header) = wire(&h, &cbor);
    let mut peer = PeerShadow::new(
        h.node.header_shadow.clone(),
        Arc::new(h.node.consensus.clone()),
        "127.0.0.1:1".parse().unwrap(),
    );
    peer.anchor(&h.ledger_tip_point().await);
    peer.roll_forward(&WireHeader {
        tip: at,
        wrapped: &header,
    });
    eventually("accepted", || read(&m.header_check_accepted_total) == 1).await;
    // The result is recorded right after it is counted.
    tokio::time::sleep(Duration::from_millis(50)).await;
    for _ in 0..2 {
        h.node
            .header_shadow
            .refused_by_ledger(slot, at.hash, Era::Conway);
        assert_eq!(read(&m.header_check_missed_total), 1);
    }
}

/// A header with another era's tag is refused, but says nothing about the header
/// with the right tag: no alarm when that one's block is applied.
#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_tag_does_not_raise_an_alarm_for_the_right_one() {
    let (mut h, tip, slot) = node().await;
    let m = h.node.metrics.clone();
    let cbor = signed_block(&h, CONWAY, slot, 2, tip.1, |_| {}).await;
    let (at, mut header) = wire(&h, &cbor);
    let consensus = Arc::new(h.node.consensus.clone());
    let session = |shadow: &Arc<HeaderShadow>, at: &Point| {
        let mut p = PeerShadow::new(
            shadow.clone(),
            consensus.clone(),
            "127.0.0.1:1".parse().unwrap(),
        );
        p.anchor(at);
        p
    };
    let point = h.ledger_tip_point().await;
    let mut liar = session(&h.node.header_shadow, &point);
    let mut honest = session(&h.node.header_shadow, &point);
    honest.roll_forward(&WireHeader {
        tip: at,
        wrapped: &header,
    });
    assert_eq!((header[0], header[1]), (0x82, 6));
    header[1] = 5;
    liar.roll_forward(&WireHeader {
        tip: at,
        wrapped: &header,
    });
    assert_eq!(read(&m.header_check_refused_total), 1);
    h.deliver(&cbor).await;
    assert_eq!(h.ledger_tip_point().await.slot().unwrap().0, slot);
    eventually("accepted", || read(&m.header_check_accepted_total) == 1).await;
    // Again, now that our chain has the block.
    let mut late = session(&h.node.header_shadow, &point);
    late.roll_forward(&WireHeader {
        tip: at,
        wrapped: &header,
    });
    assert_eq!(read(&m.header_check_refused_total), 2);
    assert_eq!(read(&m.header_check_false_refusals_total), 0);
}

/// A session follows its peer from our own state: over blocks we apply, a
/// rollback to any point of its chain or ours, and not from a point outside.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_keeps_the_state_over_rollbacks_and_our_own_blocks() {
    let (mut h, tip, _) = node().await;
    let m = h.node.metrics.clone();
    // Three more blocks of the pool, not applied yet.
    let (mut prev, mut number, mut chain) = (tip.1, 2, Vec::new());
    for slot in tip.0 + 1.. {
        let mut won = false;
        let cbor = signed_block(&h, CONWAY, slot, number, prev, |hd| won = wins(hd)).await;
        if won {
            let (at, header) = wire(&h, &cbor);
            prev = at.hash;
            number += 1;
            chain.push((at, header, cbor));
        }
        if chain.len() == 3 {
            break;
        }
    }
    let mut peer = PeerShadow::new(
        h.node.header_shadow.clone(),
        Arc::new(h.node.consensus.clone()),
        "127.0.0.1:1".parse().unwrap(),
    );
    let send = |peer: &mut PeerShadow, i: usize| {
        peer.roll_forward(&WireHeader {
            tip: chain[i].0,
            wrapped: &chain[i].1,
        });
    };
    let at = |i: usize| Point::Specific(chain[i].0.slot, chain[i].0.hash);
    peer.anchor(&h.ledger_tip_point().await);
    for i in 0..3 {
        send(&mut peer, i);
    }
    eventually("three accepted", || {
        read(&m.header_check_accepted_total) == 3
    })
    .await;

    // Back to a header we do not have, then on from there.
    peer.anchor(&at(0));
    send(&mut peer, 1);
    h.deliver(&chain[0].2).await;
    h.deliver(&chain[1].2).await;
    let before = read(&m.header_check_states_compared_total);
    send(&mut peer, 2);
    assert!(read(&m.header_check_states_compared_total) >= before + 2);

    // A new session at each point we have.
    for i in 0..2 {
        let mut other = PeerShadow::new(
            h.node.header_shadow.clone(),
            Arc::new(h.node.consensus.clone()),
            "127.0.0.1:2".parse().unwrap(),
        );
        other.anchor(&at(i));
        send(&mut other, i + 1);
    }
    assert_eq!(read(&m.header_check_unmeasured_total), 0);
    assert_eq!(read(&m.header_check_refused_total), 0);
    assert_eq!(read(&m.header_check_state_mismatches_total), 0);

    // A point that is on neither chain.
    peer.anchor(&Point::Specific(
        chain[1].0.slot,
        Hash32::from_bytes([3; 32]),
    ));
    send(&mut peer, 2);
    assert_eq!(read(&m.header_check_unmeasured_total), 1);
    assert_eq!(read(&m.header_check_refused_total), 0);
}
