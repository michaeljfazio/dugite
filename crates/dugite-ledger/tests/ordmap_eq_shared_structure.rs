//! `==` on structurally shared `imbl` ordered collections (#1882).
//!
//! imbl 7.0.0 implements `OrdMap`'s `==` as "equal lengths and empty `diff`",
//! and its `diff` dropped the first entry after a run of pointer-shared nodes
//! (upstream jneem/imbl#161). Two maps that differed there compared EQUAL.
//! imbl 7.0.2 fixes `diff`. The ledger keeps `proposals`, `votes_by_action`
//! and `drep_expiry` in `OrdMap`s inside `PartialEq` types, so a clone that
//! differs from its original must never compare equal.

use dugite_ledger::state::GovernanceState;
use dugite_primitives::hash::Hash32;
use dugite_primitives::transaction::{GovActionId, Vote, Voter, VotingProcedure};
use imbl::{OrdMap, OrdSet};

/// Every size from 2 to 64 (one, then several leaves), plus three larger sizes
/// that give multi-level trees.
fn sizes() -> impl Iterator<Item = u64> {
    (2..=64).chain([257, 1000, 4096])
}

/// Change exactly one value in a clone, for every key at every size.
#[test]
fn ordmap_single_value_update_is_never_equal() {
    let (mut compared, mut false_equal) = (0u64, 0u64);
    for n in sizes() {
        let base: OrdMap<u64, u64> = (0..n).map(|k| (k, k)).collect();
        for k in 0..n {
            let mut changed = base.clone();
            changed.insert(k, u64::MAX);
            compared += 1;
            false_equal += u64::from(base == changed || changed == base);
        }
    }
    assert!(compared > 0);
    assert_eq!(false_equal, 0, "{false_equal} of {compared} compared equal");
}

/// Same length, one element swapped for its neighbour.
#[test]
fn ordset_single_element_swap_is_never_equal() {
    let (mut compared, mut false_equal) = (0u64, 0u64);
    for n in sizes() {
        let base: OrdSet<u64> = (0..n).map(|k| k * 2).collect();
        for k in 0..n {
            let mut changed = base.clone();
            changed.remove(&(k * 2));
            changed.insert(k * 2 + 1);
            assert_eq!(changed.len(), base.len());
            compared += 1;
            false_equal += u64::from(base == changed || changed == base);
        }
    }
    assert!(compared > 0);
    assert_eq!(false_equal, 0, "{false_equal} of {compared} compared equal");
}

fn action(i: u64) -> GovActionId {
    let mut bytes = [0u8; 32];
    bytes[24..].copy_from_slice(&i.to_be_bytes());
    GovActionId {
        transaction_id: Hash32::from_bytes(bytes),
        action_index: 0,
    }
}

/// The ledger's own type: one DRep's vote on one action flips between two
/// otherwise identical governance states.
#[test]
fn governance_state_with_one_changed_vote_is_never_equal() {
    let voter = Voter::StakePool(Hash32::from_bytes([7; 32]));
    let votes = |vote: Vote| -> OrdMap<Voter, VotingProcedure> {
        OrdMap::unit(voter.clone(), VotingProcedure { vote, anchor: None })
    };

    let (mut compared, mut false_equal) = (0u64, 0u64);
    for n in (2..=64).chain([257]) {
        let base = GovernanceState {
            votes_by_action: (0..n).map(|i| (action(i), votes(Vote::Yes))).collect(),
            ..Default::default()
        };
        for i in 0..n {
            let mut changed = base.clone();
            changed.votes_by_action.insert(action(i), votes(Vote::No));
            compared += 1;
            false_equal += u64::from(base == changed || changed == base);
        }
    }
    assert!(compared > 0);
    assert_eq!(false_equal, 0, "{false_equal} of {compared} compared equal");
}
