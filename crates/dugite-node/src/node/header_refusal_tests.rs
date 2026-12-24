//! Who answers for a refused header ([`super::header_refusal`]), that no honest peer does
//! by a right state, and what the operator is told when the state is wrong.

use std::future::pending;
use std::sync::Arc;

use dugite_primitives::block::BlockHeader;
use dugite_primitives::hash::Hash32;
use tokio_util::sync::CancellationToken;

use super::era_tag_tests::Harness;
use super::header_check_tests::{node, wins, CONWAY};
use super::header_shadow::{Finding, HeaderShadow, PeerShadow, Verdict};
use super::header_shadow_tests::{at, chain, header_of, send, session, Log};
use super::header_wait_tests::restarted_ledger;
use super::vrf_output_tests::{conway_wire_header, signed_block};
use super::wire_header::WireHeader;
use super::{BlockOrigin, BlockOutcome};
use crate::metrics::NodeMetrics;

async fn verdict(peer: &mut PeerShadow, wrapped: &[u8]) -> Verdict {
    let arrived = WireHeader::read(wrapped, 0).expect("a header");
    peer.roll_forward(&arrived, &CancellationToken::new(), pending())
        .await
        .expect("the check ends")
}

/// Whether the refusal of this header is held against the peer.
async fn blames(peer: &mut PeerShadow, wrapped: &[u8]) -> bool {
    match verdict(peer, wrapped).await {
        Verdict::Refused(refusal) => refusal.blames,
        other => panic!("{other:?}"),
    }
}

/// The header of block 2 on `tip`, signed by the pool.
async fn second(
    h: &Harness,
    tip: (u64, Hash32),
    slot: u64,
    edit: impl FnOnce(&mut BlockHeader),
) -> Vec<u8> {
    conway_wire_header(&signed_block(h, CONWAY, slot, 2, tip.1, edit).await)
}

/// A node that has just started, and has applied no block since, holds a refusal against the
/// peer, by its state or without one. The honest header passes.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_blames_the_peer_from_the_first_header_on() {
    let (h, tip, slot) = node().await;
    let honest = chain(&h, tip, 2, 1).await.remove(0).1;
    let other_key = second(&h, tip, slot, |hd| hd.vrf_vkey[0] ^= 1).await;
    let bad_cert = second(&h, tip, slot, |hd| hd.operational_cert.sigma[0] ^= 1).await;
    let restarted = restarted_ledger(&h).await;
    let metrics = Arc::new(NodeMetrics::new());
    let shadow = Arc::new(HeaderShadow::new(metrics.clone()));
    shadow.publish(&restarted);
    let fresh = || {
        let addr = "192.0.2.1:1".parse().unwrap();
        let mut peer = PeerShadow::new(shadow.clone(), &h.node.consensus, addr);
        peer.anchor(&at(tip));
        peer
    };
    assert!(blames(&mut fresh(), &other_key).await, "the pool's VRF key");
    assert!(blames(&mut fresh(), &bad_cert).await, "the opcert itself");
    assert_eq!(send(&mut fresh(), &honest).await, Finding::Passed);
    let text = metrics.to_prometheus();
    for reason in ["vrf_key", "opcert_signature"] {
        let line = format!("dugite_chainsync_headers_refused_total{{reason=\"{reason}\"}} 1\n");
        assert!(text.contains(&line), "{line}");
    }
}

/// The imported state has a wrong epoch nonce: every honest peer is refused and blamed, as
/// by cardano-node. The third address makes it an error that names our state as the cause
/// and says what to do. With the right nonce the same header passes.
#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_nonce_in_an_import_is_told_to_the_operator() {
    let (h, tip, _) = node().await;
    let honest = chain(&h, tip, 2, 1).await.remove(0).1;
    let (log, _guard) = Log::start();
    for right in [true, false] {
        let mut imported = restarted_ledger(&h).await;
        if !right {
            imported.consensus.epoch_nonce = Hash32::from_bytes([0xee; 32]);
        }
        let shadow = Arc::new(HeaderShadow::new(Arc::new(NodeMetrics::new())));
        shadow.publish(&imported);
        log.take();
        for n in 1..=4 {
            let addr = format!("192.0.2.{n}:1").parse().unwrap();
            let mut peer = PeerShadow::new(shadow.clone(), &h.node.consensus, addr);
            peer.anchor(&at(tip));
            if right {
                assert_eq!(send(&mut peer, &honest).await, Finding::Passed);
                assert_eq!(log.take(), "");
                continue;
            }
            assert!(blames(&mut peer, &honest).await, "peer {n}");
            let logged = log.take();
            let lines = |level: &str| logged.lines().filter(|l| l.contains(level)).count();
            assert_eq!(lines(" WARN "), 1, "{logged}");
            assert_eq!(lines(" ERROR "), usize::from(n == 3), "{logged}");
            if n == 3 {
                for part in [
                    "own ledger state may be wrong",
                    "import the ledger state again",
                    "made again from the stored blocks",
                ] {
                    assert!(logged.contains(part), "no {part} in {logged}");
                }
            }
        }
    }
}

/// A producer with two relays and a wrong nonce: three addresses never come. After five
/// minutes with nothing but refusals the operator is told, once. A block of a peer that is
/// applied ends it.
#[tokio::test(flavor = "multi_thread")]
async fn a_producer_with_two_relays_is_told_of_its_wrong_state() {
    let (mut h, tip, _) = node().await;
    let honest = chain(&h, tip, 2, 1).await.remove(0).1;
    h.node.ledger_state.write().await.consensus.epoch_nonce = Hash32::from_bytes([0xee; 32]);
    let shadow = h.node.header_shadow.clone();
    shadow.publish_recomputed(&*h.node.ledger_state.read().await);
    let relays: [std::net::SocketAddr; 2] = [1u8, 2].map(|n| ([192, 0, 2, n], 3001).into());
    let refuse_both = async || {
        for relay in relays {
            let mut peer = PeerShadow::new(shadow.clone(), &h.node.consensus, relay);
            peer.anchor(&at(tip));
            assert!(blames(&mut peer, &honest).await, "{relay}");
        }
    };
    let (log, _guard) = Log::start();
    let errors_after = |secs: u64| {
        let now = tokio::time::Instant::now() + std::time::Duration::from_secs(secs);
        shadow.tell_if_every_peer_is_refused(relays.iter(), now);
        log.take()
    };
    refuse_both().await;
    log.take();
    assert_eq!(errors_after(240), "");
    let error = errors_after(301);
    for part in [
        " ERROR ",
        "peers=2 minutes=5",
        "Either the peers or this node's own state are wrong",
        "import the ledger state again",
    ] {
        assert!(error.contains(part), "no {part} in {error}");
    }
    assert_eq!(errors_after(900), "", "once");

    // A right state would have applied the relays' block; this one applies a block that is
    // right by it.
    let block = chain(&h, tip, 2, 1).await.remove(0).0;
    h.deliver(&block).await;
    log.take();
    assert_eq!(errors_after(900), "", "a block of a peer was applied");
}

/// Two relays whose sessions our own state ended: a header that passes does not hold the
/// notice back, for each new session begins with some. A block that is applied does.
#[tokio::test(flavor = "multi_thread")]
async fn a_state_that_ends_the_sessions_is_told_until_a_block_is_applied() {
    for applied in [false, true] {
        let (mut h, tip, _) = node().await;
        let (block, header) = chain(&h, tip, 2, 1).await.remove(0);
        let shadow = h.node.header_shadow.clone();
        let relays: [std::net::SocketAddr; 2] = [1u8, 2].map(|n| ([192, 0, 2, n], 3001).into());
        let start = tokio::time::Instant::now();
        let look = |secs: u64| {
            let now = start + std::time::Duration::from_secs(secs);
            shadow.tell_if_our_state_ends_every_session(relays.iter(), now);
        };
        for secs in [0, 420] {
            let now = start + std::time::Duration::from_secs(secs);
            relays.iter().for_each(|relay| shadow.stalled(*relay, now));
        }
        let mut peer = PeerShadow::new(shadow.clone(), &h.node.consensus, relays[0]);
        peer.anchor(&at(tip));
        assert_eq!(send(&mut peer, &header).await, Finding::Passed);
        if applied {
            h.deliver(&block).await;
        }
        let (log, _guard) = Log::start();
        look(420);
        look(700);
        let logged = log.take();
        let told = logged
            .matches("cannot judge the headers of its peers")
            .count();
        assert_eq!(told, usize::from(!applied), "applied {applied}: {logged}");
    }
}

/// A forger beside an honest peer raises no alarm: not while the honest headers come, and
/// not while the chain stands still and the honest peer has nothing to send.
#[tokio::test(flavor = "multi_thread")]
async fn a_forger_beside_an_honest_peer_raises_no_alarm() {
    let (h, tip, slot) = node().await;
    let honest = chain(&h, tip, 2, 1).await.remove(0).1;
    let forged = second(&h, tip, slot, |hd| hd.vrf_vkey[0] ^= 1).await;
    let (forger, good) = (([192, 0, 2, 1], 3001).into(), ([192, 0, 2, 2], 3001).into());
    let (log, _guard) = Log::start();
    for sends in [true, false] {
        let shadow = Arc::new(HeaderShadow::new(Arc::new(NodeMetrics::new())));
        shadow.publish(&*h.node.ledger_state.read().await);
        let from = |addr| {
            let mut peer = PeerShadow::new(shadow.clone(), &h.node.consensus, addr);
            peer.anchor(&at(tip));
            peer
        };
        assert!(blames(&mut from(forger), &forged).await);
        if sends {
            assert_eq!(send(&mut from(good), &honest).await, Finding::Passed);
        }
        log.take();
        let later = tokio::time::Instant::now() + std::time::Duration::from_secs(1_000);
        shadow.tell_if_every_peer_is_refused([forger, good].iter(), later);
        assert_eq!(log.take(), "", "the honest peer sends: {sends}");
        // Control: without the honest peer the same forger does raise it.
        shadow.tell_if_every_peer_is_refused([forger].iter(), later);
        assert!(log.take().contains(" ERROR "));
    }
}

/// An honest peer changes to another honest chain and back while our own chain grows on
/// the first and then leaves it. No header of either chain is refused.
#[tokio::test(flavor = "multi_thread")]
async fn an_honest_peer_passes_over_forks_and_rollbacks() {
    let (mut h, tip, _) = node().await;
    // The harness puts its pool into the live ledger only. Going back to `tip` has to
    // find it too.
    h.node.reanchor_ledger_seq("the state with the pool").await;
    let first = chain(&h, tip, 2, 3).await;
    let slot = header_of(&first[0].1).slot.0;
    // From a later slot on, so with other blocks, and one more.
    let second = chain(&h, (slot, tip.1), 2, 4).await;
    let mut peer = session(&h, &at(tip));
    let mut follow = async |blocks: &[(Vec<u8>, Vec<u8>)], what: &str| {
        peer.anchor(&at(tip));
        for (_, header) in blocks {
            assert_eq!(send(&mut peer, header).await, Finding::Passed, "{what}");
        }
    };
    follow(&first, "both at the fork").await;
    follow(&second, "the peer on the other chain").await;
    for (block, _) in &first {
        h.deliver(block).await;
    }
    follow(&second, "our chain on the first").await;
    follow(&first, "the peer on ours").await;
    for (block, _) in &second {
        h.deliver(block).await;
    }
    let ours = header_of(&second[3].1);
    assert_eq!(
        h.ledger_tip_point().await,
        at((ours.slot.0, ours.header_hash)),
        "control: we changed to the longer chain"
    );
    follow(&first, "our chain on the second").await;
    follow(&second, "the peer on ours again").await;
}

/// A producer whose state has a wrong nonce forges by it, and its block passes its own check.
/// That says nothing for the state, also when the block is read back from the store: the
/// third refused address still raises the alarm. The same block from a peer does speak for
/// the state, or this test would say nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_of_our_own_does_not_speak_for_the_state_it_was_made_by() {
    let peer: std::net::SocketAddr = "127.0.0.1:3001".parse().unwrap();
    let (log, _guard) = Log::start();
    for (origin, enabled, stored, speaks) in [
        (BlockOrigin::Own, true, false, false),
        // Credentials can be taken away between the forging and the check.
        (BlockOrigin::Own, false, false, false),
        (BlockOrigin::Own, true, true, false),
        (BlockOrigin::Peer(peer.into()), false, false, true),
    ] {
        let case = format!("{origin:?}, enabled {enabled}, stored {stored}");
        let (mut h, tip, _) = node().await;
        let honest = chain(&h, tip, 2, 1).await.remove(0).1;
        if enabled {
            h.enable_forging().await;
        }
        let nonce = Hash32::from_bytes([0xee; 32]);
        h.node.ledger_state.write().await.consensus.epoch_nonce = nonce;
        let shadow = h.node.header_shadow.clone();
        shadow.publish_recomputed(&*h.node.ledger_state.read().await);
        let from = |n: u8| {
            let addr = format!("192.0.2.{n}:1").parse().unwrap();
            let mut peer = PeerShadow::new(shadow.clone(), &h.node.consensus, addr);
            peer.anchor(&at(tip));
            peer
        };
        let mut third = from(3);
        for n in [1, 2] {
            assert!(blames(&mut from(n), &honest).await, "{case}");
        }

        let forged = h.decode(&chain(&h, tip, 2, 1).await.remove(0).0).unwrap();
        if stored {
            let ledger = h.node.ledger_state.read().await;
            let verdict = h.node.validate_stored_header(&ledger, &forged, false);
            verdict.expect("right by the wrong state");
        }
        let outcome = h.node.store_and_apply_block(&forged, origin).await;
        assert!(
            matches!(outcome, BlockOutcome::Adopted { .. }),
            "{case}: {outcome:?}"
        );
        log.take();
        assert!(blames(&mut third, &honest).await, "{case}");
        let logged = log.take();
        assert_eq!(logged.contains(" ERROR "), !speaks, "{case}: {logged}");
    }
}

/// What a rolled-back header had set is gone with it: the opcert number of a
/// header on the branch the peer left counts neither for nor against the next branch.
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_takes_the_opcert_number_back() {
    let (h, tip, slot) = node().await;
    let issue = |n: u64| {
        let sigma = super::era_tag_tests::pool_credentials_with_counter(n)
            .0
            .opcert_sigma
            .clone();
        move |hd: &mut BlockHeader| {
            hd.operational_cert.sequence_number = n;
            hd.operational_cert.sigma = sigma;
        }
    };
    // Block 2 with number 1. Our own chain has 0.
    let first = second(&h, tip, slot, issue(1)).await;
    let parent = header_of(&first).header_hash;
    // The next slot the pool wins.
    let mut later = slot;
    let mut won = false;
    while !won {
        later += 1;
        signed_block(&h, CONWAY, later, 3, parent, |hd| won = wins(hd)).await;
    }
    let on_first = async |n| {
        let block = signed_block(&h, CONWAY, later, 3, parent, issue(n)).await;
        conway_wire_header(&block)
    };

    let mut peer = session(&h, &at(tip));
    assert_eq!(send(&mut peer, &first).await, Finding::Passed);
    assert_eq!(
        send(&mut peer, &on_first(0).await).await,
        Finding::Refused,
        "0 after 1"
    );

    for (n, found) in [(2, Finding::Refused), (0, Finding::Passed)] {
        let mut peer = session(&h, &at(tip));
        assert_eq!(send(&mut peer, &first).await, Finding::Passed);
        peer.anchor(&at(tip));
        let other = second(&h, tip, later, issue(n)).await;
        assert_eq!(send(&mut peer, &other).await, found, "{n} on our own 0");
    }

    let mut peer = session(&h, &at(tip));
    assert_eq!(send(&mut peer, &first).await, Finding::Passed);
    assert_eq!(
        send(&mut peer, &on_first(2).await).await,
        Finding::Passed,
        "control: 2 is right after 1"
    );
}

/// Without a header state nothing passes, whatever era the header claims, and nothing is
/// held against its hash: where the state is known the honest header passes, and the one
/// with the wrong tag is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_relabelled_header_without_a_state_leaves_nothing_behind() {
    use super::header_shadow::LeftOut;
    let (h, tip, _) = node().await;
    let honest = chain(&h, tip, 2, 1).await.remove(0).1;
    let relabelled = super::header_shadow_tests::tagged(&honest, 5);
    let unknown = at((tip.0, Hash32::from_bytes([3; 32])));
    for header in [&relabelled, &honest] {
        assert_eq!(
            send(&mut session(&h, &unknown), header).await,
            Finding::LeftOut(LeftOut::NoState)
        );
    }
    for (header, found) in [
        (&relabelled, Finding::Refused),
        (&honest, Finding::Passed),
        (&relabelled, Finding::Refused),
    ] {
        assert_eq!(send(&mut session(&h, &at(tip)), header).await, found);
    }
}

/// An import whose ledger state has no opcert counter for any pool. The pool is in the
/// stake distribution, so its counter counts as 0 (`currentIssueNo`, ouroboros-consensus
/// 5.5.0.0 `Protocol/Praos.hs` L664-672) and the header may carry certificate 0 or 1
/// (`m <= n`, `n <= m + 1`, L652-653). A higher one is refused as by cardano-node, by
/// our state: an old hot key with any number is not enough, and the honest pool that is
/// really further on is refused too, which the operator is told as with a wrong nonce.
/// The certificate each header carries is signed by the pool's cold key.
#[tokio::test(flavor = "multi_thread")]
async fn an_import_without_opcert_counters_takes_the_first_two_certificates_only() {
    let (h, tip, slot) = node().await;
    h.node
        .ledger_state
        .write()
        .await
        .consensus
        .opcert_counters
        .clear();
    let imported = restarted_ledger(&h).await;
    assert!(
        imported.consensus.opcert_counters.is_empty(),
        "control: the import has none"
    );
    let metrics = Arc::new(NodeMetrics::new());
    let shadow = Arc::new(HeaderShadow::new(metrics.clone()));
    shadow.publish(&imported);
    let mut refused = 0;
    for (issue, passes) in [(0, true), (1, true), (2, false), (464, false)] {
        let (creds, _) = super::era_tag_tests::pool_credentials_with_counter(issue);
        let header = second(&h, tip, slot, |hd| {
            hd.operational_cert.sequence_number = issue;
            hd.operational_cert.sigma = creds.opcert_sigma.clone();
        })
        .await;
        let addr = format!("192.0.2.{}:1", refused + 1).parse().unwrap();
        let mut peer = PeerShadow::new(shadow.clone(), &h.node.consensus, addr);
        peer.anchor(&at(tip));
        match verdict(&mut peer, &header).await {
            Verdict::Refused(refusal) if !passes => {
                refused += 1;
                assert!(refusal.blames, "certificate {issue}: as cardano-node");
            }
            found => assert!(
                passes && found.finding() == Finding::Passed,
                "certificate {issue}: {found:?}"
            ),
        }
    }
    let line =
        format!("dugite_chainsync_headers_refused_total{{reason=\"opcert_counter\"}} {refused}\n");
    assert!(metrics.to_prometheus().contains(&line), "{line}");
}

/// A ledger state in which the pool has stake in the snapshots and no registration in
/// them. A right state never has that shape (a pool's delegations go with it when it is
/// reaped), so this is a damaged or wrongly imported one. The pool is then left out of
/// the distribution, its honest header is refused as from an unknown pool, as
/// cardano-node refuses one by its own distribution (`VRFKeyUnknown`, ouroboros-consensus
/// 5.5.0.0 `Protocol/Praos.hs`, `doValidateVRFSignature`), and every honest peer that
/// brings it is cut off. The operator is told by the third address that our own state
/// is the likely cause. With the registration there the same header passes.
#[tokio::test(flavor = "multi_thread")]
async fn a_pool_with_stake_and_no_registration_in_the_snapshots_is_told_to_the_operator() {
    let (h, tip, _) = node().await;
    let pool = h.creds.pool_id;
    let honest = chain(&h, tip, 2, 1).await.remove(0).1;
    let (log, _guard) = Log::start();
    for registered in [true, false] {
        let mut imported = restarted_ledger(&h).await;
        let snapshots = &mut imported.epochs.snapshots;
        for snapshot in [&mut snapshots.set, &mut snapshots.mark] {
            let snapshot = snapshot.as_mut().expect("the harness has both");
            assert!(
                snapshot.pool_stake.contains_key(&pool) && snapshot.pool_params.contains_key(&pool),
                "control: the pool has stake and is registered"
            );
            if !registered {
                Arc::make_mut(&mut snapshot.pool_params).remove(&pool);
            }
        }
        let metrics = Arc::new(NodeMetrics::new());
        let shadow = Arc::new(HeaderShadow::new(metrics.clone()));
        shadow.publish(&imported);
        log.take();
        for n in 1..=3 {
            let addr = format!("192.0.2.{n}:1").parse().unwrap();
            let mut peer = PeerShadow::new(shadow.clone(), &h.node.consensus, addr);
            peer.anchor(&at(tip));
            if registered {
                assert_eq!(send(&mut peer, &honest).await, Finding::Passed);
                continue;
            }
            assert!(blames(&mut peer, &honest).await, "peer {n}");
            let logged = log.take();
            let errors = logged.lines().filter(|l| l.contains(" ERROR ")).count();
            assert_eq!(errors, usize::from(n == 3), "{logged}");
            if n == 3 {
                assert!(logged.contains("own ledger state may be wrong"), "{logged}");
            }
        }
        if !registered {
            let line = "dugite_chainsync_headers_refused_total{reason=\"unknown_pool\"} 3\n";
            assert!(metrics.to_prometheus().contains(line), "{line}");
        }
    }
}
