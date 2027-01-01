//! What the leadership check takes from the ledger ([`ForgeFacts`]) is what the ledger itself
//! answers, for every slot, and the block is built on the tip the check was made on.

use std::sync::atomic::Ordering;
use std::time::Duration;

use dugite_ledger::{BlockValidationMode, LedgerState};
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::time::SlotNo;
use dugite_primitives::value::Lovelace;

use super::era_tag_tests::{pool_credentials, Harness, EPOCH_LENGTH};
use super::forge_check::ForgeFacts;
use super::forging_reload_tests::leader_slot;

/// For every slot of four epochs, the ledger's own answers against the facts taken once.
/// Gives the eras and the numbers of different nonces and stakes met.
fn compare(ls: &LedgerState, pool: &Hash28) -> (Vec<Era>, usize, usize) {
    let facts = ForgeFacts::of(ls, pool);
    let (mut eras, mut nonces, mut stakes) = (vec![], vec![], vec![]);
    for slot in 0..4 * EPOCH_LENGTH {
        let era = ls.era_at_slot_after_tick(slot);
        let nonce = ls.epoch_nonce_for_slot(slot);
        let stake = ls.pool_distribution_for_slot(slot, pool);
        let at = facts.leadership_at(slot);
        assert_eq!(facts.epoch_of_slot(slot), ls.epoch_of_slot(slot));
        assert_eq!(facts.era_at_slot(slot), era, "slot {slot}");
        assert_eq!(at.epoch_nonce, nonce, "slot {slot}");
        assert_eq!((at.pool_stake, at.total_active_stake), stake, "slot {slot}");
        eras.push(era);
        nonces.push(nonce);
        stakes.push(stake);
    }
    // The forger reads a copy.
    let copied = ForgeFacts::of(&ls.clone_for_mempool(), pool);
    for slot in [0, EPOCH_LENGTH] {
        let (at, in_copy) = (facts.leadership_at(slot), copied.leadership_at(slot));
        assert_eq!(in_copy.epoch_nonce, at.epoch_nonce);
        assert_eq!(in_copy.pool_stake, at.pool_stake);
        assert_eq!(in_copy.total_active_stake, at.total_active_stake);
    }
    eras.dedup();
    nonces.dedup();
    stakes.dedup();
    (eras, nonces.len(), stakes.len())
}

/// A ledger in epoch 0 whose next epoch has another stake distribution and nonce, and its pool.
async fn ledger(era: Era, pv: u64) -> (Harness, Hash28) {
    let mut h = Harness::new(pv).await;
    let tip = h.bootstrap(era, pv).await;
    assert!(tip.0 < EPOCH_LENGTH, "control: epoch 0");
    h.enable_forging().await;
    let pool = pool_credentials().0.pool_id;
    let mut ls = h.node.ledger_state.write().await;
    let mark = ls.epochs.snapshots.mark.as_mut().expect("a mark");
    let stake = mark.pool_stake.get_mut(&pool).expect("the pool");
    *stake = Lovelace(stake.0 / 2 + 1);
    // Frozen since the genesis, it would give the next epoch this one's nonce.
    ls.consensus.candidate_nonce = Hash32::from_bytes([7; 32]);
    drop(ls);
    (h, pool)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_facts_are_the_ledgers_answers_around_a_boundary() {
    let (h, pool) = ledger(Era::Conway, 10).await;
    let mut ls = h.node.ledger_state.write().await;
    // This epoch's, the next one's, and from there on this one's again: no forecast.
    assert_eq!(compare(&ls, &pool), (vec![Era::Conway], 3, 3));

    // `mark` stands in for `set`; without either the live delegations answer.
    let set = ls.epochs.snapshots.set.take();
    assert_eq!(compare(&ls, &pool).2, 1);
    ls.epochs.snapshots.mark = None;
    let delegator = Hash32::from_bytes([0x77; 32]);
    ls.certs.delegations.insert(delegator, pool);
    ls.certs.pool_params = set.as_ref().expect("a set").pool_params.clone();
    let stakes = &mut ls.certs.stake_distribution.stake_map;
    stakes.insert(delegator, Lovelace(1_000));
    assert!(ls.pool_distribution_for_slot(0, &pool).0 > 0, "control");
    assert_eq!(compare(&ls, &pool).2, 1);
    ls.epochs.snapshots.set = set;
    compare(&ls, &pool);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_facts_are_the_ledgers_answers_around_a_hard_fork() {
    let (h, pool) = ledger(Era::Babbage, 8).await;
    h.schedule_hard_fork(9).await;
    let mut ls = h.node.ledger_state.write().await;
    let (eras, nonces, _) = compare(&ls, &pool);
    assert_eq!((eras, nonces), (vec![Era::Babbage, Era::Conway], 3));

    // Hard forks at an epoch, more than one ahead of the tip.
    let at = [(Era::Conway, 1), (Era::Dijkstra, 3)];
    ls.set_hard_fork_triggers(at.into_iter().collect());
    let all = vec![Era::Babbage, Era::Conway, Era::Dijkstra];
    assert_eq!(compare(&ls, &pool).0, all);
    ls.set_hard_fork_triggers([(Era::Conway, 3)].into_iter().collect());
    assert_eq!(compare(&ls, &pool).0, vec![Era::Babbage, Era::Conway]);
}

/// A block becomes visible while the check waits for the ChainDB: the check takes the tip and
/// the ledger there in one look, so it is built on. With the parent of one tip and the state of
/// another it would be a block that nobody adopts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_applied_during_the_check_is_built_on() {
    let mut h = Harness::new(10).await;
    let tip = h.bootstrap(Era::Conway, 10).await;
    h.enable_forging().await;
    let (at, cbor) = h
        .honest_leader_block(Era::Conway, 10, tip.0 + 1, tip.0 + 100, 2, tip.1)
        .await;
    let between = h.decode(&cbor).expect("decodes");
    let slot = leader_slot(&h, at + 1).await;
    assert!(slot < EPOCH_LENGTH, "control: the same epoch");

    let ledger = h.node.ledger_state.clone();
    let seq = h.node.ledger_seq.clone();
    let fragment = h.node.chain_fragment.clone();
    let chain_db = h.node.chain_db.clone();
    h.node.copy_ledger_for_forger().await;
    let mut forger = h.node.new_forger();
    let forging = h.node.forging.clone();
    let session = forging.begin().await.expect("credentials");
    let mut db = chain_db.write().await;
    let mut forge = Box::pin(forger.forge(&session, SlotNo(slot)));
    let waits = tokio::time::timeout(Duration::from_millis(500), &mut forge).await;
    assert!(waits.is_err(), "the check waits for the ChainDB");
    let delta = ledger
        .write()
        .await
        .apply_block_with_delta(&between, BlockValidationMode::ValidateAll)
        .expect("applies");
    seq.write().await.push(delta);
    fragment.write().await.push(between.header.clone());
    let selected = db.add_block(
        *between.hash(),
        between.slot(),
        between.block_number(),
        *between.prev_hash(),
        cbor,
    );
    assert!(selected.expect("stored"), "it is the tip");
    let at = Point::Specific(between.slot(), *between.hash());
    assert_eq!(db.show_chain_to(&at), dugite_storage::Shown::Moved);
    h.node
        .visible_chain
        .publish(&db, Box::new(ledger.read().await.clone_for_mempool()));
    drop(db);
    let ours = forge.await.expect("a block of ours");
    assert_eq!(ours.prev_hash(), between.hash());
    assert_eq!(ours.block_number().0, between.block_number().0 + 1);
    let metrics = &h.node.metrics;
    assert_eq!(metrics.leader_checks_total.load(Ordering::Relaxed), 1);
    assert_eq!(forger.leadership.last_slot, Some(slot));
    let (processed, _) = tokio::sync::oneshot::channel();
    let own = super::forge_task::OwnBlock {
        block: ours.clone(),
        processed,
    };
    h.node.apply_own_block(own).await;
    let tip = h.ledger_tip_point().await;
    assert_eq!(tip.hash(), Some(ours.hash()), "our block is adopted");
}

/// The harness's genesis and credentials: a certificate from KES period 0 with 62 evolutions.
const SLOTS_PER_KES_PERIOD: u64 = 129_600;

/// A producer shows its KES periods from the first check on, also while its chain is far
/// behind the clock, and says of the last period and of the expired key what it has to. A
/// node whose key was taken away shows none.
#[tokio::test(flavor = "multi_thread")]
async fn the_kes_periods_are_shown_and_the_last_ones_are_noticed() {
    use super::forge_watch::KesNotice;

    let (mut h, _) = ledger(Era::Conway, 10).await;
    assert_eq!(h.node.metrics.kes.get(), None, "control: no check yet");

    h.node.try_forge_block_at(SlotNo(EPOCH_LENGTH - 1)).await;
    let kes = h.node.metrics.kes.get().expect("a producer shows them");
    assert_eq!(
        (kes.current, kes.start, kes.expiry, kes.remaining),
        (0, 0, 62, 62)
    );
    assert_eq!(h.node.forger().leadership.kes_notice(), None);

    for (period, remaining, notice) in [
        (54, 8, None),
        (55, 7, Some(KesNotice::ExpiresSoon { remaining: 7 })),
        (60, 2, Some(KesNotice::ExpiresSoon { remaining: 2 })),
        (61, 1, Some(KesNotice::LastPeriod)),
        (62, 0, Some(KesNotice::Expired)),
        (70, 0, Some(KesNotice::Expired)),
    ] {
        let slot = period * SLOTS_PER_KES_PERIOD + 3;
        h.node.try_forge_block_at(SlotNo(slot)).await;
        let kes = h.node.metrics.kes.get().expect("a producer shows them");
        assert_eq!((kes.current, kes.remaining), (period, remaining));
        assert_eq!(
            h.node.forger().leadership.kes_notice(),
            notice,
            "period {period}"
        );
    }

    // The files are gone and a SIGHUP was sent: a relay.
    h.node.forging.replace(None).await;
    h.node
        .try_forge_block_at(SlotNo(71 * SLOTS_PER_KES_PERIOD))
        .await;
    assert_eq!(
        h.node.metrics.kes.get(),
        None,
        "a node without keys shows none"
    );
    assert_eq!(h.node.forger().leadership.kes_notice(), None);
}

/// Each reason for which the pool cannot lead is the one the check gives, and a pool with
/// stake has none.
#[tokio::test(flavor = "multi_thread")]
async fn a_pool_that_cannot_lead_has_its_reason() {
    use super::forge_watch::CannotLead;

    let (mut h, pool) = ledger(Era::Conway, 10).await;
    let tip = h.ledger_tip_point().await.slot().expect("a tip").0;
    let other = Hash28::from_bytes([9; 28]);

    h.node.try_forge_block_at(SlotNo(tip + 1)).await;
    assert_eq!(
        h.node.forger().leadership.cannot_lead(),
        None,
        "control: it has stake"
    );
    let checks = h.node.metrics.leader_checks_total.load(Ordering::Relaxed);
    assert_eq!(checks, 1, "control: the election ran");

    // Registered, and all the stake is another pool's.
    {
        let mut ls = h.node.ledger_state.write().await;
        let set = ls.epochs.snapshots.set.as_ref().expect("a set");
        let registration = set.pool_params.get(&pool).expect("the pool").clone();
        std::sync::Arc::make_mut(&mut ls.certs.pool_params).insert(pool, registration);
        assert!(ForgeFacts::of(&ls, &pool).pool_registered);
        let snapshots = &mut ls.epochs.snapshots;
        for snapshot in [&mut snapshots.mark, &mut snapshots.set]
            .into_iter()
            .flatten()
        {
            snapshot.pool_stake.remove(&pool);
            snapshot.pool_stake.insert(other, Lovelace(1_000_000));
        }
    }
    h.node.try_forge_block_at(SlotNo(tip + 2)).await;
    assert_eq!(
        h.node.forger().leadership.cannot_lead(),
        Some(CannotLead::NoStake)
    );

    // Not in the registry either: never registered, or retired.
    {
        let mut ls = h.node.ledger_state.write().await;
        std::sync::Arc::make_mut(&mut ls.certs.pool_params).remove(&pool);
        assert!(!ForgeFacts::of(&ls, &pool).pool_registered);
    }
    h.node.try_forge_block_at(SlotNo(tip + 3)).await;
    assert_eq!(
        h.node.forger().leadership.cannot_lead(),
        Some(CannotLead::NotRegistered)
    );
    let checks = h.node.metrics.leader_checks_total.load(Ordering::Relaxed);
    assert_eq!(checks, 1, "no election without stake");

    // No stake in the distribution at all.
    {
        let mut ls = h.node.ledger_state.write().await;
        let snapshots = &mut ls.epochs.snapshots;
        for snapshot in [&mut snapshots.mark, &mut snapshots.set]
            .into_iter()
            .flatten()
        {
            snapshot.pool_stake.clear();
        }
    }
    h.node.try_forge_block_at(SlotNo(tip + 4)).await;
    assert_eq!(
        h.node.forger().leadership.cannot_lead(),
        Some(CannotLead::NoStakeDistribution)
    );

    // The stake is back: nothing stands against leading.
    {
        let mut ls = h.node.ledger_state.write().await;
        let snapshots = &mut ls.epochs.snapshots;
        for snapshot in [&mut snapshots.mark, &mut snapshots.set]
            .into_iter()
            .flatten()
        {
            snapshot.pool_stake.insert(pool, Lovelace(1_000_000));
        }
    }
    h.node.try_forge_block_at(SlotNo(tip + 5)).await;
    assert_eq!(h.node.forger().leadership.cannot_lead(), None);
}
