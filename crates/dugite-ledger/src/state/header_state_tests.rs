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
use super::tests::{governance_test_state, make_test_block};
use super::{BlockValidationMode, LedgerState};
use crate::ledger_seq::LedgerSeq;

const EPOCH: u64 = 100;
/// `3k/f`: the forecast range, and Babbage's nonce freeze.
const W3: u64 = 20;
/// `4k/f`: the nonce freeze from Conway on.
const W4: u64 = 27;
const POOLS: u8 = 5;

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

    /// The chain described at the top of the file.
    fn with_every_change() -> Self {
        let mut c = Self::new();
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
                assert_eq!(v.era, Some(state.era_at_slot_after_tick(slot)), "{at}");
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
    let c = Chain::with_every_change();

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
    let mut c = Chain::with_every_change();
    // Back over five boundaries, one block at a time.
    while c.ledger.epoch.0 > 4 {
        c.compare_views();
        let to = c.applied.len() - 2;
        c.rollback(to);
    }
    assert_eq!(c.ledger.epoch.0, 4);
    c.compare_views();
}

/// A fork that crosses a boundary with other stake has its own views, and the
/// abandoned branch's are gone.
#[test]
fn after_a_fork_switch_the_table_is_the_new_chains() {
    let mut c = Chain::with_every_change();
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

    // A snapshot of a chain this ledger was never on starts a new history.
    let mut other = Chain::new();
    other.apply(3);
    other.ledger.adopt_snapshot_state(snapshot);
    let h = other.ledger.header_history();
    assert!(h.is_empty());
    assert_eq!(h.current().point(), c.ledger.tip.point);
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

    let loaded = LedgerState::from(LedgerStateSnapshot::from(&c.ledger));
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
    let n = loaded.header_history().current().mark().after_voting;
    assert_eq!((n.blocks, n.uncounted), (0, last.live.tip()));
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
    for (slot, blocks, exact) in [(59, 0, true), (60, 1, false), (61, 2, false)] {
        c.apply(slot);
        let n = c.ledger.header_history().current().mark().after_voting;
        assert_eq!((n.blocks, n.uncounted), (blocks, None), "slot {slot}");

        // Loaded at this block, a ledger knows the count only before the deadline.
        let tip = &c.applied.last().unwrap().block;
        let loaded = c.seq.state_at(tip.slot(), tip.hash()).unwrap();
        let n = loaded.header_history().current().mark().after_voting;
        assert_eq!(
            (n.blocks, n.uncounted.is_none()),
            (0, exact),
            "loaded at slot {slot}"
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
