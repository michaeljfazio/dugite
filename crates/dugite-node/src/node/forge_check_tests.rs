//! What the leadership check takes from the ledger ([`ForgeFacts`]) is what the ledger itself
//! answers, for every slot.

use dugite_ledger::LedgerState;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::value::Lovelace;

use super::era_tag_tests::{pool_credentials, Harness, EPOCH_LENGTH};
use super::forge_check::ForgeFacts;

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
