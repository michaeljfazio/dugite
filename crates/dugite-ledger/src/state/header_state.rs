//! What judging a header needs, without applying its block.
//!
//! Haskell's ChainSync client validates each header of a peer's chain as it
//! arrives (`checkValid`), against two things this module models:
//!
//! * the chain-dependent state (`PraosState`) after the peer's PREVIOUS header:
//!   [`HeaderState`], with [`HeaderHistory`] standing for `HeaderStateHistory`
//!   (ouroboros-consensus 5.5.0.0, `HeaderStateHistory.hs`), which a rollback of
//!   the peer rewinds;
//! * the ledger view forecast from the ledger state at the most recent
//!   intersection of the peer's chain with ours. [`HeaderViews`] keeps one view
//!   per epoch of our own chain instead of one ledger state per block.
//!
//! One view per epoch is enough because everything in it is fixed for an epoch:
//! a slot in the intersection's epoch reads the state's own `nesPd` and
//! parameters; a slot in the next epoch reads `mark` and the parameters the
//! boundary adopts, and both are settled by the time a slot there is within the
//! forecast range (`3k/f`, where parameter changes stop at `6k/f` before the
//! boundary). `header_state_tests` compares the table with the forecast from
//! the ledger state at each intersection.
//!
//! Our own chain has such a history too, [`LedgerState::header_history`], from
//! which a peer's is started: k + 1 states, written by every block apply.
//!
//! The state of a header is kept in every era, so that a chain which crosses from
//! an older era has it on the other side. Judging an older era's header needs
//! more (the overlay schedule, Byron's delegation), which is not modelled here.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use dugite_primitives::block::{BlockHeader, EbReferencesAnnouncement, Point, Tip};
use dugite_primitives::dijkstra_params::DijkstraPParams;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, Hash28, Hash32};
use dugite_primitives::leios::{
    Certifiable, EndorserBlockLimits, LeiosHeaderLimits, WhyNotCertifiable,
};
use dugite_primitives::nonce::Nonce;
use dugite_primitives::time::{BlockNo, EpochNo, SlotNo};
use dugite_primitives::transaction::{ExUnits, Rational};

use super::substates::ConsensusSubState;
use super::{
    next_fork, EpochSnapshots, IssuerView, LedgerState, LeiosSeat, StakeSnapshot, VersionChange,
};
use crate::eras::common::{compute_epoch_boundary_nonce, fold_header_nonce, EpochNonceMode};

/// The chain's slot arithmetic: genesis constants, the same for every state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeaderClock {
    pub(super) epoch_length: u64,
    pub(super) shelley_transition_epoch: u64,
    pub(super) byron_epoch_length: u64,
    /// `3k/f`, the window in which Babbage freezes the candidate nonce.
    pub(super) window_3kf: u64,
    /// `4k/f`, the same from Conway on.
    pub(super) window_4kf: u64,
    pub(super) security_param: u64,
}

impl HeaderClock {
    pub fn of(ledger: &LedgerState) -> Self {
        Self {
            epoch_length: ledger.epoch_length,
            shelley_transition_epoch: ledger.shelley_transition_epoch,
            byron_epoch_length: ledger.byron_epoch_length,
            window_3kf: ledger.stability_window_3kf,
            window_4kf: ledger.randomness_stabilisation_window,
            security_param: ledger.security_param,
        }
    }

    pub fn epoch_of_slot(&self, slot: SlotNo) -> EpochNo {
        let byron_slots = self.byron_end();
        EpochNo(if slot.0 < byron_slots {
            slot.0.checked_div(self.byron_epoch_length).unwrap_or(0)
        } else {
            self.shelley_transition_epoch
                .saturating_add((slot.0 - byron_slots) / self.epoch_length)
        })
    }

    /// Byron's slots end here.
    fn byron_end(&self) -> u64 {
        self.byron_epoch_length
            .saturating_mul(self.shelley_transition_epoch)
    }

    /// The first slot that is past the forecast range of an intersection at
    /// `from`, for a header at `slot`. In Byron the range is `2k`, counted from
    /// slot 0 at Origin (`Byron/Ledger/Ledger.hs`, `ledgerViewForecastAt`), and
    /// for a later era's slot Shelley's whole range, `3k/f`, from its first slot on
    /// (`Cardano/CanHardFork.hs`, `crossEraForecastByronToShelleyWrapper`).
    pub fn forecast_end(&self, from: Option<SlotNo>, slot: SlotNo) -> u64 {
        let byron_end = self.byron_end();
        let (start, range) = if from.map_or(0, |s| s.0) >= byron_end {
            (from.map_or(0, |s| s.0.saturating_add(1)), self.window_3kf)
        } else if slot.0 >= byron_end {
            (byron_end, self.window_3kf)
        } else {
            (
                from.map_or(0, |s| s.0).saturating_add(1),
                self.security_param.saturating_mul(2),
            )
        };
        start.saturating_add(range)
    }

    fn first_slot_of_epoch(&self, epoch: u64) -> u64 {
        crate::eras::common::first_slot_of_shelley_epoch(
            epoch,
            self.shelley_transition_epoch,
            self.byron_epoch_length,
            self.epoch_length,
        )
    }

    /// The epoch `slot` is in, and the start of that epoch's last `windows` stability
    /// windows, as the ledger's own rules count it: `firstSlotNextEpoch *- (windows *
    /// stabilityWindow)` (cardano-ledger `getTheSlotOfNoReturn` with 2, DELEG's
    /// `checkSlotNotTooLate` with 1). `*-` stops at 0 (`Slot.hs` L63-64), unlike
    /// [`Self::voting_deadline`].
    pub(crate) fn epoch_and_last_windows(&self, slot: SlotNo, windows: u64) -> (u64, u64) {
        let epoch = self.epoch_of_slot(slot).0;
        let next = self.first_slot_of_epoch(epoch.saturating_add(1));
        let last = self.window_3kf.saturating_mul(windows);
        (epoch, next.saturating_sub(last))
    }

    /// `votingDeadline` of the epoch `slot` is in (`Shelley/Ledger/Ledger.hs`
    /// L720-721): two stability windows before the epoch ends.
    ///
    /// It wraps around when the chain is not that old yet, as consensus' `subSlots`
    /// does (`HardFork/History/Util.hs` L25-26, a plain `-` on `Word64`), and then no
    /// block of the epoch counts. That is the first epoch of a chain with short ones.
    /// The ledger's own `*-` stops at 0 instead: the two are not the same function.
    /// `subSlots` has an assertion before it, so this is what a cardano-node does that
    /// is built without assertions, as the released ones are taken to be.
    pub fn voting_deadline(&self, slot: SlotNo) -> u64 {
        let next = self.epoch_of_slot(slot).0.saturating_add(1);
        self.first_slot_of_epoch(next)
            .wrapping_sub(self.window_3kf.saturating_mul(2))
    }

    /// Whether a block at `slot` counts for `shelleyAfterVoting`
    /// (`Shelley/Ledger/Ledger.hs` L692-699).
    fn is_after_voting(&self, slot: SlotNo) -> bool {
        slot.0 >= self.voting_deadline(slot)
    }

    /// `isNewEpoch`: the tick from `tip` to `slot` enters another epoch, and the count
    /// starts again (L552-559). Origin is taken for epoch 0.
    fn is_new_epoch(&self, tip: Option<SlotNo>, slot: SlotNo) -> bool {
        tip.map_or(EpochNo(0), |s| self.epoch_of_slot(s)) != self.epoch_of_slot(slot)
    }

    /// The first slot whose block counts for [`AfterVoting`] in the epoch `slot` is in.
    /// The count starts again with every epoch (L554-559), and in one shorter than two
    /// stability windows the deadline is before its start.
    pub fn votes_count_from(&self, slot: SlotNo) -> u64 {
        self.voting_deadline(slot)
            .max(self.first_slot_of_epoch(self.epoch_of_slot(slot).0))
    }
}

/// The nonces of `PraosState` (`Protocol/Praos.hs` L270-290) that header
/// validation reads or evolves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Nonces {
    evolving: Hash32,
    candidate: Hash32,
    epoch: Hash32,
    lab: Hash32,
    last_epoch_block: Hash32,
}

impl Nonces {
    fn of(c: &ConsensusSubState) -> Self {
        Self {
            evolving: c.evolving_nonce,
            candidate: c.candidate_nonce,
            epoch: c.epoch_nonce,
            lab: c.lab_nonce,
            last_epoch_block: c.last_epoch_block_nonce,
        }
    }
}

/// `shelleyAfterVoting` (`Shelley/Ledger/Ledger.hs` L299-310): the blocks of the
/// tip's epoch at or after the voting deadline. Haskell takes a hard fork for
/// known once there are k of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AfterVoting {
    pub blocks: u64,
    /// Set when the history starts at a ledger that does not know its count
    /// ([`LedgerState::blocks_after_voting`]), whose last block this is: `blocks` counts
    /// only those after it, and is a lower bound.
    pub uncounted: Option<HeaderTip>,
}

impl AfterVoting {
    const NONE: Self = Self {
        blocks: 0,
        uncounted: None,
    };
}

/// The last header of a chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeaderTip {
    pub slot: SlotNo,
    pub hash: Hash32,
    pub block_no: BlockNo,
}

impl HeaderTip {
    fn of(ledger: &LedgerState) -> Option<Self> {
        Self::of_tip(&ledger.tip)
    }

    fn of_tip(tip: &Tip) -> Option<Self> {
        match tip.point {
            Point::Origin => None,
            Point::Specific(slot, hash) => Some(Self {
                slot,
                hash,
                block_no: tip.block_number,
            }),
        }
    }
}

/// A point of a chain without its nonces: what the forecast from there depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeaderMark {
    pub tip: Option<HeaderTip>,
    pub after_voting: AfterVoting,
}

impl HeaderMark {
    /// The epoch of the last header; 0 at Origin, as `isNewEpoch` has it.
    pub fn epoch(&self, clock: &HeaderClock) -> EpochNo {
        self.tip.map_or(EpochNo(0), |t| clock.epoch_of_slot(t.slot))
    }
}

impl From<&BlockHeader> for HeaderTip {
    fn from(header: &BlockHeader) -> Self {
        Self {
            slot: header.slot,
            hash: header.header_hash,
            block_no: header.block_number,
        }
    }
}

/// The endorser block that the last header of a chain announces (`praosStateLeiosAnnouncement`,
/// ouroboros-consensus 12.0.1 `Protocol/PolyPraos.hs`). The state of an earlier era is translated
/// to one with none (`Protocol/Praos2.hs`, `translateChainDepState`).
fn announced_by(header: &BlockHeader) -> Option<EbReferencesAnnouncement> {
    header.leios.as_deref()?.eb_announcement
}

/// The header state after one header of a chain (Haskell `HeaderState`: the
/// annotated tip and the chain-dependent state).
#[derive(Debug, Clone, PartialEq)]
pub struct HeaderState {
    tip: Option<HeaderTip>,
    nonces: Nonces,
    after_voting: AfterVoting,
    announcement: Option<EbReferencesAnnouncement>,
    opcert_counters: imbl::HashMap<Hash28, u64>,
}

impl HeaderState {
    /// The header state of the ledger's own tip.
    pub fn of_ledger(ledger: &LedgerState) -> Self {
        let c = &ledger.consensus;
        let tip = HeaderTip::of(ledger);
        let clock = HeaderClock::of(ledger);
        Self {
            tip,
            nonces: Nonces::of(c),
            after_voting: match ledger.blocks_after_voting {
                Some(blocks) => AfterVoting {
                    blocks: blocks.into(),
                    uncounted: None,
                },
                None => {
                    // Genesis, an import and our own snapshot all have the count.
                    static REPORTED: std::sync::Once = std::sync::Once::new();
                    if let Some(tip) = tip {
                        REPORTED.call_once(|| {
                            tracing::warn!(
                                slot = tip.slot.0,
                                hash = %tip.hash.to_hex(),
                                "The ledger state came without the number of blocks after \
                                 the voting deadline: headers of the next epoch wait until \
                                 it is counted from the store"
                            );
                        });
                    }
                    AfterVoting {
                        blocks: 0,
                        uncounted: tip.filter(|t| clock.is_after_voting(t.slot)),
                    }
                }
            },
            announcement: ledger.last_eb_announcement.map(|eb| eb.announcement),
            opcert_counters: c.opcert_counters.iter().map(|(k, v)| (*k, *v)).collect(),
        }
    }

    pub fn tip(&self) -> Option<HeaderTip> {
        self.tip
    }

    pub fn point(&self) -> Point {
        self.tip
            .map_or(Point::Origin, |t| Point::Specific(t.slot, t.hash))
    }

    pub fn mark(&self) -> HeaderMark {
        HeaderMark {
            tip: self.tip,
            after_voting: self.after_voting,
        }
    }

    pub fn epoch(&self, clock: &HeaderClock) -> EpochNo {
        self.mark().epoch(clock)
    }

    /// The part a header check reads, to compare with another way of getting it:
    /// nonces and counters. [`Self::after_voting`] depends on where a history
    /// starts.
    #[cfg(test)]
    pub(super) fn chain_state(&self) -> impl PartialEq + std::fmt::Debug + '_ {
        (self.nonces, &self.opcert_counters)
    }

    /// The endorser block that a header at `slot` on top of this state may certify, but for the
    /// time that must have passed (`certifiablePolyPraos`, and the epoch boundary of
    /// `tickChainDepStatePolyPraos`, `Protocol/PolyPraos.hs`).
    pub fn certifiable_at(&self, clock: &HeaderClock, slot: SlotNo) -> Certifiable {
        let predecessor = self.tip.map(|t| t.slot);
        let nothing = |why| Certifiable::Nothing { why, predecessor };
        match (self.announcement, predecessor) {
            (None, _) | (_, None) => nothing(WhyNotCertifiable::NothingAnnounced),
            (Some(_), Some(announced)) => {
                if clock.epoch_of_slot(slot) == clock.epoch_of_slot(announced) {
                    Certifiable::AnnouncedAt(announced)
                } else {
                    nothing(WhyNotCertifiable::AnnouncedInPreviousEpoch)
                }
            }
        }
    }

    /// The operational-certificate counter recorded for `pool`. `None` is not 0:
    /// Haskell lets an absent pool start at 0 only when it is in the pool
    /// distribution (`Protocol/Praos.hs`, `currentIssueNo`).
    pub fn opcert_counter(&self, pool: &Hash28) -> Option<u64> {
        self.opcert_counters.get(pool).copied()
    }

    /// The epoch nonce a header of `era` at `slot` on top of this state is judged
    /// by. `extra_entropy` is that of the slot's epoch
    /// ([`EpochHeaderView::extra_entropy`]); Praos does not read it.
    pub fn epoch_nonce_at(
        &self,
        clock: &HeaderClock,
        era: Era,
        extra_entropy: Nonce,
        slot: SlotNo,
    ) -> Hash32 {
        self.ticked(clock, era, extra_entropy, slot).epoch
    }

    /// `tickChainDepState` (`Protocol/Praos.hs` L442-469, and TPraos' TICKN): ONE
    /// step when the slot is in a later epoch than the last header, however many
    /// epochs lie between.
    ///
    /// Byron has no nonces. The ledger holds the neutral ones through it, from
    /// which a step changes nothing.
    fn ticked(&self, clock: &HeaderClock, era: Era, extra_entropy: Nonce, slot: SlotNo) -> Nonces {
        let mut n = self.nonces;
        if clock.epoch_of_slot(slot) != self.epoch(clock) {
            n.epoch = compute_epoch_boundary_nonce(
                EpochNonceMode::for_era(era),
                n.candidate,
                n.last_epoch_block,
                extra_entropy,
            );
            n.last_epoch_block = n.lab;
        }
        n
    }

    /// `reupdateChainDepState` (`Protocol/Praos.hs` L503-538, and its TPraos
    /// form): record a header, unchecked. Returns what undoes it.
    fn follow(
        &mut self,
        clock: &HeaderClock,
        era: Era,
        extra_entropy: Nonce,
        header: &BlockHeader,
    ) -> Undo {
        if era == Era::Byron {
            return self.follow_byron(clock, HeaderTip::from(header));
        }
        let mut nonces = self.ticked(clock, era, extra_entropy, header.slot);
        let next_epoch = clock.epoch_of_slot(header.slot).0.saturating_add(1);
        fold_header_nonce(
            header,
            header.slot.0,
            clock.first_slot_of_epoch(next_epoch),
            if era >= Era::Conway {
                clock.window_4kf
            } else {
                clock.window_3kf
            },
            &mut nonces.evolving,
            &mut nonces.candidate,
            &mut nonces.lab,
        );
        let counter = (
            blake2b_224(&header.issuer_vkey),
            header.operational_cert.sequence_number,
        );
        self.advance(
            clock,
            era,
            HeaderTip::from(header),
            nonces,
            announced_by(header),
            Some(counter),
        )
    }

    /// The same for a Byron header, which has no nonce and no counter.
    fn follow_byron(&mut self, clock: &HeaderClock, tip: HeaderTip) -> Undo {
        let mut nonces = self.ticked(clock, Era::Byron, Nonce::Neutral, tip.slot);
        nonces.lab = Hash32::ZERO;
        self.advance(clock, Era::Byron, tip, nonces, None, None)
    }

    /// Move to the state after `tip`.
    fn advance(
        &mut self,
        clock: &HeaderClock,
        era: Era,
        tip: HeaderTip,
        nonces: Nonces,
        announcement: Option<EbReferencesAnnouncement>,
        counter: Option<(Hash28, u64)>,
    ) -> Undo {
        let mut after_voting = self.after_voting;
        // The same rule as `LedgerState::count_after_voting`: Byron counts nothing.
        if era == Era::Byron || clock.is_new_epoch(self.tip.map(|t| t.slot), tip.slot) {
            after_voting = AfterVoting::NONE;
        }
        if era != Era::Byron && clock.is_after_voting(tip.slot) {
            after_voting.blocks += 1;
        }
        Undo {
            counter: counter.map(|(pool, n)| (pool, self.opcert_counters.insert(pool, n))),
            tip: self.tip.replace(tip),
            nonces: std::mem::replace(&mut self.nonces, nonces),
            after_voting: std::mem::replace(&mut self.after_voting, after_voting),
            announcement: std::mem::replace(&mut self.announcement, announcement),
        }
    }
}

/// The state before one header, as the parts that header changed.
#[derive(Debug, Clone)]
struct Undo {
    tip: Option<HeaderTip>,
    nonces: Nonces,
    after_voting: AfterVoting,
    announcement: Option<EbReferencesAnnouncement>,
    /// The issuer and its counter before the header, `None` when it had none.
    counter: Option<(Hash28, Option<u64>)>,
}

/// The header states along a chain (Haskell `HeaderStateHistory`): the last one
/// whole, the earlier ones as one small undo record per header. A clone shares
/// its records with the original.
#[derive(Clone)]
pub struct HeaderHistory {
    current: HeaderState,
    /// Behind a pointer: the vector moves chunks of 64 records through the stack,
    /// which took over 600 KiB of it in a debug build when it held the records.
    undo: imbl::Vector<Arc<Undo>>,
    /// See [`Self::restarts`].
    restarts: u64,
}

/// The ledger state has one of these: its `Debug` must not print k records.
impl std::fmt::Debug for HeaderHistory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeaderHistory")
            .field("point", &self.current.point())
            .field("len", &self.undo.len())
            .finish()
    }
}

impl HeaderHistory {
    /// Start with one state, which no rewind goes behind.
    pub fn new(first: HeaderState) -> Self {
        Self {
            current: first,
            undo: imbl::Vector::new(),
            restarts: 0,
        }
    }

    /// How often the history of our own chain has started again with one state, because
    /// it did not lead to the ledger's state. After a rollback to a ledger snapshot that
    /// is older than all its states, the blocks applied again fill it: whether anything
    /// is missing shows when the ledger is published.
    pub fn restarts(&self) -> u64 {
        self.restarts
    }

    /// The state after the last header.
    pub fn current(&self) -> &HeaderState {
        &self.current
    }

    /// Number of headers a rewind can go back.
    pub fn len(&self) -> usize {
        self.undo.len()
    }

    pub fn is_empty(&self) -> bool {
        self.undo.is_empty()
    }

    /// Record the next header. `era` is the era of its slot, `extra_entropy` that
    /// of its epoch.
    pub fn follow(
        &mut self,
        clock: &HeaderClock,
        era: Era,
        extra_entropy: Nonce,
        header: &BlockHeader,
    ) {
        let undo = self.current.follow(clock, era, extra_entropy, header);
        self.undo.push_back(Arc::new(undo));
    }

    /// Record the next header, of the Byron era.
    pub fn follow_byron(&mut self, clock: &HeaderClock, tip: HeaderTip) {
        let undo = self.current.follow_byron(clock, tip);
        self.undo.push_back(Arc::new(undo));
    }

    /// The `i`th state, the oldest first; the last is the current one.
    fn state(&self, i: usize) -> (HeaderMark, &Nonces) {
        let (tip, after_voting, nonces) = match self.undo.get(i) {
            Some(u) => (u.tip, u.after_voting, &u.nonces),
            None => {
                let c = &self.current;
                (c.tip, c.after_voting, &c.nonces)
            }
        };
        (HeaderMark { tip, after_voting }, nonces)
    }

    fn tip_at(&self, i: usize) -> Option<HeaderTip> {
        self.state(i).0.tip
    }

    /// The first state in `range` for which `is_before` is false, which holds for
    /// the states of a prefix of it; its end when there is none.
    fn partition(
        &self,
        range: std::ops::Range<usize>,
        is_before: impl Fn(Option<HeaderTip>) -> bool,
    ) -> usize {
        let (mut low, mut high) = (range.start, range.end);
        while low < high {
            let middle = low + (high - low) / 2;
            if is_before(self.tip_at(middle)) {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        low
    }

    /// Where the state after a header is, by the header's hash. The slot only
    /// tells where to look: the ledger's tip after a Byron boundary block keeps
    /// the slot of the block before it.
    fn position(&self, slot: SlotNo, hash: Hash32) -> Option<usize> {
        let states = 0..self.undo.len() + 1;
        let at = self.partition(states.clone(), |t| t.is_none_or(|t| t.slot < slot));
        (at.saturating_sub(1)..=at + 1)
            .filter(|i| states.contains(i))
            .find(|i| self.tip_at(*i).is_some_and(|t| t.hash == hash))
    }

    fn position_of(&self, tip: Option<HeaderTip>) -> Option<usize> {
        match tip {
            Some(t) => self.position(t.slot, t.hash),
            None => self.tip_at(0).is_none().then_some(0),
        }
    }

    /// Where this chain leaves `ours`: the last point they share. `None` when
    /// they share none, so that Haskell's client would end with
    /// `NoMoreIntersection`.
    pub fn intersection(&self, ours: &Self) -> Option<HeaderMark> {
        // Our chain is a prefix of this one, or this one of ours.
        for (a, b) in [(self, ours), (ours, self)] {
            if a.position_of(b.current.tip).is_some() {
                return Some(b.current.mark());
            }
        }
        // They fork. What precedes a shared point is shared, back to the older
        // end of the shorter history.
        let oldest = ours.tip_at(0);
        let from = self.partition(0..self.undo.len() + 1, |t| match (t, oldest) {
            (None, Some(_)) => true,
            (Some(t), Some(o)) => t.slot < o.slot,
            (_, None) => false,
        });
        let fork = self.partition(from..self.undo.len() + 1, |t| ours.position_of(t).is_some());
        (fork > from).then(|| self.state(fork - 1).0)
    }

    /// Compare the states of the headers this chain shares with `ours`, from
    /// `last` back until after `known`. Returns how many were compared, or the
    /// first that differs.
    ///
    /// Each record has the state's nonces and the counter its header replaced, so
    /// records that agree cannot hide counters that do not.
    pub fn compare(
        &self,
        ours: &Self,
        last: Option<HeaderTip>,
        known: Option<HeaderTip>,
    ) -> Result<usize, HeaderTip> {
        let (Some(mut i), Some(mut j)) = (self.position_of(last), ours.position_of(last)) else {
            return Ok(0);
        };
        let mut compared = 0;
        loop {
            let ((a, a_nonces), (b, b_nonces)) = (self.state(i), ours.state(j));
            let Some(tip) = a.tip else { break };
            if a.tip == known || b.tip.is_none_or(|b| b.hash != tip.hash) {
                break;
            }
            // The count starts where the history does, and a boundary block's
            // epoch depends on its slot.
            let votes_agree = a.after_voting.uncounted != b.after_voting.uncounted
                || a.tip != b.tip
                || a.after_voting == b.after_voting;
            let counters_agree = match (i.checked_sub(1), j.checked_sub(1)) {
                (Some(i), Some(j)) => self.undo[i].counter == ours.undo[j].counter,
                _ => true,
            };
            if a_nonces != b_nonces || !votes_agree || !counters_agree {
                return Err(tip);
            }
            compared += 1;
            let (Some(before_i), Some(before_j)) = (i.checked_sub(1), j.checked_sub(1)) else {
                break;
            };
            (i, j) = (before_i, before_j);
        }
        Ok(compared)
    }

    /// The headers after `known`, or the last `most` of them, the newest first.
    pub fn newest_after(
        &self,
        known: Option<HeaderTip>,
        most: usize,
    ) -> impl Iterator<Item = HeaderTip> + '_ {
        (0..=self.undo.len())
            .rev()
            .map_while(|i| self.tip_at(i))
            .take_while(move |t| Some(*t) != known)
            .take(most)
    }

    /// Whether the header is the last of a state in this history.
    pub fn contains(&self, slot: SlotNo, hash: Hash32) -> bool {
        self.position(slot, hash).is_some()
    }

    /// The oldest header a rewind to `point` takes away. `None` when there is none,
    /// or the point is not in the history.
    pub fn first_after(&self, point: &Point) -> Option<HeaderTip> {
        let keep = self.index_of(point)?;
        (keep < self.undo.len())
            .then(|| self.tip_at(keep + 1))
            .flatten()
    }

    /// Where the state at `point` is.
    fn index_of(&self, point: &Point) -> Option<usize> {
        match point {
            Point::Specific(slot, hash) if !point.denotes_origin() => self.position(*slot, *hash),
            _ => self.position_of(None),
        }
    }

    /// The oldest state's tip.
    pub fn oldest(&self) -> Option<HeaderTip> {
        self.tip_at(0)
    }

    /// Go back to `point` (Haskell `HeaderStateHistory.rewind`). `false`, with
    /// nothing changed, when the point is not in the history: the chain cannot be
    /// followed from there.
    #[must_use]
    pub fn rewind(&mut self, point: &Point) -> bool {
        let Some(keep) = self.index_of(point) else {
            return false;
        };
        for undo in self.undo.split_off(keep).iter().rev() {
            match undo.counter {
                Some((pool, Some(n))) => {
                    self.current.opcert_counters.insert(pool, n);
                }
                Some((pool, None)) => {
                    self.current.opcert_counters.remove(&pool);
                }
                None => {}
            }
            self.current.nonces = undo.nonces;
            self.current.after_voting = undo.after_voting;
            self.current.announcement = undo.announcement;
            self.current.tip = undo.tip;
        }
        true
    }

    /// Make one part of a state wrong. Returns the header it is the state of.
    #[cfg(test)]
    pub(super) fn spoil(&mut self, part: u8) -> HeaderTip {
        let wrong = Hash32::from_bytes([1; 32]);
        let mut at = self.undo.len();
        match part {
            0 => self.current.nonces.evolving = wrong,
            1 => self.current.after_voting.blocks += 1,
            2 => Arc::make_mut(self.undo.back_mut().expect("a header")).counter = None,
            _ => {
                at -= 5;
                Arc::make_mut(self.undo.get_mut(at).expect("a header"))
                    .nonces
                    .lab = wrong;
            }
        }
        self.tip_at(at).expect("not Origin")
    }

    /// Whether the last state is the one of the ledger's tip. The counters are
    /// compared by number only: every block apply records its own.
    fn describes(&self, ledger: &LedgerState) -> bool {
        let votes = self.current.after_voting;
        self.current.tip == HeaderTip::of(ledger)
            && self.current.nonces == Nonces::of(&ledger.consensus)
            && self.current.opcert_counters.len() == ledger.consensus.opcert_counters.len()
            && ledger
                .blocks_after_voting
                .is_none_or(|n| votes.uncounted.is_none() && votes.blocks == u64::from(n))
    }

    /// Forget the states before `slot`, our immutable tip: a peer that rolls back
    /// past it is disconnected.
    pub fn trim_before(&mut self, slot: SlotNo) {
        while self
            .undo
            .front()
            .is_some_and(|u| u.tip.is_none_or(|t| t.slot < slot))
        {
            self.undo.pop_front();
        }
    }
}

impl LedgerState {
    /// The header states of our own chain up to the ledger tip: the last
    /// `security_param` blocks and the state before them, or fewer when the
    /// ledger was loaded from a snapshot or imported since.
    ///
    /// Not part of a ledger snapshot. A restart starts from a snapshot k blocks
    /// deep, or on the immutable chain, and applies what follows, which fills it.
    pub fn header_history(&self) -> HeaderHistory {
        match &self.header_history {
            Some(h) if h.describes(self) => h.clone(),
            _ => self.new_header_history(),
        }
    }

    /// What a header at `slot` on top of our tip may certify, see
    /// [`HeaderState::certifiable_at`].
    pub fn certifiable_at(&self, slot: SlotNo) -> Certifiable {
        let clock = HeaderClock::of(self);
        match &self.header_history {
            Some(h) if h.describes(self) => h.current.certifiable_at(&clock, slot),
            _ => HeaderState::of_ledger(self).certifiable_at(&clock, slot),
        }
    }

    /// The limits of the parameters for the Leios part of a header at `slot`. For a slot past
    /// the fork that starts Dijkstra they are the genesis's, which the translation applies.
    pub fn leios_header_limits_at(&self, slot: u64) -> Option<LeiosHeaderLimits> {
        self.with_dijkstra_params_at(slot, |params| {
            LeiosHeaderLimits::new(params, self.slot_config.slot_length)
        })
    }

    /// The limits for an endorser block that is announced at `slot`, as for
    /// [`Self::leios_header_limits_at`].
    pub fn endorser_block_limits_at(&self, slot: u64) -> Option<EndorserBlockLimits> {
        let max_tx_size = self.ticked_protocol_params(slot).max_tx_size;
        self.with_dijkstra_params_at(slot, |params| EndorserBlockLimits::new(params, max_tx_size))
    }

    /// The transactions that one endorser block may hold in a mempool judged at `slot`: bytes,
    /// ExUnits and bytes of reference scripts (`ebCapacityTxMeasure`, ouroboros-consensus 12.0.1
    /// `Shelley/Ledger/Mempool.hs` L910-945 and L993-995). `None` before Dijkstra, and while the
    /// committee of that slot's epoch cannot reach the quorum: no endorser block would be
    /// certified.
    pub fn endorser_block_capacity_at(&self, slot: u64) -> Option<(u64, ExUnits, u64)> {
        let snapshots = &self.epochs.snapshots;
        // The tick over the epoch's boundary makes `mark` the `set`.
        let set = if self.epoch_of_slot(slot) == self.epoch.0.saturating_add(1) {
            &snapshots.mark
        } else {
            &snapshots.set
        };
        self.with_dijkstra_params_at(slot, |params| {
            let threshold = &params.leios_quorum_stake_threshold;
            let possible = match set {
                Some(set) => set.leios_quorum_possible(threshold),
                None => threshold.numerator == 0,
            };
            possible.then(|| {
                (
                    u64::from(params.max_endorser_block_txs_size),
                    params.max_endorser_block_ex_units,
                    u64::from(params.max_ref_script_size_per_endorser_block),
                )
            })
        })
        .flatten()
    }

    /// `f` of the Dijkstra parameters of a block at `slot` after this ledger's tip, `None` in an
    /// earlier era.
    pub(crate) fn with_dijkstra_params_at<T>(
        &self,
        slot: u64,
        f: impl FnOnce(&DijkstraPParams) -> T,
    ) -> Option<T> {
        let params = self.ticked_protocol_params(slot);
        match (&params.dijkstra, &self.dijkstra_genesis) {
            (Some(own), _) => Some(f(own)),
            (None, Some(genesis)) if self.era_at_slot_after_tick(slot) == Era::Dijkstra => {
                Some(f(&genesis.pparams))
            }
            _ => None,
        }
    }

    /// A history with the state of our tip only, in place of the one we have.
    fn new_header_history(&self) -> HeaderHistory {
        let mut new = HeaderHistory::new(HeaderState::of_ledger(self));
        if let Some(old) = &self.header_history {
            new.restarts = old.restarts + u64::from(!old.is_empty());
        }
        new
    }

    /// Make the history end at the current tip, before a block goes on top.
    pub(crate) fn sync_header_history(&mut self) {
        if !self
            .header_history
            .as_ref()
            .is_some_and(|h| h.describes(self))
        {
            self.header_history = Some(self.new_header_history());
        }
    }

    /// Bring [`Self::blocks_after_voting`] to the state after `block`. Runs before the
    /// tip moves. Every era starts with an epoch, whose first block resets the count,
    /// and Byron has none. An unknown count stays unknown until that reset.
    pub(crate) fn count_after_voting(&mut self, block: &dugite_primitives::block::Block) {
        let clock = HeaderClock::of(self);
        let slot = block.slot();
        if block.era == Era::Byron || clock.is_new_epoch(self.tip.point.slot(), slot) {
            self.blocks_after_voting = Some(0);
        }
        if block.era != Era::Byron && clock.is_after_voting(slot) {
            self.blocks_after_voting = self.blocks_after_voting.map(|n| n.saturating_add(1));
        }
    }

    /// Record the block the ledger has just moved its tip to. What the block did
    /// is read from the ledger, so the history cannot differ from it. `header` is `None`
    /// for a block without an operational certificate (Byron).
    pub(crate) fn record_header_state(&mut self, header: Option<&BlockHeader>) {
        let clock = HeaderClock::of(self);
        let (Some(h), Some(tip)) = (&mut self.header_history, HeaderTip::of_tip(&self.tip)) else {
            return;
        };
        let era = if header.is_some() {
            self.era
        } else {
            Era::Byron
        };
        let issuer = header.map(|h| blake2b_224(&h.issuer_vkey));
        let counters = &self.consensus.opcert_counters;
        let counter = issuer.and_then(|pool| Some((pool, *counters.get(&pool)?)));
        let undo = h.current.advance(
            &clock,
            era,
            tip,
            Nonces::of(&self.consensus),
            header.and_then(announced_by),
            counter,
        );
        h.undo.push_back(Arc::new(undo));
        // As `DiffSeq::push_bounded`: 0 is a ledger without its genesis terms.
        while self.security_param > 0 && h.undo.len() as u64 > self.security_param {
            h.undo.pop_front();
        }
    }

    /// Follow a ledger whose state was replaced by an earlier one of its chain.
    pub(crate) fn rewind_header_history(&mut self) {
        let tip = self.tip.point.clone();
        if let Some(h) = &mut self.header_history {
            // A point outside the history leaves it as it is; it is then started
            // again from the ledger.
            let _ = h.rewind(&tip);
        }
        self.sync_header_history();
    }
}

/// A pool distribution: registered VRF key and stake of each pool, and the total.
#[derive(Debug, Default, PartialEq, Eq)]
struct PoolDistribution {
    pools: HashMap<Hash28, (Hash32, u64)>,
    total_active_stake: u64,
    /// `llvCommittee`, from the same snapshot. Empty before Dijkstra.
    leios_committee: Arc<Vec<LeiosSeat>>,
}

impl PoolDistribution {
    fn of_snapshot(snapshot: &StakeSnapshot) -> Self {
        Self {
            pools: snapshot
                .pool_stake
                .iter()
                .filter_map(|(id, stake)| {
                    let registered = snapshot.pool_params.get(id)?;
                    Some((*id, (registered.vrf_keyhash, stake.0)))
                })
                .collect(),
            total_active_stake: snapshot.pool_stake.values().map(|s| s.0).sum(),
            leios_committee: Arc::new(snapshot.leios_committee()),
        }
    }

    /// The distribution `ledger` judges a header in `epoch` by.
    fn of_ledger(ledger: &LedgerState, epoch: EpochNo) -> Self {
        let snapshots = &ledger.epochs.snapshots;
        if let Some(s) = snapshots.issuer_snapshot(ledger.epoch.0, epoch.0) {
            return Self::of_snapshot(s);
        }
        // No snapshot yet, see `LedgerState::issuer_view_for_slot`.
        let stake = ledger.live_pool_stake();
        Self {
            total_active_stake: stake.values().sum(),
            leios_committee: Arc::default(),
            pools: stake
                .into_iter()
                .filter_map(|(id, stake)| {
                    let registered = ledger.certs.pool_params.get(&id)?;
                    Some((id, (registered.vrf_keyhash, stake)))
                })
                .collect(),
        }
    }
}

/// What the ledger contributes to judging the headers of one epoch (Haskell
/// `PraosLedgerView`, with the era the hard-fork combinator is in).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpochHeaderView {
    /// The era of the epoch's blocks: a header with another era tag is refused.
    /// `None` for a ledger without one ([`LedgerState::has_era`]), which takes its
    /// first block's.
    ///
    /// From an intersection before the epoch it may be another one, see
    /// [`HeaderViews::era_from`].
    pub era: Option<Era>,
    /// `ppExtraEntropy`, a term of the epoch nonce before Babbage.
    pub extra_entropy: Nonce,
    /// `plvProtocolVersion`'s major.
    pub protocol_major: u64,
    /// `plvMaxBodySize`.
    pub max_block_body_size: u64,
    /// `plvMaxHeaderSize`.
    pub max_block_header_size: u64,
    /// `plvLeios`. `None` before Dijkstra, and in Dijkstra only without its genesis.
    pub leios: Option<LeiosHeaderLimits>,
    /// What an endorser block announced in this epoch is held to. `None` as `leios`.
    pub endorser_blocks: Option<EndorserBlockLimits>,
    /// `leiosQuorumStakeThreshold`, `None` before Dijkstra.
    pub leios_quorum: Option<Rational>,
    pool_distribution: Arc<PoolDistribution>,
}

impl EpochHeaderView {
    /// The issuer's entry in the epoch's pool distribution. `None` is Haskell's
    /// `VRFKeyUnknown`: the header is refused.
    pub fn issuer(&self, pool: &Hash28) -> Option<IssuerView> {
        let d = &self.pool_distribution;
        d.pools
            .get(pool)
            .map(|(vrf_keyhash, pool_stake)| IssuerView {
                vrf_keyhash: *vrf_keyhash,
                pool_stake: *pool_stake,
                total_active_stake: d.total_active_stake,
            })
    }

    /// Who votes on the endorser blocks that are announced in the epoch.
    pub fn leios_committee(&self) -> &Arc<Vec<LeiosSeat>> {
        &self.pool_distribution.leios_committee
    }

    fn of_ledger(
        ledger: &LedgerState,
        epoch: EpochNo,
        pool_distribution: Arc<PoolDistribution>,
    ) -> Self {
        let slot = ledger.first_slot_of_epoch(epoch.0);
        Self {
            era: ledger
                .has_era()
                .then(|| ledger.era_at_slot_after_tick(slot)),
            extra_entropy: ledger.forecast_extra_entropy_for_epoch(epoch.0),
            protocol_major: ledger.protocol_major_for_slot(slot),
            max_block_body_size: ledger.block_capacity_after_tick(slot).0,
            max_block_header_size: ledger.max_block_header_size_after_tick(slot),
            leios: ledger.leios_header_limits_at(slot),
            endorser_blocks: ledger.endorser_block_limits_at(slot),
            leios_quorum: ledger
                .with_dijkstra_params_at(slot, |p| p.leios_quorum_stake_threshold.clone()),
            pool_distribution,
        }
    }
}

/// The answer to "which view judges this header?".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewLookup {
    Known(Arc<EpochHeaderView>),
    /// The peer's chain is already in a later epoch than the forecast reaches.
    /// Known once our chain, and with it the intersection, enters that epoch.
    BeyondIntersection,
    /// Our chain has no view for the epoch. Known once the table is updated from
    /// a ledger in it.
    NotPublished,
}

/// The views of the epochs of our own chain, from the epoch of the immutable tip
/// to the one after the ledger tip's.
#[derive(Debug, Clone, Default)]
pub struct HeaderViews {
    views: BTreeMap<EpochNo, Arc<EpochHeaderView>>,
    /// The hard forks that come at an epoch, see [`next_fork`].
    triggers: BTreeMap<Era, u64>,
    shelley_transition_epoch: u64,
    /// The eras of our own chain, read from the ledger
    /// ([`LedgerState::eras_of_own_epochs`]): `(first_epoch, era)`, ascending.
    /// [`Self::era_from`] needs the era of the intersection's epoch, and after a restart
    /// there is a view only of the tip's epoch and the next.
    own_eras: Vec<(EpochNo, Era)>,
    /// The epochs `own_eras` answers for: the immutable tip's to the ledger tip's.
    own_epochs: Option<(EpochNo, EpochNo)>,
    /// The ledger tip's epoch and snapshots when the pool distributions were last
    /// built.
    built_from: Option<(EpochNo, SnapshotIdentity)>,
}

/// Which `mark` and `set` a table was built from: their maps are shared, never
/// changed in place, so the same allocation is the same snapshot.
type SnapshotIdentity = [Option<Arc<HashMap<Hash32, Hash28>>>; 2];

fn identity(snapshots: &EpochSnapshots) -> SnapshotIdentity {
    [&snapshots.mark, &snapshots.set].map(|s| s.as_ref().map(|s| Arc::clone(&s.delegations)))
}

fn same_snapshots(a: &SnapshotIdentity, b: &SnapshotIdentity) -> bool {
    // Without a snapshot the distribution is read from the live ledger.
    a.iter().any(Option::is_some)
        && a.iter().zip(b).all(|(a, b)| match (a, b) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        })
}

impl HeaderViews {
    /// Bring the table up to a new ledger tip, after a block or a rollback.
    /// `oldest` is the epoch of the immutable tip, the oldest intersection.
    ///
    /// The views of the tip's epoch and the next are replaced; later ones came
    /// from blocks that are gone and are dropped. Earlier ones stay: they are
    /// fixed by blocks before the tip's epoch, which a rollback to this tip kept.
    pub fn update(&mut self, ledger: &LedgerState, oldest: EpochNo) {
        let tip_epoch = ledger.epoch;
        let next = EpochNo(tip_epoch.0.saturating_add(1));
        let snapshots = identity(&ledger.epochs.snapshots);
        let reuse = self
            .built_from
            .as_ref()
            .is_some_and(|(e, s)| *e == tip_epoch && same_snapshots(s, &snapshots));
        for epoch in [tip_epoch, next] {
            let old = self.views.get(&epoch);
            let distribution = match old {
                Some(v) if reuse => Arc::clone(&v.pool_distribution),
                _ => Arc::new(PoolDistribution::of_ledger(ledger, epoch)),
            };
            let view = EpochHeaderView::of_ledger(ledger, epoch, distribution);
            if old.is_none_or(|old| **old != view) {
                self.views.insert(epoch, Arc::new(view));
            }
        }
        self.views.retain(|e, _| *e >= oldest && *e <= next);
        if self.triggers != ledger.hard_fork_triggers {
            self.triggers.clone_from(&ledger.hard_fork_triggers);
        }
        self.shelley_transition_epoch = ledger.shelley_transition_epoch;
        let own_eras = ledger.eras_of_own_epochs();
        if self.own_eras != own_eras {
            self.own_eras = own_eras;
        }
        self.own_epochs = Some((oldest.min(tip_epoch), tip_epoch));
        self.built_from = Some((tip_epoch, snapshots));
    }

    /// The era our chain had in `epoch`, for an epoch from the immutable tip's to the
    /// ledger tip's (every intersection is in one of them). `None` for any other, and
    /// where the ledger does not name one: the caller then answers as it does without
    /// this record.
    fn own_era(&self, epoch: EpochNo) -> Option<Era> {
        let (oldest, tip) = self.own_epochs?;
        if epoch < oldest || epoch > tip {
            return None;
        }
        self.own_eras
            .iter()
            .rev()
            .find(|(first, _)| *first <= epoch)
            .map(|(_, era)| *era)
    }

    /// The stake distributions of the ledger's snapshots were changed in place:
    /// the next [`Self::update`] reads them again.
    pub fn forget_distributions(&mut self) {
        self.built_from = None;
    }

    /// The era of the slots of `header_epoch`, forecast from an intersection in
    /// `intersection_epoch` that `after_voting` describes. `None` for a ledger
    /// without an era of its own ([`LedgerState::has_era`]). The error is an intersection
    /// whose count is not known and matters.
    ///
    /// The forecast takes ONE step of the hard-fork combinator at most, where a block
    /// takes them all (`oneForecast`, `HardFork/Combinator/Ledger.hs`). It is the step
    /// the ledger takes, [`next_fork`]. That our chain adopted a version for the epoch
    /// after the intersection's is read from its two views; whether it was known at the
    /// intersection depends on the k blocks there.
    ///
    /// An epoch of our chain that has no view any more (after a restart only the tip's
    /// epoch and the next have one) still has its era, from the ledger's record of the eras
    /// of its chain. Without a record, which no ledger of a node lacks, the answer for an
    /// intersection in such an epoch is the era our own chain has in the header's epoch,
    /// with no regard to the k blocks: a fork our chain took counts as known on a chain
    /// that left ours before it could be. That can take a header of the new era that
    /// cardano-node holds to the old one, and it refuses no header of our own chain's era.
    pub fn era_from(
        &self,
        intersection_epoch: EpochNo,
        after_voting: AfterVoting,
        security_param: u64,
        header_epoch: EpochNo,
    ) -> Result<Option<Era>, HeaderTip> {
        let era = |epoch| {
            let view = self.views.get(&epoch).and_then(|v| v.era);
            view.or_else(|| self.own_era(epoch))
        };
        let Some(own) = era(intersection_epoch) else {
            return Ok(era(header_epoch));
        };
        if header_epoch <= intersection_epoch {
            return Ok(Some(own));
        }
        let step = |change| {
            next_fork(own, &self.triggers, self.shelley_transition_epoch, change)
                .filter(|(_, at)| *at <= header_epoch.0)
                .map(|(era, _)| era)
        };
        if let Some(next) = step(None) {
            return Ok(Some(next));
        }
        let after = EpochNo(intersection_epoch.0.saturating_add(1));
        let by_version = era(after)
            .filter(|adopted| *adopted > own)
            .and_then(|_| step(VersionChange::of_the_era_after(own, after)));
        match (by_version, after_voting.uncounted) {
            (None, _) => Ok(Some(own)),
            (next, _) if after_voting.blocks >= security_param => Ok(next),
            (_, Some(tip)) => Err(tip),
            (_, None) => Ok(Some(own)),
        }
    }

    /// The view for a header in `header_epoch` whose predecessor is in
    /// `previous_epoch`, on a chain that leaves ours in `intersection_epoch`.
    /// The caller has checked that the slot is within the forecast range of the
    /// intersection.
    ///
    /// The forecast reaches the epoch after the intersection's. Past that,
    /// Haskell's `TICKF` is the identity (`Conway/Rules/Tickf.hs` L64: `if
    /// curEpochNo /= succ (nesEL nes) then pure nes`), so the header is judged by
    /// the intersection's own epoch. That is followed when the epochs between are
    /// empty. When the peer's chain has headers in them their blocks change the
    /// view, and waiting for our chain to take them cannot refuse a good header.
    /// Either case needs an epoch shorter than the forecast range, which only
    /// private networks have.
    pub fn lookup(
        &self,
        intersection_epoch: EpochNo,
        previous_epoch: EpochNo,
        header_epoch: EpochNo,
    ) -> ViewLookup {
        let epoch = if header_epoch.0 <= intersection_epoch.0.saturating_add(1) {
            header_epoch
        } else if previous_epoch <= intersection_epoch {
            intersection_epoch
        } else {
            return ViewLookup::BeyondIntersection;
        };
        match self.views.get(&epoch) {
            Some(v) => ViewLookup::Known(Arc::clone(v)),
            None => ViewLookup::NotPublished,
        }
    }
}
