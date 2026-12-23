//! A block of our own goes through the same function as a peer's (`store_and_apply_block`): it is
//! held to the same rules, and only a peer is blamed (Haskell's `noPunishment`,
//! `NodeKernel/Forge.hs` L275, ouroboros-consensus 5.5.0.0).

use std::sync::atomic::{AtomicU64, Ordering};

use dugite_primitives::block::{Block, Point};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;

use super::announce_order_tests::{fund, input};
use super::era_tag_tests::{pool_credentials_with_counter, Harness, EPOCH_LENGTH};
use super::startup_replay_tests::{signed_spend, spender};
use super::{BlockOrigin, BlockOutcome};

const PV: u64 = 10;

fn origins() -> [BlockOrigin; 2] {
    let peer: std::net::SocketAddr = "127.0.0.1:3001".parse().unwrap();
    [BlockOrigin::Own, BlockOrigin::Peer(peer.into())]
}

fn count(c: &AtomicU64) -> u64 {
    c.load(Ordering::Relaxed)
}

/// A strict node on one block, and a valid next block.
async fn node_and_next() -> (Harness, Point, Block) {
    node_and_next_with(0).await
}

/// As [`node_and_next`], the next block with a certificate of this counter, which the chain
/// has seen too.
async fn node_and_next_with(certificate: u64) -> (Harness, Point, Block) {
    let mut h = Harness::new(PV).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    h.creds = pool_credentials_with_counter(certificate).0;
    set_chain_counter(&h, certificate).await;
    let (_, cbor) = h
        .honest_leader_block(Era::Conway, PV, tip.0 + 1, tip.0 + 100, 2, tip.1)
        .await;
    h.node.consensus.set_strict_verification(true);
    let block = h.decode(&cbor).expect("decodes");
    (h, Point::Specific(SlotNo(tip.0), tip.1), block)
}

/// The counter of the pool's last certificate, in the ledger state at the tip.
async fn set_chain_counter(h: &Harness, n: u64) {
    let mut ls = h.node.ledger_state.write().await;
    ls.consensus.opcert_counters.insert(h.creds.pool_id, n);
}

async fn chain_counter(h: &Harness) -> Option<u64> {
    let ls = h.node.ledger_state.read().await;
    ls.consensus.opcert_counters.get(&h.creds.pool_id).copied()
}

async fn assert_at(h: &Harness, tip: &Point) {
    assert_eq!(h.ledger_tip_point().await, *tip);
    assert_eq!(h.chain_db_tip_point().await, *tip);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_valid_block_is_adopted_once_from_either_origin() {
    for origin in origins() {
        let (mut h, _, block) = node_and_next().await;
        let tip = Point::Specific(block.slot(), *block.hash());
        let m = h.node.metrics.clone();
        let counted = || (count(&m.blocks_forged), count(&m.blocks_received));
        // The harness's first block came from a peer.
        assert_eq!(counted(), (0, 1), "control");
        let outcome = h.node.store_and_apply_block(&block, origin).await;
        assert!(
            matches!(outcome, BlockOutcome::Adopted { deferred: None }),
            "{origin:?}"
        );
        assert_at(&h, &tip).await;
        let own = origin == BlockOrigin::Own;
        assert_eq!(counted(), if own { (1, 1) } else { (0, 2) }, "{origin:?}");

        let again = h.node.store_and_apply_block(&block, origin).await;
        assert!(matches!(again, BlockOutcome::NotSelected), "{origin:?}");
        assert_at(&h, &tip).await;
        assert!(h.peer_rx.try_recv().is_err(), "nobody is blamed");
    }
}

/// A certificate counter behind the chain's (`CounterTooSmallOCERT`), or more than one ahead of
/// it (`CounterOverIncrementedOCERT`). The forge adopted and announced such blocks, which every
/// peer refuses.
#[tokio::test(flavor = "multi_thread")]
async fn a_header_the_chain_refuses_is_refused_from_either_origin() {
    for (certificate, chain, reason) in [(0, 1, "regression"), (2, 0, "over-incremented")] {
        for origin in origins() {
            let (mut h, parent, block) = node_and_next_with(certificate).await;
            set_chain_counter(&h, chain).await;
            let outcome = h.node.store_and_apply_block(&block, origin).await;
            let BlockOutcome::Refused {
                why,
                blames_transactions,
            } = outcome
            else {
                panic!("{origin:?}: {outcome:?}");
            };
            assert!(why.contains(reason), "{why}");
            // As in Haskell, which removes the transactions of any refused block of its own.
            assert!(blames_transactions);
            assert_at(&h, &parent).await;
            assert_eq!(chain_counter(&h).await, Some(chain));
            assert!(h.is_marked_invalid(block.hash()).await);
            let own = origin == BlockOrigin::Own;
            assert_eq!(h.peer_rx.try_recv().is_err(), own, "{origin:?}");
            if own {
                assert!(!h.node.chain_db.read().await.has_block(block.hash()));
                let again = h.node.store_and_apply_block(&block, origin).await;
                assert!(matches!(again, BlockOutcome::KnownInvalid(_)), "{again:?}");
            }
        }
    }
    // Control: it is the counter. The chain's own, and the next one, are good.
    for (certificate, chain) in [(0, 0), (1, 0)] {
        for origin in origins() {
            let (mut h, _, block) = node_and_next_with(certificate).await;
            set_chain_counter(&h, chain).await;
            let outcome = h.node.store_and_apply_block(&block, origin).await;
            assert!(matches!(outcome, BlockOutcome::Adopted { .. }));
            assert_eq!(chain_counter(&h).await, Some(certificate));
        }
    }
}

/// Our certificate `n`, signed for a KES period that is not the one it names.
fn signed_for_another_kes_period(n: u64) -> crate::forge::BlockProducerCredentials {
    let mut creds = pool_credentials_with_counter(n).0;
    let cold = dugite_crypto::keys::PaymentSigningKey::from_bytes(&[0x11; 32]).expect("cold key");
    assert_eq!(cold.verification_key().to_bytes().to_vec(), creds.cold_vkey);
    let kes_vkey: [u8; 32] = creds.kes_vkey.as_slice().try_into().expect("32 bytes");
    let other = creds.opcert_kes_period + 1;
    creds.opcert_sigma = cold.sign(&dugite_crypto::ocert::ocert_signable_bytes(
        &kes_vkey, n, other,
    ));
    creds
}

/// The pool's credentials with a VRF key that it has not registered.
fn with_another_vrf_key(n: u64) -> crate::forge::BlockProducerCredentials {
    let mut creds = pool_credentials_with_counter(n).0;
    let other = dugite_crypto::vrf::generate_vrf_keypair_from_secret(&[0x77; 32]);
    creds.vrf_skey = *other.secret_key();
    creds.vrf_vkey = other.public_key;
    creds
}

/// The producer of a pool whose certificate, or VRF key, the chain does not take: each block it makes is
/// refused, it stays on its chain and tries again in the next slot it leads. With a good
/// certificate its next block is adopted.
#[tokio::test(flavor = "multi_thread")]
async fn a_producer_with_a_wrong_certificate_stays_on_its_chain() {
    let cases = [
        ("two ahead", 0, pool_credentials_with_counter(2).0),
        ("behind", 1, pool_credentials_with_counter(0).0),
        ("another KES period", 0, signed_for_another_kes_period(1)),
        ("another VRF key", 0, with_another_vrf_key(1)),
    ];
    for (what, chain, wrong) in cases {
        let mut h = Harness::new(PV).await;
        let tip = h.bootstrap(Era::Conway, PV).await;
        h.enable_forging().await;
        h.node.consensus.set_strict_verification(true);
        set_chain_counter(&h, chain).await;
        let parent = h.ledger_tip_point().await;
        let stored = h.node.chain_db.read().await.volatile_block_count();
        let (announced, mut announcements) = tokio::sync::broadcast::channel(64);
        h.node.block_announcement_tx = Some(announced);
        h.node.forging.replace(Some(wrong)).await;

        let m = h.node.metrics.clone();
        let led = || count(&m.leader_checks_total) - count(&m.leader_checks_not_elected);
        let mut slot = tip.0 + 1;
        while led() < 3 {
            assert!(
                slot < EPOCH_LENGTH - 20,
                "{what}: the pool leads three slots"
            );
            h.node.try_forge_block_at(SlotNo(slot)).await;
            slot += 1;
            assert_at(&h, &parent).await;
        }
        assert_eq!(count(&m.forge_failures), 3, "{what}");
        assert_eq!(count(&m.header_validation_failures_total), 3, "{what}");
        assert_eq!(count(&m.blocks_forged), 0, "{what}");
        assert_eq!(chain_counter(&h).await, Some(chain), "{what}");
        let left = h.node.chain_db.read().await.volatile_block_count();
        assert_eq!(left, stored, "{what}: nothing stays stored");
        assert!(announcements.try_recv().is_err(), "{what}: announced");
        assert!(h.peer_rx.try_recv().is_err(), "{what}: a peer is blamed");

        let good = pool_credentials_with_counter(chain + 1).0;
        h.node.forging.replace(Some(good)).await;
        let adopted = h.forge_first_block_in(slot, EPOCH_LENGTH - 1).await;
        let (slot, hash) = adopted.expect("the good certificate's block");
        assert_at(&h, &Point::Specific(SlotNo(slot), hash)).await;
        assert_eq!(chain_counter(&h).await, Some(chain + 1), "{what}");
        assert_eq!(count(&m.blocks_forged), 1, "{what}");
        assert!(announcements.try_recv().is_ok(), "{what}: not announced");
    }
}

/// The ledger is not at the parent of our block although the ChainDB is. The block is taken off
/// the chain again, it is not held to be invalid, and forging goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_forged_block_the_ledger_cannot_judge_is_withdrawn() {
    let (mut h, parent, ahead) = node_and_next().await;
    h.enable_forging().await;
    let cbor = ahead.raw_cbor.clone().expect("its bytes");
    let (slot, hash) = (ahead.slot(), *ahead.hash());
    {
        let mut db = h.node.chain_db.write().await;
        let prev = *ahead.prev_hash();
        db.add_block(hash, slot, ahead.block_number(), prev, cbor)
            .expect("stored");
    }
    let chain = Point::Specific(slot, hash);
    let ours = h.forge_at(Era::Conway, PV, slot.0 + 1, 3, hash).await;
    let ours = h.decode(&ours).expect("decodes");

    let outcome = h.node.store_and_apply_block(&ours, BlockOrigin::Own).await;
    assert!(
        matches!(outcome, BlockOutcome::NotConnecting),
        "{outcome:?}"
    );
    h.node.settle_forged_block(&ours, outcome).await;

    assert_eq!(h.chain_db_tip_point().await, chain);
    assert_eq!(h.ledger_tip_point().await, parent);
    assert!(!h.node.chain_db.read().await.has_block(ours.hash()));
    assert!(!h.is_marked_invalid(ours.hash()).await);
    let m = &h.node.metrics;
    assert_eq!(count(&m.forge_failures), 1);
}

/// The selected chain is a block ahead of the ledger. A block on the ledger's tip would lose to
/// it, so none is made; the slots count as missed, and forging goes on once the two agree.
#[tokio::test(flavor = "multi_thread")]
async fn no_block_is_made_while_the_ledger_is_behind_the_selected_chain() {
    let (mut h, parent, ahead) = node_and_next().await;
    h.enable_forging().await;
    {
        let cbor = ahead.raw_cbor.clone().expect("its bytes");
        let (hash, prev) = (*ahead.hash(), *ahead.prev_hash());
        let mut db = h.node.chain_db.write().await;
        db.add_block(hash, ahead.slot(), ahead.block_number(), prev, cbor)
            .expect("stored");
    }
    let chain = h.chain_db_tip_point().await;
    assert_ne!(chain, parent);
    let m = h.node.metrics.clone();
    let from = ahead.slot().0 + 1;
    let missed = count(&m.forge_slots_missed_total);
    assert_eq!(h.forge_first_block_in(from, from + 12).await, None);
    assert_eq!(count(&m.forge_slots_missed_total), missed + 12);
    assert_eq!(count(&m.leader_checks_total), 0);
    assert_eq!(h.chain_db_tip_point().await, chain);

    let mut db = h.node.chain_db.write().await;
    db.rollback_to_point(&parent).expect("cut");
    drop(db);
    let forged = h.forge_first_block_in(from + 12, EPOCH_LENGTH - 1).await;
    assert!(forged.is_some(), "forging goes on");
}

/// What is wrong here is not the block its hash names: nothing is stored and the hash is not
/// marked. A wrong era tag is not the fault of the transactions.
#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_tag_or_body_is_refused_before_storage_from_either_origin() {
    for origin in origins() {
        for wrong_era in [true, false] {
            let (mut h, parent, good) = node_and_next().await;
            let mut bad = good.clone();
            if wrong_era {
                bad.era = Era::Babbage;
            } else {
                bad.header.body_hash = Hash32::from_bytes([9; 32]);
            }
            let outcome = h.node.store_and_apply_block(&bad, origin).await;
            let BlockOutcome::Refused {
                blames_transactions,
                ..
            } = outcome
            else {
                panic!("{origin:?}, wrong era {wrong_era}: {outcome:?}");
            };
            assert_eq!(blames_transactions, !wrong_era);
            assert_at(&h, &parent).await;
            assert!(!h.node.chain_db.read().await.has_block(bad.hash()));
            assert!(!h.is_marked_invalid(bad.hash()).await);
            let own = origin == BlockOrigin::Own;
            assert_eq!(h.peer_rx.try_recv().is_err(), own, "{origin:?}");

            let outcome = h.node.store_and_apply_block(&good, origin).await;
            assert!(matches!(outcome, BlockOutcome::Adopted { .. }));
        }
    }
}

/// With the disk nearly full nothing is stored, our own block neither. Forging goes on, and
/// adopts again once there is room.
#[tokio::test(flavor = "multi_thread")]
async fn a_forged_block_is_not_stored_while_the_disk_is_nearly_full() {
    let mut h = Harness::new(PV).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    h.enable_forging().await;
    let parent = h.ledger_tip_point().await;
    h.node.ingestion_paused.store(true, Ordering::Relaxed);
    assert_eq!(h.forge_first_block_in(tip.0 + 1, tip.0 + 30).await, None);
    let m = h.node.metrics.clone();
    assert!(
        count(&m.leader_checks_total) > count(&m.leader_checks_not_elected),
        "control: the pool led a slot"
    );
    assert_at(&h, &parent).await;

    h.node.ingestion_paused.store(false, Ordering::Relaxed);
    let forged = h.forge_first_block_in(tip.0 + 30, tip.0 + 60).await;
    assert!(forged.is_some());
    assert!(h.peer_rx.try_recv().is_err(), "nobody is blamed");
}

/// What the forge makes of every outcome: whose transactions leave the mempool, and which
/// counter moves.
#[tokio::test(flavor = "multi_thread")]
async fn the_forge_settles_every_outcome() {
    let refused = |blames_transactions| BlockOutcome::Refused {
        why: "test".into(),
        blames_transactions,
    };
    let known = || BlockOutcome::KnownInvalid("test".into());
    // (outcome, the hash is in the invalid set, evicted, not adopted, failed)
    let cases = [
        (BlockOutcome::Adopted { deferred: None }, false, false, 0, 0),
        (BlockOutcome::NotSelected, false, false, 1, 0),
        // The chain did not move: a switch that did not bring our block.
        (BlockOutcome::Switched, false, false, 1, 0),
        (BlockOutcome::Switched, true, true, 0, 1),
        (known(), true, true, 0, 1),
        (known(), false, false, 0, 1),
        (refused(true), false, true, 0, 1),
        (refused(false), false, false, 0, 1),
        (BlockOutcome::NotStored("test".into()), false, false, 0, 1),
        (BlockOutcome::IngestionPaused, false, false, 0, 1),
        (BlockOutcome::NotConnecting, false, false, 0, 1),
    ];
    for (outcome, marked, evicted, not_adopted, failed) in cases {
        let (mut h, parent, mut block) = node_and_next().await;
        h.enable_forging().await;
        fund(&h, &[0x5e]).await;
        let tx = signed_spend(&spender(), input(0x5e), 10_000_000);
        let id = tx.hash;
        h.node.mempool.add_tx(id, tx.clone(), 200).expect("pooled");
        block.transactions = vec![tx];
        if marked {
            let at = (block.slot(), *block.hash());
            let cause = super::InvalidCause::Block;
            h.node.mark_block_invalid(at, "test", cause).await;
        }
        let what = format!("{outcome:?}, marked {marked}");
        h.node.settle_forged_block(&block, outcome).await;

        assert_eq!(h.node.mempool.contains(&id), !evicted, "{what}");
        let m = &h.node.metrics;
        let lost = count(&m.forge_race_lost) + count(&m.forge_deferred);
        assert_eq!(lost, not_adopted, "{what}");
        assert_eq!(count(&m.forge_failures), failed, "{what}");
        assert_eq!(count(&m.blocks_forged), 0, "{what}: counted at the apply");
        assert_at(&h, &parent).await;
    }
}
