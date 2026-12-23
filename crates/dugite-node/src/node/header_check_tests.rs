//! The full header check ([`super::header_check`]) and the way a session uses it
//! ([`super::header_shadow`]), on headers signed with a pool's real keys.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dugite_consensus::ConsensusError;
use dugite_ledger::state::header_state::{HeaderClock, HeaderTip, HeaderViews};
use dugite_primitives::block::{Block, BlockHeader, Point};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::time::{EpochNo, SlotNo};
use dugite_primitives::value::Lovelace;

use super::era_tag_tests::{Harness, EPOCH_LENGTH};
use super::header_check::{prepare, Arrived, Chain, CryptoCheck, KnownProofs, Prepared, Wait};
use super::header_shadow::{HeaderShadow, PeerShadow, WireHeader};
use super::header_shadow_tests::send_wire;
use super::vrf_output_tests::{conway_wire_header, signed_block};

pub(super) const K: u64 = 15;
pub(super) const CONWAY: (Era, u64, u8) = (Era::Conway, 10, 7);

pub(super) fn read(n: &AtomicU64) -> u64 {
    n.load(Ordering::Relaxed)
}

pub(super) fn wins(header: &BlockHeader) -> bool {
    let value = dugite_consensus::slot_leader::vrf_leader_value(&header.vrf_result.output);
    dugite_crypto::vrf::check_leader_value_full_rational(&value, 1, 1, 1, 2)
}

/// A node with one block, and the next slot its pool wins.
pub(super) async fn node() -> (Harness, (u64, Hash32), u64) {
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

pub(super) async fn block(
    h: &Harness,
    tip: Hash32,
    slot: u64,
    edit: impl FnOnce(&mut BlockHeader),
) -> Block {
    let cbor = signed_block(h, CONWAY, slot, 2, tip, edit).await;
    h.decode(&cbor).expect("decodes")
}

/// `block` against the node's ledger, up to the cryptography.
async fn prepared(h: &Harness, block: &Block, era: Era, size: u64) -> Prepared {
    let ls = h.node.ledger_state.read().await;
    let mut views = HeaderViews::default();
    views.update(&ls, EpochNo(0));
    let own = ls.header_history();
    prepare(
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
    )
}

/// Judge `block` on top of the node's ledger.
pub(super) async fn judge(
    h: &Harness,
    block: &Block,
    era: Era,
    size: u64,
) -> Result<(), ConsensusError> {
    match prepared(h, block, era, size).await {
        Prepared::Check(check) => check.run(&h.node.consensus, &KnownProofs::default()),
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
    for (body_size, ok) in [(90_112, true), (90_113, false)] {
        let big = block(&h, tip.1, slot, |hd| hd.body_size = body_size).await;
        let got = judge(&h, &big, Era::Conway, 900).await;
        assert_eq!(got.is_ok(), ok, "{body_size}: {got:?}");
    }
    let stranger = block(&h, tip.1, slot, |hd| hd.issuer_vkey = vec![7; 32]).await;
    assert!(judge(&h, &stranger, Era::Conway, 900).await.is_err());

    // What the signature does not cover, or is the signature.
    assert!(matches!(
        judge(&h, &good, Era::Babbage, 900).await,
        Err(ConsensusError::WrongEra(_))
    ));
    judge(&h, &good, Era::Conway, 1_100)
        .await
        .expect("a header of exactly the largest size");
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

/// A forger has keys: every signature in these headers is valid for what it signs,
/// and one check is left to refuse each.
#[tokio::test(flavor = "multi_thread")]
async fn a_forgery_that_passes_every_check_but_one_is_refused_by_that_one() {
    let (h, tip, slot) = node().await;
    let nonce = h.node.ledger_state.read().await.epoch_nonce_for_slot(slot);
    let cold = dugite_crypto::keys::PaymentSigningKey::from_bytes(&[0x44; 32]).unwrap();
    let vrf = dugite_crypto::vrf::generate_vrf_keypair_from_secret(&[0x55; 32]);
    let certify = |key: &dugite_crypto::keys::PaymentSigningKey, hd: &mut BlockHeader| {
        let cert = &mut hd.operational_cert;
        cert.sigma = key.sign(&dugite_crypto::ocert::ocert_signable_bytes(
            &cert.hot_vkey,
            cert.sequence_number,
            cert.kes_period,
        ));
    };
    let pool = dugite_crypto::keys::PaymentSigningKey::from_bytes(&[0x11; 32]).unwrap();

    // Its own cold key, with a certificate it signed: a pool nobody registered.
    let stranger = block(&h, tip.1, slot, |hd| {
        hd.issuer_vkey = cold.verification_key().to_bytes().to_vec();
        certify(&cold, hd);
    })
    .await;
    let got = judge(&h, &stranger, Era::Conway, 900).await;
    assert!(
        matches!(got, Err(ConsensusError::UnregisteredPool { .. })),
        "{got:?}"
    );
    // The pool's cold key, on a certificate the forger signed.
    let certificate = block(&h, tip.1, slot, |hd| certify(&cold, hd)).await;
    let got = judge(&h, &certificate, Era::Conway, 900).await;
    assert!(
        matches!(got, Err(ConsensusError::InvalidOperationalCert)),
        "{got:?}"
    );
    // The pool's certificate, for a period that has not begun.
    let early = block(&h, tip.1, slot, |hd| {
        hd.operational_cert.kes_period = 1;
        certify(&pool, hd);
    })
    .await;
    let got = judge(&h, &early, Era::Conway, 900).await;
    assert!(
        matches!(got, Err(ConsensusError::KesPeriodBeforeCert { .. })),
        "{got:?}"
    );
    // The pool's certificate, and a signature by another KES key.
    let mut signature = block(&h, tip.1, slot, |_| {}).await;
    let (key, _) = dugite_crypto::kes::kes_keygen(&[0x66; 32]).unwrap();
    let body = dugite_serialization::encode_header_body_for_kes(&signature.header);
    signature.header.kes_signature = dugite_crypto::kes::kes_sign_bytes(&key, &body)
        .unwrap()
        .0
        .to_vec();
    let got = judge(&h, &signature, Era::Conway, 900).await;
    assert!(
        matches!(got, Err(ConsensusError::InvalidKesSignature)),
        "{got:?}"
    );
    // Another VRF key, whose proof is right.
    let key = block(&h, tip.1, slot, |hd| {
        let seed = dugite_consensus::slot_leader::vrf_input(&nonce, hd.slot);
        let (proof, output) =
            dugite_crypto::vrf::generate_vrf_proof(vrf.secret_key(), &seed).unwrap();
        hd.vrf_vkey = vrf.public_key.to_vec();
        hd.vrf_result.proof = proof.to_vec();
        hd.vrf_result.output = output.to_vec();
    })
    .await;
    let got = judge(&h, &key, Era::Conway, 900).await;
    assert!(
        matches!(got, Err(ConsensusError::VrfKeyMismatch)),
        "{got:?}"
    );
    // The proof for the slot, and the output of another.
    let output = block(&h, tip.1, slot, |hd| {
        let seed = dugite_consensus::slot_leader::vrf_input(&nonce, SlotNo(slot + 1));
        let (_, output) = dugite_crypto::vrf::generate_vrf_proof(&h.creds.vrf_skey, &seed).unwrap();
        hd.vrf_result.output = output.to_vec();
    })
    .await;
    let got = judge(&h, &output, Era::Conway, 900).await;
    assert!(
        matches!(&got, Err(ConsensusError::InvalidBlock(m)) if m == "VRF output mismatch"),
        "{got:?}"
    );
    // The proof of another slot: a proof, but not of this one.
    let proof = block(&h, tip.1, slot, |hd| {
        let seed = dugite_consensus::slot_leader::vrf_input(&nonce, SlotNo(slot + 1));
        let (proof, _) = dugite_crypto::vrf::generate_vrf_proof(&h.creds.vrf_skey, &seed).unwrap();
        hd.vrf_result.proof = proof.to_vec();
    })
    .await;
    let got = judge(&h, &proof, Era::Conway, 900).await;
    assert!(
        matches!(got, Err(ConsensusError::VrfVerification(_))),
        "{got:?}"
    );

    // All of it honest, in a slot the pool did not win.
    let mut lost = tip.0;
    let not_won = loop {
        lost += 1;
        let mut won = false;
        let b = block(&h, tip.1, lost, |hd| won = wins(hd)).await;
        if !won {
            break b;
        }
    };
    let over = |got: &Result<(), ConsensusError>| matches!(got, Err(ConsensusError::InvalidBlock(m)) if m.contains("leader eligibility"));
    let got = judge(&h, &not_won, Era::Conway, 900).await;
    assert!(over(&got), "{got:?}");
    // And in a slot it wins with all the stake, when it has a millionth.
    let good = block(&h, tip.1, slot, |_| {}).await;
    judge(&h, &good, Era::Conway, 900).await.expect("control");
    {
        let mut ls = h.node.ledger_state.write().await;
        let snapshots = &mut ls.epochs.snapshots;
        for s in [&mut snapshots.set, &mut snapshots.mark] {
            s.as_mut()
                .unwrap()
                .pool_stake
                .insert(Hash28::from_bytes([9; 28]), Lovelace(1_000_000_000_000));
        }
    }
    let got = judge(&h, &good, Era::Conway, 900).await;
    assert!(over(&got), "{got:?}");

    // A checkpoint for its number, with its hash and with another.
    let (h, tip, slot) = {
        let (mut h, tip, slot) = node().await;
        let good = block(&h, tip.1, slot, |_| {}).await;
        let at = |hash| std::collections::HashMap::from([(good.header.block_number.0, hash)]);
        h.node.consensus.set_checkpoints(at(*good.hash()));
        judge(&h, &good, Era::Conway, 900).await.expect("its hash");
        h.node
            .consensus
            .set_checkpoints(at(Hash32::from_bytes([8; 32])));
        (h, tip, slot)
    };
    let good = block(&h, tip.1, slot, |_| {}).await;
    let got = judge(&h, &good, Era::Conway, 900).await;
    assert!(
        matches!(got, Err(ConsensusError::CheckpointMismatch { .. })),
        "{got:?}"
    );
    // `validateEnvelope` looks at it: before the era, and without the
    // cryptography, which not every era's headers get here.
    for era in [Era::Conway, Era::Alonzo] {
        let got = prepared(&h, &good, era, 900).await;
        assert!(
            matches!(
                got,
                Prepared::Bad(ConsensusError::CheckpointMismatch { .. })
            ),
            "{era:?}"
        );
    }
}

/// `checkTime`: a slot is judged when it is before the end of the forecast range,
/// `3k/f` slots after the one that follows the intersection.
#[tokio::test(flavor = "multi_thread")]
async fn the_last_slot_of_the_forecast_range_is_judged_and_the_next_one_waits() {
    let (h, tip, _) = node().await;
    let ls = h.node.ledger_state.read().await;
    let mut views = HeaderViews::default();
    views.update(&ls, EpochNo(0));
    let own = ls.header_history();
    let end = tip.0 + 1 + 3 * K * 2;
    for (slot, waits) in [(end - 1, false), (end, true)] {
        let header = BlockHeader {
            slot: SlotNo(slot),
            ..block(&h, tip.1, tip.0 + 1, |_| {}).await.header
        };
        let got = prepare(
            &HeaderClock::of(&ls),
            &views,
            ls.security_param,
            &h.node.consensus,
            &Chain {
                intersection: own.current().mark(),
                parent: own.current(),
            },
            &Arrived {
                header: &header,
                era: Era::Conway,
                size: 900,
            },
        );
        match got {
            Prepared::Check(_) => assert!(!waits, "slot {slot} is judged"),
            Prepared::Wait(Wait::ForecastRange) => assert!(waits, "slot {slot} waits"),
            Prepared::Wait(w) => panic!("slot {slot}: {w:?}"),
            Prepared::Bad(e) => panic!("slot {slot}: {e}"),
            Prepared::OlderEra => panic!("slot {slot}: not a Praos header"),
        }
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
    let start = own.current().tip();
    for (blocks, uncounted, due) in [
        (K - 1, None, Some(Era::Babbage)),
        (K, None, Some(Era::Conway)),
        // Loaded after the deadline: the count may be short, or is enough already.
        (0, start, None),
        (K - 1, start, None),
        (K, start, Some(Era::Conway)),
    ] {
        let mut intersection = own.current().mark();
        intersection.after_voting.blocks = blocks;
        intersection.after_voting.uncounted = uncounted;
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
            let case = format!(
                "{blocks} blocks, uncounted {uncounted:?}, a {} header",
                b.era
            );
            match got {
                Prepared::Check(_) => assert_eq!(Some(b.era), due, "{case}"),
                Prepared::Bad(ConsensusError::WrongEra(_)) => {
                    assert!(due.is_some_and(|due| due != b.era), "{case}")
                }
                Prepared::Wait(Wait::UnknownVotes(at)) => {
                    assert_eq!((due, Some(at)), (None, start), "{case}")
                }
                Prepared::Bad(e) => panic!("{case}: {e}"),
                Prepared::Wait(w) => panic!("{case}: waits, {w:?}"),
                Prepared::OlderEra => panic!("{case}: not a Praos header"),
            }
        }
    }
}

pub(super) fn wire(h: &Harness, cbor: &[u8]) -> (HeaderTip, Vec<u8>) {
    let block = h.decode(cbor).expect("decodes");
    (HeaderTip::from(&block.header), conway_wire_header(cbor))
}

pub(super) async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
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
            &wrong,
            "127.0.0.1:1".parse().unwrap(),
        );
        peer.anchor(&Point::Specific(
            dugite_primitives::time::SlotNo(tip.0),
            tip.1,
        ));
        if ledger_first {
            h.deliver(&cbor).await;
        }
        send_wire(
            &mut peer,
            &WireHeader {
                tip: at,
                prev_hash: None,
                wrapped: &header,
            },
        )
        .await;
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
        &h.node.consensus,
        "127.0.0.1:1".parse().unwrap(),
    );
    peer.anchor(&h.ledger_tip_point().await);
    send_wire(
        &mut peer,
        &WireHeader {
            tip: at,
            prev_hash: None,
            wrapped: &header,
        },
    )
    .await;
    eventually("accepted", || read(&m.header_check_accepted_total) == 1).await;
    // Not for what the header is: our clock, or our tip.
    h.node.header_shadow.refused_by_ledger(
        at.hash,
        Era::Conway,
        &ConsensusError::FutureBlock {
            current: 0,
            block: slot,
        },
    );
    assert_eq!(read(&m.header_check_missed_total), 0);
    for _ in 0..2 {
        h.node.header_shadow.refused_by_ledger(
            at.hash,
            Era::Conway,
            &ConsensusError::DoesNotExtendChain,
        );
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
    let consensus = h.node.consensus.clone();
    let session = |shadow: &Arc<HeaderShadow>, at: &Point| {
        let mut p = PeerShadow::new(shadow.clone(), &consensus, "127.0.0.1:1".parse().unwrap());
        p.anchor(at);
        p
    };
    let point = h.ledger_tip_point().await;
    let mut liar = session(&h.node.header_shadow, &point);
    let mut honest = session(&h.node.header_shadow, &point);
    send_wire(
        &mut honest,
        &WireHeader {
            tip: at,
            prev_hash: None,
            wrapped: &header,
        },
    )
    .await;
    assert_eq!((header[0], header[1]), (0x82, 6));
    header[1] = 5;
    send_wire(
        &mut liar,
        &WireHeader {
            tip: at,
            prev_hash: None,
            wrapped: &header,
        },
    )
    .await;
    assert_eq!(read(&m.header_check_refused_total), 1);
    h.deliver(&cbor).await;
    assert_eq!(h.ledger_tip_point().await.slot().unwrap().0, slot);
    eventually("accepted", || read(&m.header_check_accepted_total) == 1).await;
    // Again, now that our chain has the block.
    let mut late = session(&h.node.header_shadow, &point);
    send_wire(
        &mut late,
        &WireHeader {
            tip: at,
            prev_hash: None,
            wrapped: &header,
        },
    )
    .await;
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
        &h.node.consensus,
        "127.0.0.1:1".parse().unwrap(),
    );
    let send = async |peer: &mut PeerShadow, i: usize| {
        let arrived = WireHeader {
            tip: chain[i].0,
            prev_hash: None,
            wrapped: &chain[i].1,
        };
        send_wire(peer, &arrived).await;
    };
    let at = |i: usize| Point::Specific(chain[i].0.slot, chain[i].0.hash);
    peer.anchor(&h.ledger_tip_point().await);
    for i in 0..3 {
        send(&mut peer, i).await;
    }
    eventually("three accepted", || {
        read(&m.header_check_accepted_total) == 3
    })
    .await;

    // Back to a header we do not have, then on from there.
    peer.anchor(&at(0));
    send(&mut peer, 1).await;
    h.deliver(&chain[0].2).await;
    h.deliver(&chain[1].2).await;
    let before = read(&m.header_check_states_compared_total);
    send(&mut peer, 2).await;
    assert!(read(&m.header_check_states_compared_total) >= before + 2);

    // A new session at each point we have.
    for i in 0..2 {
        let mut other = PeerShadow::new(
            h.node.header_shadow.clone(),
            &h.node.consensus,
            "127.0.0.1:2".parse().unwrap(),
        );
        other.anchor(&at(i));
        send(&mut other, i + 1).await;
    }
    assert_eq!(read(&m.header_check_unmeasured_no_state_total), 0);
    assert_eq!(read(&m.header_check_refused_total), 0);
    assert_eq!(read(&m.header_check_state_mismatches_total), 0);

    // A point that is on neither chain.
    peer.anchor(&Point::Specific(
        chain[1].0.slot,
        Hash32::from_bytes([3; 32]),
    ));
    send(&mut peer, 2).await;
    assert_eq!(read(&m.header_check_unmeasured_no_state_total), 1);
    assert_eq!(read(&m.header_check_refused_total), 0);
}

/// Of a header whose signatures and proof are known, everything the chain decides is
/// judged again. What is known is of this header with this epoch nonce only, and a
/// failure is not kept.
#[tokio::test(flavor = "multi_thread")]
async fn known_proofs_excuse_nothing_else() {
    let (h, tip, slot) = node().await;
    let check = async |edit: fn(&mut BlockHeader)| {
        let b = block(&h, tip.1, slot, edit).await;
        match prepared(&h, &b, Era::Conway, 900).await {
            Prepared::Check(check) => check,
            _ => panic!("only the cryptography is left"),
        }
    };
    let good = check(|_| {}).await;
    let known = KnownProofs::default();
    let engine = &h.node.consensus;
    for _ in 0..2 {
        good.run(engine, &known).expect("control");
        assert!(known.contains(&good.proofs()));
    }

    type Edit = fn(&mut CryptoCheck);
    let edits: [(&str, Edit); 5] = [
        ("a higher opcert counter", |c| {
            let pool = dugite_primitives::hash::blake2b_224(&c.header.issuer_vkey);
            c.counters.insert(pool, 5);
        }),
        ("no such pool", |c| {
            c.issuer = None;
            c.counters.clear();
        }),
        ("another VRF key", |c| {
            c.issuer.as_mut().unwrap().vrf_keyhash = Hash32::from_bytes([1; 32]);
        }),
        ("no stake", |c| c.issuer.as_mut().unwrap().pool_stake = 0),
        ("a newer protocol", |c| c.protocol_major = 99),
    ];
    for (what, edit) in edits {
        let mut other = good.clone();
        edit(&mut other);
        assert_eq!(other.proofs(), good.proofs(), "control: known");
        let again = other.run(engine, &known).expect_err(what);
        let first = other.run(engine, &KnownProofs::default()).expect_err(what);
        assert_eq!(again.to_string(), first.to_string(), "{what}");
    }
    let mut short = engine.clone();
    short.max_kes_evolutions = 0;
    let expired = good.run(&short, &known);
    assert!(
        matches!(expired, Err(ConsensusError::KesExpired { .. })),
        "{expired:?}"
    );

    let mut nonce = good.clone();
    nonce.header.epoch_nonce = Hash32::from_bytes([9; 32]);
    let opcert = check(|hd| hd.operational_cert.sigma[0] ^= 1).await;
    // The helper signs last, so this one is changed afterwards, as is its hash.
    let mut kes = good.clone();
    kes.header.kes_signature[0] ^= 1;
    kes.header.header_hash = Hash32::from_bytes([8; 32]);
    let proof = check(|hd| hd.vrf_result.proof[0] ^= 1).await;
    for (what, wrong) in [
        ("the epoch nonce", *nonce),
        ("the opcert signature", *opcert),
        ("the KES signature", *kes),
        ("the VRF proof", *proof),
    ] {
        for _ in 0..2 {
            wrong.run(engine, &known).expect_err(what);
            assert!(!known.contains(&wrong.proofs()), "{what}");
        }
    }
}

#[test]
fn only_the_newest_proofs_are_kept() {
    let key = |n: usize| {
        let mut hash = [0; 32];
        hash[..8].copy_from_slice(&(n as u64).to_be_bytes());
        (Hash32::from_bytes(hash), Era::Conway, Hash32::ZERO)
    };
    let known = KnownProofs::default();
    for n in 0..=KnownProofs::MOST {
        known.add(key(n));
        known.add(key(n));
    }
    assert!(!known.contains(&key(0)));
    assert!(known.contains(&key(1)) && known.contains(&key(KnownProofs::MOST)));
}
