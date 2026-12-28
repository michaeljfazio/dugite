//! The header state and the view table against the ledger that applies blocks.
//!
//! One chain is applied to a real `LedgerState` with a `LedgerSeq` beside it.
//! It starts in Babbage at protocol version 8 and crosses eight epoch
//! boundaries. Each kind of change a header check reads happens at one:
//! block size limits (by a protocol update, then by a Conway governance
//! action), the era and protocol version (8 to 9, Babbage to Conway, by a
//! protocol update), a hard fork inside Conway (9 to 10, by governance), and the
//! pool distribution (at every one).

use std::sync::Arc;

use dugite_primitives::block::{Block, Point};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash28, Hash32};
use dugite_primitives::nonce::Nonce;
use dugite_primitives::time::{EpochNo, SlotNo};
use dugite_primitives::transaction::{
    Anchor, GovAction, GovActionId, ProposalProcedure, ProtocolParamUpdate, Vote, Voter,
    VotingProcedure,
};
use dugite_primitives::value::Lovelace;

use super::header_state::{HeaderClock, HeaderHistory, HeaderState, HeaderViews, ViewLookup};
use super::tests::{
    governance_test_state, make_byron_ledger_state, make_byron_main_block_test, make_test_block,
};
use super::{BlockValidationMode, GenesisConfig, LedgerState};
use crate::ledger_seq::LedgerSeq;
use crate::utxo_diff::UtxoDiff;

const EPOCH: u64 = 100;
/// `3k/f`: the forecast range, and Babbage's nonce freeze.
const W3: u64 = 20;
/// `4k/f`: the nonce freeze from Conway on.
const W4: u64 = 27;
const POOLS: u8 = 5;
/// The k of [`Chain::with_a_voted_fork`].
const FORK_K: u64 = 7;

struct Applied {
    block: Block,
    /// The header state of the ledger right after the block, read from it.
    live: HeaderState,
}

/// A ledger, its sequence, and the views, driven as the node drives them.
struct Chain {
    ledger: LedgerState,
    seq: LedgerSeq,
    views: HeaderViews,
    applied: Vec<Applied>,
    /// Told apart from another chain with blocks at the same slots.
    salt: u8,
}

fn pool(i: u8) -> Hash28 {
    Hash28::from_bytes([100 + i; 28])
}

fn point(block: &Block) -> Point {
    Point::Specific(block.slot(), *block.hash())
}

impl Chain {
    fn new() -> Self {
        Self::configured(|_| {})
    }

    fn configured(configure: impl FnOnce(&mut LedgerState)) -> Self {
        let mut ledger = governance_test_state();
        ledger.era = Era::Babbage;
        ledger.epochs.protocol_params.protocol_version_major = 8;
        ledger.epochs.prev_protocol_version_major = 8;
        ledger.epoch_length = EPOCH;
        ledger.shelley_transition_epoch = 0;
        ledger.byron_epoch_length = 0;
        ledger.stability_window_3kf = W3;
        ledger.randomness_stabilisation_window = W4;
        ledger.update_quorum = 1;
        ledger.set_genesis_hash(Hash32::from_bytes([0x5e; 32]));
        configure(&mut ledger);
        let seq = LedgerSeq::new(ledger.clone_without_utxos(), 1000, 7);
        let mut views = HeaderViews::default();
        views.update(&ledger, ledger.epoch);
        Self {
            ledger,
            seq,
            views,
            applied: Vec::new(),
            salt: 0,
        }
    }

    fn next_block(&self, slot: u64) -> Block {
        let number = self.ledger.tip.block_number.0 + 1;
        let prev = *self.ledger.tip.point.hash().unwrap_or(&Hash32::ZERO);
        let mut b = make_test_block(slot, number, prev, vec![]);
        b.era = self.ledger.era_at_slot_after_tick(slot);
        b.header.protocol_version.major = self.ledger.protocol_major_for_slot(slot);
        let mut id = slot.to_be_bytes().to_vec();
        id.push(self.salt);
        b.header.header_hash = blake2b_256(&id);
        b.header.nonce_vrf_output = [&id[..], b"vrf"].concat();
        // Each issuer raises its certificate counter now and then.
        let issuer = (slot % 3) as u8;
        b.header.issuer_vkey = vec![issuer; 32];
        b.header.operational_cert.sequence_number = slot / (70 + u64::from(issuer));
        b
    }

    fn apply(&mut self, slot: u64) {
        let block = self.next_block(slot);
        self.apply_block(block);
    }

    fn apply_block(&mut self, block: Block) {
        let gov = Arc::clone(&self.seq_governance());
        self.ledger
            .check_block_era(&block)
            .expect("the block's era is the one that is due");
        let mut delta = self
            .ledger
            .apply_block_with_delta(&block, BlockValidationMode::ApplyOnly)
            .expect("the block applies");
        // A proposal or vote this harness put into the ledger directly belongs to
        // the block that follows it.
        if !Arc::ptr_eq(&gov, &self.ledger.gov.governance) {
            delta.gov_snapshot = Some(self.ledger.gov.clone());
        }
        self.seq.push(delta);
        self.update_views();
        self.applied.push(Applied {
            block,
            live: HeaderState::of_ledger(&self.ledger),
        });
    }

    /// The governance state the sequence holds for its tip.
    fn seq_governance(&self) -> Arc<super::GovernanceState> {
        self.seq
            .deltas()
            .iter()
            .rev()
            .find_map(|d| d.gov_snapshot.as_ref())
            .map_or_else(
                || Arc::clone(&self.seq.anchor_state().gov.governance),
                |g| Arc::clone(&g.governance),
            )
    }

    fn update_views(&mut self) {
        let oldest = self.seq.anchor_state().epoch;
        self.views.update(&self.ledger, oldest);
    }

    /// Give pool `i` other stake, which the next boundary's snapshot takes.
    fn set_stake(&mut self, i: u8, lovelace: u64) {
        self.ledger
            .certs
            .stake_distribution
            .stake_map
            .insert(Hash32::from_bytes([200 + i; 32]), Lovelace(lovelace));
    }

    /// A pre-Conway protocol update voted in the ledger's current epoch.
    fn vote_update(&mut self, update: ProtocolParamUpdate) {
        let epoch = self.ledger.epoch;
        self.ledger
            .epochs
            .pending_pp_updates
            .entry(epoch)
            .or_default()
            .push((Hash32::from_bytes([1; 32]), update));
    }

    /// Submit `action` and have everyone vote for it.
    fn propose(&mut self, id: u8, gov_action: GovAction) {
        let tx = Hash32::from_bytes([id; 32]);
        let proposal = ProposalProcedure {
            deposit: Lovelace(100_000_000_000),
            return_addr: vec![0u8; 29],
            gov_action,
            anchor: Anchor {
                url: "https://example.com".to_string(),
                data_hash: Hash32::ZERO,
            },
        };
        let before = self.ledger.gov.governance.proposals.len();
        self.ledger.process_proposal(&tx, 0, &proposal);
        assert_eq!(
            self.ledger.gov.governance.proposals.len(),
            before + 1,
            "control: the proposal is accepted"
        );
        let action = GovActionId {
            transaction_id: tx,
            action_index: 0,
        };
        let key = |b: u8| Credential::VerificationKey(Hash28::from_bytes([b; 28]));
        let voters = std::iter::once(Voter::ConstitutionalCommittee(key(20)))
            .chain((0..10).map(|i| Voter::DRep(key(i))))
            .chain((0..POOLS).map(|i| Voter::StakePool(pool(i).to_hash32_padded())));
        for voter in voters {
            self.ledger.record_vote_for_test(
                &voter,
                &action,
                &VotingProcedure {
                    vote: Vote::Yes,
                    anchor: None,
                },
            );
        }
    }

    fn rollback(&mut self, to: usize) {
        let target = point(&self.applied[to].block);
        // The UTxO diffs go back k blocks. No block here has a transaction, so what the
        // older ones changed is nothing.
        let diffs = &mut self.ledger.utxo.diff_seq.diffs;
        while diffs.len() < self.applied.len() {
            let older = &self.applied[self.applied.len() - 1 - diffs.len()].block;
            assert!(older.transactions.is_empty());
            diffs.push_front((older.slot(), *older.hash(), UtxoDiff::new()));
        }
        self.ledger
            .rollback_via_seq(&mut self.seq, &target)
            .expect("the target is in the window");
        self.applied.truncate(to + 1);
        self.update_views();
        self.salt += 1;
    }

    fn clock(&self) -> HeaderClock {
        HeaderClock::of(&self.ledger)
    }

    /// The chain described at the top of the file, with a k that keeps all its blocks in
    /// the history. That is more than an epoch has after its voting deadline, so the hard
    /// fork to Conway has a trigger.
    fn with_every_change() -> Self {
        Self::every_change(Self::configured(|ledger| {
            ledger.set_hard_fork_triggers([(Era::Conway, 2)].into_iter().collect());
        }))
    }

    /// The same chain, but the hard fork comes by the protocol version: k of the ten
    /// blocks after a voting deadline are enough. The history has the last k states only.
    fn with_a_voted_fork() -> Self {
        Self::every_change(Self::configured(|ledger| ledger.security_param = FORK_K))
    }

    fn every_change(mut c: Self) -> Self {
        c.full_epoch(0, |c| {
            c.vote_update(ProtocolParamUpdate {
                max_block_body_size: Some(70_001),
                max_block_header_size: Some(1_201),
                ..Default::default()
            })
        });
        c.full_epoch(1, |c| {
            c.vote_update(ProtocolParamUpdate {
                protocol_version_major: Some(9),
                protocol_version_minor: Some(0),
                ..Default::default()
            })
        });
        c.full_epoch(2, |_| {});
        c.full_epoch(3, |c| {
            c.propose(
                0x41,
                GovAction::HardForkInitiation {
                    prev_action_id: None,
                    protocol_version: (10, 0),
                },
            );
            c.propose(
                0x42,
                GovAction::ParameterChange {
                    prev_action_id: None,
                    protocol_param_update: Box::new(ProtocolParamUpdate {
                        max_block_body_size: Some(70_002),
                        max_block_header_size: Some(1_202),
                        ..Default::default()
                    }),
                    policy_hash: None,
                },
            );
        });
        for epoch in 4..9 {
            c.full_epoch(epoch, |_| {});
        }
        c
    }

    /// Blocks through one epoch, on both sides of both freezes and in the last
    /// slots, with `change` made after the first.
    fn full_epoch(&mut self, epoch: u64, change: impl FnOnce(&mut Self)) {
        let first = epoch * EPOCH;
        self.apply(first + 2);
        self.set_stake((epoch % 5) as u8, (epoch + 3) * 1_000_000_000_000);
        change(self);
        for offset in [11, 30, 47, 58, 61, 69, 72, 74, 79, 80, 81, 88, 95, 99] {
            self.apply(first + offset);
        }
    }

    /// The table against the forecast from the ledger state at every
    /// intersection, for every slot in range. Returns the epochs of the slots
    /// compared that lie past the intersection's own.
    fn compare_views(&self) -> std::collections::BTreeSet<u64> {
        let mut crossed = std::collections::BTreeSet::new();
        for a in &self.applied {
            let state = self
                .seq
                .state_at(a.block.slot(), a.block.hash())
                .expect("in the window");
            for slot in a.block.slot().0 + 1..=a.block.slot().0 + W3 {
                let epoch = EpochNo(state.epoch_of_slot(slot));
                let ViewLookup::Known(v) = self.views.lookup(state.epoch, state.epoch, epoch)
                else {
                    panic!("no view for slot {slot} from {}", a.block.slot().0);
                };
                let at = format!("slot {slot} from the intersection {}", a.block.slot().0);
                let votes = a.live.mark().after_voting;
                let era = self
                    .views
                    .era_from(state.epoch, votes, state.security_param, epoch);
                assert_eq!(era, Ok(Some(state.era_at_slot_after_tick(slot))), "{at}");
                assert_eq!(
                    v.protocol_major,
                    state.protocol_major_for_slot(slot),
                    "{at}"
                );
                assert_eq!(
                    v.max_block_body_size,
                    state.block_capacity_after_tick(slot).0,
                    "{at}"
                );
                assert_eq!(
                    v.max_block_header_size,
                    state.max_block_header_size_after_tick(slot),
                    "{at}"
                );
                for i in 0..=POOLS {
                    assert_eq!(
                        v.issuer(&pool(i)),
                        state.issuer_view_for_slot(slot, &pool(i)),
                        "pool {i}, {at}"
                    );
                }
                if epoch > state.epoch {
                    crossed.insert(epoch.0);
                }
            }
        }
        crossed
    }
}

#[test]
fn the_table_equals_the_forecast_from_every_intersection() {
    let c = Chain::with_a_voted_fork();

    // Controls: each change happened, at a boundary inside the window.
    let of = |epoch: u64| {
        let a = c
            .applied
            .iter()
            .find(|a| a.block.slot().0 == epoch * EPOCH + 2)
            .unwrap();
        c.seq.state_at(a.block.slot(), a.block.hash()).unwrap()
    };
    let params: Vec<_> = (0..9)
        .map(|e| {
            let s = of(e);
            let p = &s.epochs.protocol_params;
            (s.era, p.protocol_version_major, p.max_block_body_size)
        })
        .collect();
    let old = params[0].2;
    assert_eq!(
        params,
        [
            (Era::Babbage, 8, old),
            (Era::Babbage, 8, 70_001),
            (Era::Conway, 9, 70_001),
            (Era::Conway, 9, 70_001),
            (Era::Conway, 9, 70_001),
            (Era::Conway, 10, 70_001),
            (Era::Conway, 10, 70_002),
            (Era::Conway, 10, 70_002),
            (Era::Conway, 10, 70_002),
        ],
        "control: the parameters by epoch"
    );
    for e in 2..9 {
        let stake = |e| -> Vec<_> {
            (0..POOLS)
                .map(|i| of(e).issuer_view_for_slot(e * EPOCH + 2, &pool(i)))
                .collect()
        };
        assert_ne!(
            stake(e - 1),
            stake(e),
            "control: epoch {e} has its own pool distribution"
        );
    }

    let crossed = c.compare_views();
    assert_eq!(
        crossed.into_iter().collect::<Vec<_>>(),
        (1..=9).collect::<Vec<_>>(),
        "slots past each boundary were compared"
    );
}

/// The same while the chain grows: the table of every tip, for every
/// intersection up to it.
#[test]
fn the_table_of_every_tip_equals_the_forecasts() {
    let mut c = Chain::with_a_voted_fork();
    // Back over seven boundaries, the voted fork among them, one block at a time.
    while c.ledger.epoch.0 > 1 {
        c.compare_views();
        let to = c.applied.len() - 2;
        c.rollback(to);
    }
    assert_eq!((c.ledger.epoch.0, c.ledger.era), (1, Era::Babbage));
    c.compare_views();
}

/// A fork that crosses a boundary with other stake has its own views, and the
/// abandoned branch's are gone.
#[test]
fn after_a_fork_switch_the_table_is_the_new_chains() {
    let mut c = Chain::with_a_voted_fork();
    let old_next = c.views.lookup(EpochNo(7), EpochNo(7), EpochNo(8));
    let fork = c
        .applied
        .iter()
        .position(|a| a.block.slot().0 == 6 * EPOCH + 95)
        .unwrap();
    c.rollback(fork);
    for epoch in [8, 9].map(EpochNo) {
        assert_eq!(
            c.views.lookup(epoch, epoch, epoch),
            ViewLookup::NotPublished,
            "the views of the abandoned blocks are dropped"
        );
    }
    c.set_stake(0, 77_000_000_000_000);
    c.full_epoch(7, |c| c.set_stake(1, 78_000_000_000_000));
    c.full_epoch(8, |_| {});
    c.compare_views();
    assert_ne!(
        c.views.lookup(EpochNo(7), EpochNo(7), EpochNo(8)),
        old_next,
        "control: the fork's epoch 8 has another pool distribution"
    );
}

/// The table is brought up once, after the whole switch: both branches end in
/// epoch 8, so only the snapshots say that the distributions are others.
#[test]
fn a_table_updated_once_after_a_fork_switch_has_the_new_stake() {
    let mut c = Chain::with_every_change();
    assert_eq!(
        c.ledger.epoch,
        EpochNo(8),
        "control: the old branch's epoch"
    );
    let mut table = c.views.clone();
    let fork = c
        .applied
        .iter()
        .position(|a| a.block.slot().0 == 6 * EPOCH + 95)
        .unwrap();
    c.rollback(fork);
    c.set_stake(0, 77_000_000_000_000);
    c.full_epoch(7, |c| c.set_stake(1, 78_000_000_000_000));
    c.full_epoch(8, |_| {});
    assert_eq!(
        c.ledger.epoch,
        EpochNo(8),
        "control: the new branch's epoch"
    );

    let distribution = |views: &HeaderViews, epoch| {
        let ViewLookup::Known(v) = views.lookup(EpochNo(8), EpochNo(8), EpochNo(epoch)) else {
            panic!("no view of epoch {epoch}");
        };
        (0..POOLS).map(|i| v.issuer(&pool(i))).collect::<Vec<_>>()
    };
    let old = [8, 9].map(|e| distribution(&table, e));
    let new = [8, 9].map(|e| distribution(&c.views, e));
    assert_ne!(old[0], new[0], "control: other stake");
    table.update(&c.ledger, EpochNo(6));
    assert_eq!([8, 9].map(|e| distribution(&table, e)), new);
}

#[test]
fn a_lookup_waits_only_where_the_forecast_ends() {
    let mut c = Chain::new();
    for epoch in 0..4 {
        c.full_epoch(epoch, |_| {});
    }
    let look = |i, p, h| c.views.lookup(EpochNo(i), EpochNo(p), EpochNo(h));
    // The peer's chain has blocks in epoch 4, our chain does not.
    assert_eq!(look(3, 4, 5), ViewLookup::BeyondIntersection);
    // Epoch 4 is empty: the view of the intersection's own epoch.
    let ViewLookup::Known(own) = look(3, 3, 3) else {
        panic!("the tip's own epoch is known")
    };
    assert_eq!(look(3, 3, 5), ViewLookup::Known(own));
    assert_eq!(look(5, 5, 5), ViewLookup::NotPublished);

    // Epochs before the immutable tip's are dropped.
    assert_ne!(look(0, 0, 0), ViewLookup::NotPublished);
    while c.seq.anchor_state().epoch.0 < 2 {
        c.seq.advance_anchor();
    }
    c.update_views();
    let look = |e| c.views.lookup(EpochNo(e), EpochNo(e), EpochNo(e));
    assert_eq!(look(1), ViewLookup::NotPublished);
    assert_ne!(look(2), ViewLookup::NotPublished);
}

/// At Origin the ledger has no era of its own to hold a header against.
#[test]
fn the_view_has_no_era_before_the_first_block() {
    let mut c = Chain::new();
    let era = |c: &Chain| match c.views.lookup(EpochNo(0), EpochNo(0), EpochNo(0)) {
        ViewLookup::Known(v) => v.era,
        other => panic!("{other:?}"),
    };
    assert_eq!(era(&c), None);
    c.apply(2);
    assert_eq!(era(&c), Some(Era::Babbage));
}

/// The ledger's own history has the state of each of its last k blocks and of
/// the one before them.
#[test]
fn the_ledgers_history_has_the_state_of_its_last_k_blocks() {
    let mut c = Chain::new();
    c.ledger.security_param = 20;
    for epoch in 0..3 {
        c.full_epoch(epoch, |_| {});
    }
    let h = c.ledger.header_history();
    assert_eq!(h.len(), 20);
    let oldest = c.applied.len() - 1 - 20;
    for (i, a) in c.applied.iter().enumerate() {
        let mut h = h.clone();
        assert_eq!(h.rewind(&point(&a.block)), i >= oldest, "block {i}");
        if i >= oldest {
            assert_same_state(h.current(), &a.live);
        }
    }
}

/// It follows a rollback, a failed apply and a rollback by snapshot.
#[test]
fn the_ledgers_history_follows_a_rollback() {
    let mut c = Chain::with_every_change();
    let whole = c.applied.len();
    let to = whole - 25;
    let snapshot = c
        .seq
        .state_at(
            c.applied[to - 3].block.slot(),
            c.applied[to - 3].block.hash(),
        )
        .unwrap();

    c.rollback(to);
    let h = c.ledger.header_history();
    assert_eq!(h.len(), to + 1);
    assert_same_state(h.current(), &c.applied[to].live);
    c.apply(c.applied[to].block.slot().0 + 1);
    let h = c.ledger.header_history();
    assert_eq!(h.len(), to + 2);
    assert_same_state(h.current(), &c.applied[to + 1].live);

    // By snapshot: the blocks before it are still there.
    c.ledger.adopt_snapshot_state(snapshot.clone());
    let h = c.ledger.header_history();
    assert_eq!(h.len(), to - 3 + 1);
    assert_same_state(h.current(), &c.applied[to - 3].live);
    assert_eq!(h.restarts(), 0, "nothing was lost");

    // A snapshot of a chain this ledger was never on starts a new history.
    let mut other = Chain::new();
    other.apply(3);
    other.ledger.adopt_snapshot_state(snapshot);
    let h = other.ledger.header_history();
    assert!(h.is_empty());
    assert_eq!(h.current().point(), c.ledger.tip.point);
    assert_eq!(h.restarts(), 1);
}

/// A history that does not lead to the ledger's state starts again at the tip. That is
/// counted each time, and not when it had the state of the tip only.
#[test]
fn a_history_that_loses_its_states_is_counted() {
    let mut c = Chain::new();
    c.full_epoch(0, |_| {});
    c.ledger.sync_header_history();
    assert_eq!(c.ledger.header_history().restarts(), 0);
    for lost in 1..=2 {
        assert!(!c.ledger.header_history().is_empty(), "control");
        c.ledger.consensus.evolving_nonce = Hash32::from_bytes([lost; 32]);
        for _ in 0..2 {
            // Reading it changes nothing.
            let h = c.ledger.header_history();
            assert_eq!((h.len(), h.restarts()), (0, u64::from(lost)));
        }
        c.ledger.sync_header_history();
        // It had one state: nothing is lost.
        c.ledger.consensus.evolving_nonce = Hash32::from_bytes([lost + 10; 32]);
        c.ledger.sync_header_history();
        assert_eq!(c.ledger.header_history().restarts(), u64::from(lost));
        c.apply(c.applied.last().unwrap().block.slot().0 + 1);
        assert_eq!(c.ledger.header_history().len(), 1);
    }
}

/// No snapshot of the ledger has the history in it, and a state loaded from one
/// starts with the state of its tip.
#[test]
fn the_history_is_not_in_a_snapshot() {
    use super::snapshot_format::LedgerStateSnapshot;
    let c = Chain::with_every_change();
    let bytes = |l: &LedgerState| bincode::serialize(&LedgerStateSnapshot::from(l)).unwrap();
    let mut without = c.ledger.clone();
    without.header_history = None;
    assert!(!c.ledger.header_history().is_empty(), "control");
    assert_eq!(bytes(&c.ledger), bytes(&without));

    let loaded = LedgerState::from(crate::LedgerStateSnapshot::from(&c.ledger));
    let h = loaded.header_history();
    assert!(h.is_empty());
    assert_eq!(h.current().point(), c.ledger.tip.point);
}

/// The blocks after the voting deadline (offset 60 here), and what is not known
/// of them when the ledger was loaded after it.
#[test]
fn the_history_counts_the_blocks_after_the_voting_deadline() {
    let mut c = Chain::new();
    c.full_epoch(0, |_| {});
    c.full_epoch(1, |_| {});
    let h = c.ledger.header_history();
    for a in &c.applied {
        let slot = a.block.slot().0;
        let expected = c
            .applied
            .iter()
            .map(|b| b.block.slot().0)
            .filter(|s| s / EPOCH == slot / EPOCH && s % EPOCH >= 60 && *s <= slot)
            .count() as u64;
        let mut h = h.clone();
        assert!(h.rewind(&point(&a.block)));
        let n = h.current().mark().after_voting;
        assert_eq!((n.blocks, n.uncounted), (expected, None), "slot {slot}");
    }

    let last = c
        .applied
        .iter()
        .find(|a| a.block.slot().0 == EPOCH + 72)
        .unwrap();
    let loaded = c
        .seq
        .state_at(last.block.slot(), last.block.hash())
        .unwrap();
    // 60 to 72 of `full_epoch`: 61, 69 and 72.
    let n = loaded.header_history().current().mark().after_voting;
    assert_eq!((n.blocks, n.uncounted), (3, None));

    // From a source without the count.
    let mut unknown = LedgerState::from(crate::LedgerStateSnapshot::from(&loaded));
    unknown.blocks_after_voting = None;
    let n = unknown.header_history().current().mark().after_voting;
    assert_eq!((n.blocks, n.uncounted), (0, last.live.tip()));
}

/// The rule, over the slots of the blocks up to one of them: those of its epoch from
/// `deadline` (an offset) on.
fn count_up_to(slots: &[u64], i: usize, deadline: u64) -> u32 {
    let at = slots[i];
    let counted = |s: &&u64| **s / EPOCH == at / EPOCH && **s % EPOCH >= deadline;
    slots[..=i].iter().filter(counted).count() as u32
}

/// Block apply, the replay of our own blocks, the stored deltas and a start from a
/// snapshot at any block all give the same count, at every block.
#[test]
fn every_way_to_a_block_gives_the_same_count_after_the_voting_deadline() {
    let mut c = Chain::new();
    // Block 320 has an empty epoch behind it and is before the reward mark (4k/f) of its
    // own, as the first block of an epoch always is: a header is at most 3k/f after its
    // parent.
    let slots = [5, 40, 59, 60, 61, 80, 99, 100, 159, 160, 199, 320, 365, 402];
    for s in slots {
        c.apply(s);
    }
    let expected: Vec<_> = (0..slots.len())
        .map(|i| Some(count_up_to(&slots, i, 60)))
        .collect();
    let wanted = [0, 0, 0, 1, 2, 3, 4, 0, 0, 1, 2, 0, 1, 0].map(Some);
    assert_eq!(expected, wanted, "control: the rule, worked out by hand");

    for mode in [
        BlockValidationMode::ApplyOnly,
        BlockValidationMode::ValidateAll,
    ] {
        let mut ledger = Chain::new().ledger;
        for (i, a) in c.applied.iter().enumerate() {
            ledger.apply_block(&a.block, mode).expect("applies");
            assert_eq!(ledger.blocks_after_voting, expected[i], "{mode:?}, {i}");
        }
    }
    for (i, a) in c.applied.iter().enumerate() {
        let from_deltas = c.seq.state_at(a.block.slot(), a.block.hash()).unwrap();
        assert_eq!(from_deltas.blocks_after_voting, expected[i], "deltas, {i}");

        // A node that starts here: i + 1 blocks before, the rest after.
        let mut restarted = LedgerState::from(crate::LedgerStateSnapshot::from(&from_deltas));
        for (later, a) in c.applied.iter().enumerate().skip(i + 1) {
            restarted
                .apply_block(&a.block, BlockValidationMode::ApplyOnly)
                .expect("applies");
            assert_eq!(
                restarted.blocks_after_voting, expected[later],
                "started at {i}, block {later}"
            );
        }
    }
}

/// Two branches from one block have their own counts, there and back.
#[test]
fn a_fork_switch_takes_the_count_of_its_branch() {
    let mut c = Chain::new();
    for s in [30, 62, 70, 80, 90] {
        c.apply(s);
    }
    assert_eq!(c.ledger.blocks_after_voting, Some(4));
    c.rollback(1);
    assert_eq!(c.ledger.blocks_after_voting, Some(1), "at the fork");
    c.apply(95);
    assert_eq!(
        c.ledger.blocks_after_voting,
        Some(2),
        "on the sparse branch"
    );
    c.rollback(0);
    assert_eq!(c.ledger.blocks_after_voting, Some(0));
    for s in [59, 60, 61, 62, 63] {
        c.apply(s);
    }
    assert_eq!(c.ledger.blocks_after_voting, Some(4), "on the dense one");
}

/// A count that is not known stays so until the next epoch starts again at 0. It is
/// never taken for 0 before.
#[test]
fn an_unknown_count_is_known_again_from_the_next_epoch() {
    let mut c = Chain::new();
    c.apply(30);
    c.ledger.blocks_after_voting = None;
    for (slot, count) in [(40, None), (70, None), (99, None), (161, Some(1))] {
        c.apply(slot);
        assert_eq!(c.ledger.blocks_after_voting, count, "slot {slot}");
        let from_deltas = c
            .seq
            .state_at(SlotNo(slot), c.applied.last().unwrap().block.hash());
        assert_eq!(from_deltas.unwrap().blocks_after_voting, count);
    }
}

/// `subSlots (2 * swindow) startOfNextEpoch` wraps where the next epoch starts below
/// two stability windows, so no block of that epoch counts, where a deadline that
/// stops at 0 would count them all (`HardFork/History/Util.hs` L25-26). It is epoch 0
/// of the devnet. From the next epoch on every block may count.
#[test]
fn no_block_counts_where_the_voting_deadline_lies_before_the_chain() {
    for (window, by_epoch) in [
        (50, [3, 3, 3]),  // 100 - 100 = 0
        (51, [0, 3, 3]),  // 100 - 102, then 200 - 102 = 98
        (60, [0, 3, 3]),  // 100 - 120, then 200 - 120 = 80
        (101, [0, 0, 3]), // 200 - 202, then 300 - 202 = 98
    ] {
        let mut c = Chain::new();
        c.ledger.stability_window_3kf = window;
        for (epoch, count) in (0..).zip(by_epoch) {
            for offset in [1, 50, 99] {
                c.apply(epoch * EPOCH + offset);
            }
            let at = format!("window {window}, epoch {epoch}");
            assert_eq!(c.ledger.blocks_after_voting, Some(count), "{at}");
            let headers = c.ledger.header_history().current().mark().after_voting;
            assert_eq!(
                (headers.blocks, headers.uncounted),
                (count.into(), None),
                "{at}"
            );
        }
    }
}

/// Byron has no `shelleyAfterVoting`: its blocks count nowhere, also those on mainnet's
/// slots from two stability windows before its last one ends. The history of the headers
/// says so too, and is not started again at every block.
#[test]
fn byron_blocks_after_the_voting_deadline_do_not_count() {
    let mut ledger = make_byron_ledger_state();
    ledger.security_param = 2_160;
    ledger.stability_window_3kf = 129_600;
    ledger.randomness_stabilisation_window = 172_800;
    let deadline = 208 * 21_600 - 2 * 129_600;
    assert_eq!(
        HeaderClock::of(&ledger).voting_deadline(SlotNo(0)),
        deadline
    );
    let mut peer: Option<HeaderHistory> = None;
    let mut prev = Hash32::ZERO;
    // Across the deadline, and into the next epoch.
    let slots = [
        deadline - 1,
        deadline,
        deadline + 1,
        deadline + 21_600,
        deadline + 21_601,
    ];
    for (n, slot) in slots.into_iter().enumerate() {
        let mut block = make_byron_main_block_test(slot, n as u64, prev);
        block.header.header_hash = blake2b_256(&slot.to_be_bytes());
        prev = block.header.header_hash;
        ledger
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .expect("the block applies");
        let history = ledger.header_history();
        assert_eq!(history.len(), n + 1, "slot {slot}: the states before it");
        assert_eq!(ledger.blocks_after_voting, Some(0), "slot {slot}");
        let votes = history.current().mark().after_voting;
        assert_eq!((votes.blocks, votes.uncounted), (0, None), "slot {slot}");

        // A peer's headers give the same state.
        if let Some(peer) = &mut peer {
            let clock = HeaderClock::of(&ledger);
            peer.follow_byron(&clock, history.current().tip().unwrap());
            assert_eq!(peer.current(), history.current(), "slot {slot}");
        } else {
            peer = Some(HeaderHistory::new(history.current().clone()));
        }
    }
}

/// `rewind` also returns the oldest state it takes away.
#[test]
fn the_oldest_header_of_a_rewind_is_the_one_after_its_target() {
    let mut c = Chain::new();
    c.full_epoch(0, |_| {});
    let h = c.ledger.header_history();
    let tips: Vec<_> = c.applied.iter().map(|a| a.live.tip()).collect();
    for (i, a) in c.applied.iter().enumerate() {
        let expected = tips.get(i + 1).copied().flatten();
        assert_eq!(h.first_after(&point(&a.block)), expected, "block {i}");
    }
    assert_eq!(h.first_after(&Point::Origin), tips[0]);
    let elsewhere = Point::Specific(c.applied[0].block.slot(), Hash32::from_bytes([9; 32]));
    assert_eq!(h.first_after(&elsewhere), None);
}

/// The voting deadline (offset 100 - 2 * 20 = 60) belongs to the blocks after it:
/// `blockSlot blk >= votingDeadline` (ouroboros-consensus 5.5.0.0
/// `Shelley/Ledger/Ledger.hs` L698).
#[test]
fn a_block_on_the_voting_deadline_is_counted() {
    let mut c = Chain::new();
    for (slot, blocks, before) in [(59, 0, true), (60, 1, false), (61, 2, false)] {
        c.apply(slot);
        let n = c.ledger.header_history().current().mark().after_voting;
        assert_eq!((n.blocks, n.uncounted), (blocks, None), "slot {slot}");

        // Loaded at this block, a ledger has the count. One that came without it knows
        // it only before the deadline.
        let tip = &c.applied.last().unwrap().block;
        let mut loaded = c.seq.state_at(tip.slot(), tip.hash()).unwrap();
        let n = loaded.header_history().current().mark().after_voting;
        assert_eq!((n.blocks, n.uncounted), (blocks, None), "loaded at {slot}");
        loaded.blocks_after_voting = None;
        let n = loaded.header_history().current().mark().after_voting;
        assert_eq!(
            (n.blocks, n.uncounted.is_none()),
            (0, before),
            "loaded at slot {slot} without the count"
        );
    }
}

/// Where another chain leaves ours, for every fork point, length of the fork and
/// position of our tip, with a history of ours that is shorter than the chain.
#[test]
fn the_intersection_is_the_last_shared_point() {
    let mut c = Chain::new();
    c.full_epoch(0, |_| {});
    let clock = c.clock();
    let whole = c.ledger.header_history();
    let n = c.applied.len();
    let tip = |i: usize| c.applied[i].live.tip();
    let (mut ahead, mut behind, mut forked, mut none) = (0, 0, 0, 0);
    for leaves in 0..n {
        for own_blocks in 0..5 {
            let mut theirs = whole.clone();
            assert!(theirs.rewind(&point(&c.applied[leaves].block)));
            for i in 0..own_blocks {
                let mut h = c.applied[leaves].block.header.clone();
                h.slot.0 += 1 + i;
                h.block_number.0 += 1 + i;
                h.header_hash = blake2b_256(&[leaves as u8, i as u8, 0xf0]);
                theirs.follow(&clock, Era::Babbage, Nonce::Neutral, &h);
            }
            for our_tip in 0..n {
                let mut ours = whole.clone();
                assert!(ours.rewind(&point(&c.applied[our_tip].block)));
                let oldest = our_tip.saturating_sub(12);
                ours.trim_before(c.applied[oldest].block.slot());
                assert_eq!(ours.oldest(), tip(oldest));

                let shared = leaves.min(our_tip);
                let found = theirs.intersection(&ours).map(|m| m.tip);
                if shared < oldest {
                    assert_eq!(found, None, "{leaves} {own_blocks} {our_tip}");
                    none += 1;
                    continue;
                }
                assert_eq!(found, Some(tip(shared)), "{leaves} {own_blocks} {our_tip}");
                match (own_blocks, leaves.cmp(&our_tip)) {
                    (0, std::cmp::Ordering::Less) => behind += 1,
                    (_, std::cmp::Ordering::Less) => forked += 1,
                    _ => ahead += 1,
                }
                let all = theirs.compare(&ours, tip(shared), None);
                assert_eq!(all, Ok(shared - oldest + 1));
                let known = tip(oldest);
                let after = theirs.compare(&ours, tip(shared), known);
                assert_eq!(after, Ok(shared - oldest));
            }
        }
    }
    assert!(ahead > 0 && behind > 0 && forked > 0 && none > 0);
}

/// A state that differs from the ledger's is found, whichever part differs, and
/// also when only an earlier record has it.
#[test]
fn a_different_state_is_found() {
    let c = Chain::with_every_change();
    let ours = c.ledger.header_history();
    let last = ours.current().tip();
    let n = ours.len();
    assert_eq!(ours.clone().compare(&ours, last, None), Ok(n));

    for change in 0..4 {
        let mut theirs = ours.clone();
        let expected = theirs.spoil(change);
        assert_eq!(
            theirs.compare(&ours, last, None),
            Err(expected),
            "change {change}"
        );
    }
}

fn assert_same_state(a: &HeaderState, b: &HeaderState) {
    assert_eq!((a.tip(), a.chain_state()), (b.tip(), b.chain_state()));
}

/// Following the headers alone, from any block, gives the states block apply
/// gives, and the nonce each header is judged by is the one the ledger uses.
#[test]
fn following_headers_equals_applying_blocks() {
    let c = Chain::with_every_change();
    let clock = c.clock();
    let (mut frozen, mut open) = (0, 0);
    for start in 0..c.applied.len() - 1 {
        let mut h = HeaderHistory::new(c.applied[start].live.clone());
        for pair in c.applied[start..].windows(2) {
            let (before, a) = (&pair[0], &pair[1]);
            let slot = a.block.slot();
            let parent = c.seq.anchor_state().epoch_of_slot(before.block.slot().0);
            if start == 0 {
                let state = c
                    .seq
                    .state_at(before.block.slot(), before.block.hash())
                    .unwrap();
                assert_eq!(state.epoch.0, parent);
                assert_eq!(
                    h.current()
                        .epoch_nonce_at(&clock, a.block.era, Nonce::Neutral, slot),
                    state.epoch_nonce_for_slot(slot.0),
                    "the epoch nonce for slot {}",
                    slot.0
                );
            }
            h.follow(&clock, a.block.era, Nonce::Neutral, &a.block.header);
            assert_same_state(h.current(), &a.live);
        }
        if start == 0 {
            for a in &c.applied {
                let past =
                    a.block.slot().0 % EPOCH + if a.block.era == Era::Babbage { W3 } else { W4 };
                if past < EPOCH {
                    open += 1;
                } else {
                    frozen += 1;
                }
            }
        }
    }
    assert!(frozen > 0 && open > 0, "control: both sides of the freeze");
    // The freeze is seen, and differs between the eras: at offset 74 Babbage
    // still moves the candidate nonce (74 + 20 < 100), Conway does not.
    let moved = |slot: u64| {
        let i = c
            .applied
            .iter()
            .position(|a| a.block.slot().0 == slot)
            .unwrap();
        let next_epoch = SlotNo((slot / EPOCH + 1) * EPOCH);
        c.applied[i - 1]
            .live
            .epoch_nonce_at(&clock, Era::Conway, Nonce::Neutral, next_epoch)
            != c.applied[i]
                .live
                .epoch_nonce_at(&clock, Era::Conway, Nonce::Neutral, next_epoch)
    };
    assert!(moved(EPOCH + 74), "control: Babbage, before its freeze");
    assert!(!moved(EPOCH + 80), "control: Babbage, frozen");
    assert!(moved(4 * EPOCH + 72), "control: Conway, before its freeze");
    assert!(!moved(4 * EPOCH + 74), "control: Conway, frozen");
}

/// A rewind gives back the state of its target, to the counter, and the peer can
/// go on along another branch.
#[test]
fn a_rewind_equals_the_state_of_its_target() {
    let mut c = Chain::with_every_change();
    let clock = c.clock();
    let mut whole = HeaderHistory::new(c.applied[0].live.clone());
    for a in &c.applied[1..] {
        whole.follow(&clock, a.block.era, Nonce::Neutral, &a.block.header);
    }
    assert_eq!(whole.len(), c.applied.len() - 1);
    for (i, a) in c.applied.iter().enumerate() {
        let mut h = whole.clone();
        assert!(h.rewind(&point(&a.block)));
        assert_same_state(h.current(), &a.live);
        assert_eq!(h.len(), i);
    }

    // Unknown points change nothing: another hash at a known slot, Origin.
    let known = c.applied[5].block.slot();
    for p in [
        Point::Specific(known, Hash32::from_bytes([9; 32])),
        Point::Origin,
    ] {
        let mut h = whole.clone();
        assert!(!h.rewind(&p));
        assert_eq!((h.current(), h.len()), (whole.current(), whole.len()));
    }

    // Back over a boundary, then the other branch over it again.
    let fork = c
        .applied
        .iter()
        .position(|a| a.block.slot().0 == 5 * EPOCH + 61)
        .unwrap();
    assert!(whole.rewind(&point(&c.applied[fork].block)));
    c.rollback(fork);
    for slot in [
        5 * EPOCH + 63,
        5 * EPOCH + 90,
        6 * EPOCH + 1,
        6 * EPOCH + 50,
    ] {
        c.apply(slot);
        let a = c.applied.last().unwrap();
        whole.follow(&clock, a.block.era, Nonce::Neutral, &a.block.header);
        assert_same_state(whole.current(), &a.live);
    }
}

/// A rollback and a block apply run deep in the node's futures, on a stack of 2 MiB.
/// The history must leave most of it to them, in a debug build too: a stack that is
/// too small ends the process.
#[test]
fn the_history_needs_little_stack() {
    let c = Chain::with_every_change();
    let clock = c.clock();
    let first = c.applied[0].live.clone();
    let (h, len) = std::thread::Builder::new()
        .stack_size(128 * 1024)
        .spawn(move || {
            let mut h = HeaderHistory::new(first);
            for a in &c.applied[1..] {
                h.follow(&clock, a.block.era, Nonce::Neutral, &a.block.header);
            }
            let len = h.len();
            h.trim_before(c.applied[2].block.slot());
            assert!(h.rewind(&point(&c.applied[len / 2].block)));
            (h, len)
        })
        .unwrap()
        .join()
        .unwrap();
    assert!(
        len > 64,
        "control: more than one chunk of the vector: {len}"
    );
    assert!(h.len() < len, "control: rewound");
}

/// Trimming forgets what lies before the immutable tip and nothing else.
#[test]
fn trimming_keeps_every_state_from_the_immutable_tip_on() {
    let c = Chain::with_every_change();
    let clock = c.clock();
    let mut h = HeaderHistory::new(c.applied[0].live.clone());
    for a in &c.applied[1..] {
        h.follow(&clock, a.block.era, Nonce::Neutral, &a.block.header);
    }
    let immutable = 50;
    h.trim_before(c.applied[immutable].block.slot());
    for (i, a) in c.applied.iter().enumerate() {
        let mut h = h.clone();
        assert_eq!(h.rewind(&point(&a.block)), i >= immutable, "block {i}");
        if i >= immutable {
            assert_same_state(h.current(), &a.live);
        }
    }
}

/// An epoch without a block moves the nonce ONE step (`tickChainDepState`).
#[test]
fn an_empty_epoch_is_one_tick() {
    let mut c = Chain::new();
    c.full_epoch(0, |_| {});
    c.apply(EPOCH + 2);
    let clock = c.clock();
    let live = &c.applied.last().unwrap().live;
    let next = live.epoch_nonce_at(&clock, Era::Babbage, Nonce::Neutral, SlotNo(2 * EPOCH));
    assert_ne!(
        next,
        live.epoch_nonce_at(&clock, Era::Babbage, Nonce::Neutral, SlotNo(EPOCH + 3))
    );
    assert_eq!(
        live.epoch_nonce_at(&clock, Era::Babbage, Nonce::Neutral, SlotNo(3 * EPOCH)),
        next
    );
}

/// Preprod's numbers: Byron's four epochs of 21 600 slots, k = 2160.
#[test]
fn the_forecast_range_is_that_of_the_intersections_era() {
    let clock = HeaderClock {
        epoch_length: 432_000,
        shelley_transition_epoch: 4,
        byron_epoch_length: 21_600,
        window_3kf: 129_600,
        window_4kf: 172_800,
        security_param: 2_160,
    };
    let end = |from: Option<u64>, slot| clock.forecast_end(from.map(SlotNo), SlotNo(slot));
    assert_eq!(end(None, 5), 4_321);
    assert_eq!(end(Some(0), 5), 4_321);
    assert_eq!(end(Some(43_201), 43_202), 47_522);
    // Into Shelley, wherever in Byron the intersection is.
    assert_eq!(end(Some(43_201), 86_400), 216_000);
    assert_eq!(end(Some(84_242), 86_400), 216_000);
    assert_eq!(end(Some(86_399), 86_400), 216_000);
    assert_eq!(end(Some(86_400), 90_000), 216_001);

    // A chain that starts in Shelley.
    let clock = HeaderClock {
        shelley_transition_epoch: 0,
        ..clock
    };
    assert_eq!(clock.forecast_end(None, SlotNo(7)), 129_600);
}

/// Two branches leave one block in the voting window, one with k blocks after the deadline
/// and one with k - 1. Each decides its own next era, in the block rule and in the forecast,
/// and a switch from one to the other changes the answer. From the last shared block the
/// forecast is that of its own count, whichever branch we are on.
#[test]
fn each_branch_of_a_fork_decides_its_own_hard_fork() {
    let mut c = Chain::configured(|ledger| ledger.security_param = FORK_K);
    c.apply(2);
    c.vote_update(ProtocolParamUpdate {
        protocol_version_major: Some(9),
        protocol_version_minor: Some(0),
        ..Default::default()
    });
    for slot in [59, 60, 70, 81] {
        c.apply(slot); // three after the deadline
    }
    let shared = c.applied.len() - 1;
    let first = EPOCH + 1;
    for (slots, due) in [
        (&[82, 83, 84, 85][..], Era::Conway),
        (&[86, 87, 88][..], Era::Babbage),
        (&[90, 91, 92, 93, 94][..], Era::Conway),
    ] {
        c.rollback(shared);
        for slot in slots {
            c.apply(*slot);
        }
        let from = |i: usize| {
            let votes = c.applied[i].live.mark().after_voting;
            c.views.era_from(EpochNo(0), votes, FORK_K, EpochNo(1))
        };
        assert_eq!(from(shared), Ok(Some(Era::Babbage)), "too early to know");
        assert_eq!(from(c.applied.len() - 1), Ok(Some(due)));
        assert_eq!(c.ledger.era_at_slot_after_tick(first), due);
        c.apply(first);
        assert_eq!(c.ledger.era, due, "the boundary itself");
        assert_eq!(c.ledger.epochs.protocol_params.protocol_version_major, 9);

        // Our own chain is past the fork now, and the answers stay.
        let from = |i: usize| {
            let votes = c.applied[i].live.mark().after_voting;
            c.views.era_from(EpochNo(0), votes, FORK_K, EpochNo(1))
        };
        assert_eq!(from(shared), Ok(Some(Era::Babbage)));
        assert_eq!(from(c.applied.len() - 2), Ok(Some(due)));
    }
}

/// A chain that applied a voted hard fork, as [`each_branch_of_a_fork_decides_its_own_hard_fork`]
/// builds it: the update is voted in epoch 0, `shared` has three blocks after the voting
/// deadline, the last block of epoch 0 has seven (k), and the tip is the first block of
/// epoch 1, in Conway. Returns the chain and the index of `shared`.
///
/// It has the genesis configuration every node's ledger has. The four hard forks up to
/// Babbage come at epoch 0, so the chain begins in Babbage, and its record has the crossing
/// into Conway only.
fn past_a_voted_fork() -> (Chain, usize) {
    let mut c = Chain::configured(|ledger| {
        ledger.security_param = FORK_K;
        let eras = [
            Era::Shelley,
            Era::Allegra,
            Era::Mary,
            Era::Alonzo,
            Era::Babbage,
        ];
        ledger.apply_genesis_config(&GenesisConfig {
            shelley: None,
            genesis_hash: Some(Hash32::from_bytes([0x5e; 32])),
            shelley_transition_epoch: 0,
            byron_epoch_length: 0,
            network_magic: 42,
            node_network: dugite_primitives::network::NetworkId::Testnet,
            conway_genesis_init: None,
            dijkstra_genesis: None,
            hard_fork_triggers: eras.map(|era| (era, 0)).into(),
        });
        assert_eq!(ledger.era, Era::Babbage);
    });
    c.apply(2);
    c.vote_update(ProtocolParamUpdate {
        protocol_version_major: Some(9),
        protocol_version_minor: Some(0),
        ..Default::default()
    });
    for slot in [59, 60, 70, 81] {
        c.apply(slot);
    }
    let shared = c.applied.len() - 1;
    for slot in [82, 83, 84, 85] {
        c.apply(slot);
    }
    c.apply(EPOCH + 1);
    assert_eq!(c.ledger.era, Era::Conway);
    assert_eq!(c.ledger.epoch, EpochNo(1));
    assert_eq!(c.ledger.era_starts, vec![(Era::Conway, EpochNo(1))]);
    (c, shared)
}

/// The ledger a node has after a restart: the chain's ledger written as a snapshot and
/// read back, with the settings a node takes from its genesis files at every start, which
/// a snapshot is not the source of, set again as [`Chain::configured`] sets them.
///
/// A node clears `pending_era_transition` after every block (`reconcile_era_history`), so
/// no snapshot of a node has one, and none is written here.
fn ledger_after_a_restart(c: &mut Chain) -> LedgerState {
    c.ledger.pending_era_transition = None;
    let dir = tempfile::tempdir().expect("a directory for the snapshot");
    let path = dir.path().join("ledger-snapshot.bin");
    c.ledger
        .save_snapshot(&path)
        .expect("the snapshot is written");
    let mut ledger = LedgerState::load_snapshot(&path).expect("the snapshot is read");
    if let Some(config) = c.ledger.genesis_config() {
        ledger.apply_genesis_config(config);
    }
    ledger.epoch_length = c.ledger.epoch_length;
    ledger.shelley_transition_epoch = c.ledger.shelley_transition_epoch;
    ledger.byron_epoch_length = c.ledger.byron_epoch_length;
    ledger.stability_window_3kf = c.ledger.stability_window_3kf;
    ledger.randomness_stabilisation_window = c.ledger.randomness_stabilisation_window;
    ledger.update_quorum = c.ledger.update_quorum;
    ledger.security_param = c.ledger.security_param;
    ledger.set_hard_fork_triggers(c.ledger.hard_fork_triggers.clone());
    ledger.set_genesis_hash(Hash32::from_bytes([0x5e; 32]));
    // What the forecast of a past epoch's era is read from comes from the snapshot.
    assert_eq!(ledger.era, c.ledger.era);
    assert_eq!(ledger.epoch, c.ledger.epoch);
    assert_eq!(ledger.era_starts, c.ledger.era_starts);
    assert_eq!(ledger.pending_era_transition, None);
    ledger
}

/// The views a node has after a restart with `ledger`: built from nothing, so with a
/// view of the tip's epoch and the next only (`HeaderShadow::publish_from` with no table
/// before it).
fn views_after_a_restart(ledger: &LedgerState, oldest: EpochNo) -> HeaderViews {
    let mut views = HeaderViews::default();
    views.update(ledger, oldest);
    views
}

/// After a restart with the tip in the first epoch of a new era, a peer's chain that
/// leaves ours in the epoch before, with fewer than k blocks after the voting deadline,
/// is still in the old era there: the fork was not known at its intersection. The
/// restarted node answers as the one that applied the blocks live. The era of that epoch is
/// the one the chain began in: the last of the forks at epoch 0, which no record has.
#[test]
fn after_a_restart_a_chain_that_left_before_the_fork_was_known_keeps_the_old_era() {
    let (mut c, shared) = past_a_voted_fork();
    let restarted = views_after_a_restart(&ledger_after_a_restart(&mut c), EpochNo(0));
    let last_of_epoch_0 = c.applied.len() - 2;
    for (from, due) in [(shared, Era::Babbage), (last_of_epoch_0, Era::Conway)] {
        let votes = c.applied[from].live.mark().after_voting;
        assert!(
            (votes.blocks >= FORK_K) == (due == Era::Conway),
            "{votes:?}"
        );
        let live = c.views.era_from(EpochNo(0), votes, FORK_K, EpochNo(1));
        assert_eq!(live, Ok(Some(due)), "the node that applied the blocks");
        let after = restarted.era_from(EpochNo(0), votes, FORK_K, EpochNo(1));
        assert_eq!(after, live, "the same after a restart");
        // A header of the intersection's own epoch is in the old era on both.
        let same_epoch = restarted.era_from(EpochNo(0), votes, FORK_K, EpochNo(0));
        assert_eq!(same_epoch, Ok(Some(Era::Babbage)));
    }
}

/// The tip is the first block of an epoch and the node restarts. A peer brings another
/// first block on the same parent, so its chain leaves ours in the epoch before, which has
/// no view. Its header is judged, by the view of its own epoch and in the era the fork
/// gives it; it does not wait for our chain, which could not move without it. With the
/// era of the epoch before known and without.
#[test]
fn after_a_restart_another_first_block_of_the_epoch_is_judged() {
    for known in [true, false] {
        let (mut c, _) = past_a_voted_fork();
        let mut ledger = ledger_after_a_restart(&mut c);
        if !known {
            ledger.genesis_config = None;
        }
        let restarted = views_after_a_restart(&ledger, EpochNo(0));
        let parent = c.applied.len() - 2;
        let votes = c.applied[parent].live.mark().after_voting;
        assert!(matches!(
            restarted.lookup(EpochNo(0), EpochNo(0), EpochNo(1)),
            ViewLookup::Known(_)
        ));
        assert_eq!(
            restarted.era_from(EpochNo(0), votes, FORK_K, EpochNo(1)),
            Ok(Some(Era::Conway)),
            "{known}"
        );
    }
}

/// Where the count of the blocks after the voting deadline is not known at the
/// intersection (the history of a restarted node starts at a ledger that does not have
/// it), the restarted table asks for it exactly where the live one does: only when a fork
/// by version follows and the blocks counted so far are fewer than k. The node then
/// counts them from its store and asks again (`HeaderShadow::count_votes`); a header is
/// not left waiting for our chain to move.
#[test]
fn after_a_restart_an_unknown_count_is_asked_for_as_on_the_live_table() {
    let (mut c, shared) = past_a_voted_fork();
    let restarted = views_after_a_restart(&ledger_after_a_restart(&mut c), EpochNo(0));
    let tip = c.applied[shared].live.tip().expect("a block has a tip");
    let counted = c.applied[shared].live.mark().after_voting;
    for blocks in [0, counted.blocks, FORK_K - 1, FORK_K, FORK_K + 1] {
        let votes = super::header_state::AfterVoting {
            blocks,
            uncounted: Some(tip),
        };
        let expected = if blocks >= FORK_K {
            Ok(Some(Era::Conway))
        } else {
            Err(tip)
        };
        for (name, views) in [("live", &c.views), ("restarted", &restarted)] {
            assert_eq!(
                views.era_from(EpochNo(0), votes, FORK_K, EpochNo(1)),
                expected,
                "{name} {blocks}"
            );
            // No fork lies between the intersection and a header of its own epoch.
            assert_eq!(
                views.era_from(EpochNo(0), votes, FORK_K, EpochNo(0)),
                Ok(Some(Era::Babbage)),
                "{name} {blocks}"
            );
        }
    }
    // Without the era of epoch 0 the count is never asked for: the answer is the view's.
    let (mut c, shared) = past_a_voted_fork();
    let mut ledger = ledger_after_a_restart(&mut c);
    ledger.genesis_config = None;
    let restarted = views_after_a_restart(&ledger, EpochNo(0));
    let tip = c.applied[shared].live.tip().expect("a block has a tip");
    let votes = super::header_state::AfterVoting {
        blocks: 0,
        uncounted: Some(tip),
    };
    assert_eq!(
        restarted.era_from(EpochNo(0), votes, FORK_K, EpochNo(1)),
        Ok(Some(Era::Conway))
    );
}

/// The eras the ledger gives for its own epochs: the one its chain began in and each one it
/// crossed into, from that era's first epoch; without a genesis configuration nothing before
/// the first crossing. Outside the epochs from the immutable tip's to the tip's the table has
/// no answer of its own.
#[test]
fn the_ledger_names_the_eras_of_its_chain() {
    let (mut c, _) = past_a_voted_fork();
    assert_eq!(
        c.ledger.eras_of_own_epochs(),
        vec![(EpochNo(0), Era::Babbage), (EpochNo(1), Era::Conway)]
    );
    let mut unconfigured = ledger_after_a_restart(&mut c);
    unconfigured.genesis_config = None;
    assert_eq!(
        unconfigured.eras_of_own_epochs(),
        vec![(EpochNo(1), Era::Conway)]
    );
    assert_eq!(Chain::new().ledger.eras_of_own_epochs(), vec![]);
    // The immutable tip is in epoch 1: an intersection in epoch 0 cannot be, and the
    // table has no era of its own for it though the record does. The answer is the
    // view's of the header's epoch.
    let restarted = views_after_a_restart(&ledger_after_a_restart(&mut c), EpochNo(1));
    let votes = c.applied[c.applied.len() - 1].live.mark().after_voting;
    assert_eq!(
        restarted.era_from(EpochNo(1), votes, FORK_K, EpochNo(1)),
        Ok(Some(Era::Conway))
    );
    let before = c.applied[c.applied.len() - 2].live.mark().after_voting;
    assert_eq!(
        restarted.era_from(EpochNo(0), before, FORK_K, EpochNo(0)),
        Ok(None)
    );
}

/// A record that lacks the crossing into the ledger's own era is not used, though the
/// configuration names the era the chain began in: taken for whole, it would hold every
/// header to that era. The table then has no era of its own for any epoch, and answers with
/// its views: a header in the tip's epoch has the era our chain has there, so none of our
/// chain's era is refused.
#[test]
fn a_ledger_with_a_gap_in_its_record_of_eras_answers_with_its_views() {
    let (mut c, _) = past_a_voted_fork();
    let mut imported = ledger_after_a_restart(&mut c);
    imported.era_starts.clear();
    assert_eq!(imported.eras_of_own_epochs(), vec![]);
    let views = views_after_a_restart(&imported, EpochNo(0));
    let tip = c.applied[c.applied.len() - 1].live.mark().after_voting;
    let before = c.applied[c.applied.len() - 2].live.mark().after_voting;
    // The import point's own epoch, which has a view.
    assert_eq!(
        views.era_from(EpochNo(1), tip, FORK_K, EpochNo(1)),
        Ok(Some(Era::Conway))
    );
    // An epoch before it, whatever is said of the blocks there.
    for votes in [tip, before] {
        assert_eq!(
            views.era_from(EpochNo(0), votes, FORK_K, EpochNo(1)),
            Ok(Some(Era::Conway)),
            "{votes:?}"
        );
        assert_eq!(
            views.era_from(EpochNo(0), votes, FORK_K, EpochNo(0)),
            Ok(None),
            "{votes:?}"
        );
    }
}

/// A forecast crosses one hard fork, where a block crosses all that are due.
#[test]
fn a_forecast_takes_one_hard_fork_and_a_block_takes_them_all() {
    let mut c = Chain::configured(|ledger| {
        ledger.set_hard_fork_triggers([(Era::Conway, 1), (Era::Dijkstra, 1)].into());
    });
    c.apply(90);
    let votes = c.applied[0].live.mark().after_voting;
    let era = |epoch| c.views.era_from(EpochNo(0), votes, FORK_K, EpochNo(epoch));
    assert_eq!(era(0), Ok(Some(Era::Babbage)));
    assert_eq!(era(1), Ok(Some(Era::Conway)));
    assert_eq!(c.ledger.era_at_slot_after_tick(EPOCH), Era::Dijkstra);
}

/// In an epoch shorter than two stability windows whose only block is its first, nothing
/// has settled the update that its boundary predicted. The tick into the next epoch does it
/// first, and so does the forecast: the header view, the forger's limits and the applied
/// block agree. Where the epoch is long enough the tick does not settle it, and the
/// forecast keeps the present parameters.
#[test]
fn a_pending_update_is_settled_by_the_tick_into_the_next_epoch() {
    for (window, settled) in [(60, true), (51, true), (50, true), (40, false), (20, false)] {
        let mut c = Chain::configured(|ledger| {
            ledger.era = Era::Conway;
            ledger.epochs.protocol_params.protocol_version_major = 9;
            ledger.epochs.prev_protocol_version_major = 9;
            ledger.stability_window_3kf = window;
        });
        for epoch in 0..4 {
            c.apply(epoch * EPOCH + 2);
            for i in 0..POOLS {
                c.set_stake(i, 1_000_000_000_000);
            }
        }
        for id in [0x41, 0x42] {
            let action = if id == 0x41 {
                GovAction::HardForkInitiation {
                    prev_action_id: None,
                    protocol_version: (10, 0),
                }
            } else {
                GovAction::ParameterChange {
                    prev_action_id: None,
                    protocol_param_update: Box::new(ProtocolParamUpdate {
                        max_block_body_size: Some(70_002),
                        max_block_header_size: Some(1_202),
                        ..Default::default()
                    }),
                    policy_hash: None,
                }
            };
            c.propose(id, action);
        }
        // The next boundary freezes the votes, the one after it enacts the hard fork, and a
        // later one the limits.
        let mut enacted = 0;
        for epoch in 4..9 {
            let slot = epoch * EPOCH + 2;
            let adopted = |c: &Chain| {
                let p = &c.ledger.epochs.protocol_params;
                (
                    p.protocol_version_major,
                    p.max_block_body_size,
                    p.max_block_header_size,
                )
            };
            let before = adopted(&c);
            let forecast = (
                c.ledger.protocol_major_for_slot(slot),
                c.ledger.block_capacity_after_tick(slot).0,
                c.ledger.max_block_header_size_after_tick(slot),
            );
            let ViewLookup::Known(view) =
                c.views
                    .lookup(EpochNo(epoch - 1), EpochNo(epoch - 1), EpochNo(epoch))
            else {
                panic!("the next epoch's view")
            };
            c.apply(slot);
            let changed = adopted(&c) != before;
            enacted += usize::from(changed);
            let known = if settled { adopted(&c) } else { before };
            let at = format!("window {window}, epoch {epoch}");
            assert_eq!(forecast, known, "{at}: the ledger's forecast");
            assert_eq!(
                (
                    view.protocol_major,
                    view.max_block_body_size,
                    view.max_block_header_size
                ),
                known,
                "{at}: the header view"
            );
        }
        assert_eq!(
            enacted, 2,
            "control: the fork and the limits, window {window}"
        );
    }
}

/// The endorser block a header announces may be certified by the next header, in the same epoch,
/// and by no other. A rewind brings the announcement back.
#[test]
fn an_announcement_is_the_last_headers_alone() {
    use dugite_primitives::block::{EbReferencesAnnouncement, LeiosHeaderFields};
    use dugite_primitives::leios::{Certifiable, WhyNotCertifiable};

    let mut c = Chain::new();
    c.apply(5);
    let clock = c.clock();
    let mut h = HeaderHistory::new(c.applied[0].live.clone());
    let nothing = |why, slot: u64| Certifiable::Nothing {
        why,
        predecessor: Some(SlotNo(slot)),
    };
    let none = WhyNotCertifiable::NothingAnnounced;
    let at = |h: &HeaderHistory, slot| h.current().certifiable_at(&clock, SlotNo(slot));
    assert_eq!(at(&h, 6), nothing(none, 5), "of an earlier era");

    let mut points = vec![];
    for (slot, announces) in [(10, true), (30, false), (40, true), (EPOCH + 2, false)] {
        let mut header = c.next_block(slot).header;
        header.leios = Some(Box::new(LeiosHeaderFields {
            body_cbor: vec![],
            contains_leios_cert: false,
            eb_announcement: announces.then_some(EbReferencesAnnouncement {
                hash: Hash32::ZERO,
                size: 1,
            }),
        }));
        points.push(Point::Specific(header.slot, header.header_hash));
        h.follow(&clock, Era::Dijkstra, Nonce::Neutral, &header);
        let expected = if announces {
            Certifiable::AnnouncedAt(SlotNo(slot))
        } else {
            nothing(none, slot)
        };
        assert_eq!(at(&h, slot + 1), expected, "{slot}");
        if announces {
            let last = (slot / EPOCH + 1) * EPOCH - 1;
            assert_eq!(at(&h, last), expected);
            let old = WhyNotCertifiable::AnnouncedInPreviousEpoch;
            assert_eq!(at(&h, last + 1), nothing(old, slot));
        }
    }
    assert!(h.rewind(&points[2]));
    assert_eq!(at(&h, 41), Certifiable::AnnouncedAt(SlotNo(40)));
    assert!(h.rewind(&points[1]));
    assert_eq!(at(&h, 41), nothing(none, 30));
    assert!(h.rewind(&points[0]));
    assert_eq!(at(&h, 41), Certifiable::AnnouncedAt(SlotNo(10)));
}

/// A ledger that no block was applied to since its start has the announcement of its tip in its
/// own state.
#[test]
fn a_restarted_ledger_knows_the_announcement() {
    use crate::state::EbAnnouncement;
    use dugite_primitives::block::EbReferencesAnnouncement;
    use dugite_primitives::leios::Certifiable;
    let mut c = Chain::new();
    c.apply(5);
    let mut ledger = c.ledger.clone();
    ledger.era = Era::Dijkstra;
    ledger.header_history = None;
    let at = |l: &LedgerState| l.certifiable_at(SlotNo(6));
    assert!(matches!(at(&ledger), Certifiable::Nothing { .. }));
    ledger.last_eb_announcement = Some(EbAnnouncement {
        announcement: EbReferencesAnnouncement {
            hash: Hash32::ZERO,
            size: 1,
        },
        issuer: Hash28::ZERO,
        slot: SlotNo(5),
        header_hash: Hash32::ZERO,
        is_applied: false,
    });
    ledger.header_history = None;
    assert_eq!(at(&ledger), Certifiable::AnnouncedAt(SlotNo(5)));
}
