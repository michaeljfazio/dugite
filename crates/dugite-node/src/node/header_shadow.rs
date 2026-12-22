//! The full check of every ChainSync header, run beside today's without deciding
//! anything.
//!
//! A peer's session follows the peer's chain with a [`PeerShadow`]: the header
//! state after each of its headers, started from our own chain's where the two
//! meet. Each header goes through [`super::header_check::prepare`]; what is left,
//! the cryptography, goes to one thread through a short queue. A full queue drops
//! the check, so the work can take one core at most and never delays a session.
//!
//! What it finds is compared with the ledger, which validates every block's
//! header again before it applies the block:
//!
//! * a header refused here whose block the ledger applies
//!   (`dugite_header_check_false_refusals_total`): enforcing it would have cut
//!   off an honest peer;
//! * a header accepted here whose block's header the ledger refuses
//!   (`dugite_header_check_missed_total`);
//! * a header state of a peer's chain that is not the ledger's own for the same
//!   block (`dugite_header_check_state_mismatches_total`).
//!
//! All three must stay 0. A header that is refused is still accepted by the
//! session: a peer can send forged headers as before.
//!
//! # What a run has measured
//!
//! Every header handed over is counted in `..received_total` and in exactly one
//! of `..accepted_total`, `..refused_total`, `..repeated_total` (another arrival
//! of a header already judged or in the queue), `..out_of_place_total` and the
//! `..unmeasured_*_total`, the last two when it was not judged. While a check is
//! in the queue it is in none of them.
//!
//! # A peer cannot decide what is known of another's headers
//!
//! A verdict is kept under the header's hash and era tag, so it must depend on
//! nothing else. The hash names the predecessor, and through it the whole chain
//! before: judged after that predecessor, a header is judged by the one state it
//! can have. Sent after anything else, it is out of place, and what is wrong is
//! the sending: no verdict is kept.
//!
//! A verdict is held by the sessions that sent the header, each up to [`HELD`] of
//! them, and forgotten with the last. No session can push out another's.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(test)]
use std::sync::mpsc::Receiver;
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, OnceLock};

use arc_swap::ArcSwapOption;
use tracing::{debug, warn};

use dugite_consensus::praos::{ConsensusError, OuroborosPraos};
use dugite_consensus::EraHistory;
use dugite_ledger::state::header_state::{
    HeaderClock, HeaderHistory, HeaderMark, HeaderTip, HeaderViews, ViewLookup,
};
use dugite_ledger::LedgerState;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{EpochNo, SlotNo, SystemStart};
use dugite_storage::ChainDB;

use super::header_check::{
    extra_entropy, prepare, slot_view, wrong_era, Arrived, Chain, CryptoCheck, Prepared, Wait,
};
use super::invalid_blocks::InvalidBlocks;
use crate::metrics::NodeMetrics;

/// Checks waiting for the thread.
pub(super) const QUEUE: usize = 256;
/// Headers of one session whose results are kept until our ledger gets to their
/// blocks: more than a peer can be ahead of it on an honest chain (`3k/f` slots).
pub(super) const HELD: usize = 8_192;

/// Headers the ledger refused before a session brought them that are remembered.
/// Each cost its sender a block the ledger had to look at.
const REFUSED_EARLY: usize = 1_024;

/// Counts of blocks after a voting deadline that are kept.
const VOTES: usize = 64;

/// Our own chain, as far as judging a header needs it.
struct OwnChain {
    clock: HeaderClock,
    security_param: u64,
    history: HeaderHistory,
    views: HeaderViews,
}

impl OwnChain {
    /// The era of our own blocks in an epoch. The outer `None`: not known any
    /// more, the inner one: not known yet.
    fn era_of(&self, epoch: EpochNo) -> Option<Option<Era>> {
        match self.views.lookup(epoch, epoch, epoch) {
            ViewLookup::Known(v) => Some(v.era),
            _ => None,
        }
    }

    /// Whether the block of a header with this era tag is on our chain.
    fn applied(&self, id: &HeaderId, slot: SlotNo) -> bool {
        self.history.contains(slot, id.0)
            && self.era_of(self.clock.epoch_of_slot(slot)) == Some(Some(id.1))
    }
}

/// The era tag is not in a header's hash, and with another tag the same header is
/// refused.
type HeaderId = (Hash32, Era);

/// What the ledger did with the block of a header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ledger {
    Applied,
    Refused,
}

/// What is known of one header. Verdict and ledger come in either order.
struct Entry {
    slot: SlotNo,
    /// Neither while the check is in the queue.
    accepted: bool,
    refused: Option<String>,
    ledger: Option<Ledger>,
    /// The verdict was compared with the ledger, and counted.
    confirmed: bool,
    alarmed: bool,
    /// Arrivals of the header that sessions hold.
    holders: usize,
}

impl Entry {
    /// Compare verdict and ledger once both are there. Each result is counted
    /// once a header.
    fn settle(&mut self, id: &HeaderId, metrics: &NodeMetrics) {
        let (agrees, differs) = match self.ledger {
            None => return,
            Some(Ledger::Applied) => (self.accepted, self.refused.is_some()),
            Some(Ledger::Refused) => (self.refused.is_some(), self.accepted),
        };
        if differs {
            if std::mem::replace(&mut self.alarmed, true) {
                return;
            }
            let (slot, hash) = (self.slot.0, id.0.to_hex());
            if self.ledger == Some(Ledger::Applied) {
                count(&metrics.header_check_false_refusals_total, 1);
                let reason = self.refused.as_deref().unwrap_or_default();
                warn!(
                    slot,
                    hash,
                    "Header check (not enforced): refused a header whose block the ledger \
                     applied: {reason}"
                );
            } else {
                count(&metrics.header_check_missed_total, 1);
                warn!(
                    slot,
                    hash, "Header check (not enforced): accepted a header the ledger refuses"
                );
            }
        } else if agrees && !std::mem::replace(&mut self.confirmed, true) {
            count(&metrics.header_check_confirmed_total, 1);
        }
    }
}

type Verdicts = HashMap<HeaderId, Entry>;

/// The headers the ledger refused while no session held them, the oldest first.
#[derive(Default)]
struct RefusedEarly(VecDeque<HeaderId>);

impl RefusedEarly {
    fn add(&mut self, id: HeaderId) {
        if self.0.contains(&id) {
            return;
        }
        if self.0.len() == REFUSED_EARLY {
            self.0.pop_front();
        }
        self.0.push_back(id);
    }
}

struct Job {
    id: HeaderId,
    slot: SlotNo,
    peer: SocketAddr,
    check: Box<CryptoCheck>,
    consensus: Arc<OuroborosPraos>,
}

/// What became of one header that arrived.
enum Outcome {
    /// Counted by the thread, as accepted or refused.
    Queued,
    Refused,
    /// The header is known: judged, or in the queue.
    Repeated,
    /// The header names another predecessor than the one it was sent after.
    OutOfPlace,
    Unmeasured(Unmeasured),
}

enum Unmeasured {
    /// The header state before it is not known.
    NoState,
    /// Our own chain is not far enough to judge it. It is not judged later.
    Wait,
    QueueFull,
    Byron,
    /// From Shelley to Alonzo.
    OlderEra,
    Undecodable,
}

/// What the sessions, the thread and the ledger share.
struct Shared {
    own: ArcSwapOption<OwnChain>,
    verdicts: parking_lot::Mutex<Verdicts>,
    /// Locked after `verdicts`, and only while that is held.
    refused_early: parking_lot::Mutex<RefusedEarly>,
    /// The blocks after the voting deadline up to a block ([`HeaderShadow::count_votes`]).
    votes: parking_lot::Mutex<HashMap<Hash32, u64>>,
    metrics: Arc<NodeMetrics>,
}

pub(crate) struct HeaderShadow {
    shared: Arc<Shared>,
    queue: OnceLock<SyncSender<Job>>,
    /// Marked changed by every [`Self::publish`].
    changed: tokio::sync::watch::Sender<()>,
    slot_times: Option<SlotTimes>,
    invalid_blocks: InvalidBlocks,
    /// `None` in tests that count nothing.
    chain_db: Option<Arc<tokio::sync::RwLock<ChainDB>>>,
}

/// What gives a slot its time.
pub(crate) struct SlotTimes {
    pub era_history: Arc<tokio::sync::RwLock<EraHistory>>,
    pub system_start: SystemStart,
}

fn count(counter: &AtomicU64, by: usize) {
    counter.fetch_add(by as u64, Ordering::Relaxed);
}

impl Shared {
    /// With the blocks our header history has not seen, once they are counted.
    fn with_votes(&self, mut mark: HeaderMark) -> HeaderMark {
        let votes = &mut mark.after_voting;
        if let Some(n) = votes
            .uncounted
            .and_then(|tip| self.votes.lock().get(&tip.hash).copied())
        {
            votes.blocks = votes.blocks.saturating_add(n);
            votes.uncounted = None;
        }
        mark
    }

    /// The entry of a header, held by one arrival more.
    ///
    /// [`HeaderShadow::publish`] stores our chain before it locks the table: a
    /// block it does not find here is on the chain read here.
    fn hold<'a>(&self, verdicts: &'a mut Verdicts, id: HeaderId, slot: SlotNo) -> &'a mut Entry {
        let entry = verdicts.entry(id).or_insert_with(|| Entry {
            slot,
            accepted: false,
            refused: None,
            ledger: if self
                .own
                .load()
                .as_ref()
                .is_some_and(|own| own.applied(&id, slot))
            {
                Some(Ledger::Applied)
            } else {
                self.refused_early
                    .lock()
                    .0
                    .contains(&id)
                    .then_some(Ledger::Refused)
            },
            confirmed: false,
            alarmed: false,
            holders: 0,
        });
        entry.holders += 1;
        entry
    }

    /// Let go of arrivals. An entry that nobody holds is forgotten.
    fn release(&self, ids: impl Iterator<Item = HeaderId>) {
        let mut verdicts = self.verdicts.lock();
        for id in ids {
            let Some(entry) = verdicts.get_mut(&id) else {
                continue;
            };
            entry.holders -= 1;
            if entry.holders == 0 {
                if !entry.confirmed && !entry.alarmed {
                    count(&self.metrics.header_check_unconfirmed_total, 1);
                }
                verdicts.remove(&id);
            }
        }
    }

    /// Run the checks of the queue.
    fn run(&self, jobs: impl Iterator<Item = Job>) {
        for job in jobs {
            let refused = job.check.run(&job.consensus).err();
            let mut verdicts = self.verdicts.lock();
            let entry = verdicts.get_mut(&job.id);
            match refused {
                None => {
                    if let Some(entry) = entry {
                        entry.accepted = true;
                        entry.settle(&job.id, &self.metrics);
                    }
                    count(&self.metrics.header_check_accepted_total, 1);
                }
                Some(e) => {
                    self.refuse(job.peer, job.slot, &job.id, &e, entry);
                    count(&self.metrics.header_check_refused_total, 1);
                }
            }
        }
    }

    /// Keep a refusal. It stays whatever else is found of the header.
    fn refuse(
        &self,
        peer: SocketAddr,
        slot: SlotNo,
        id: &HeaderId,
        reason: &ConsensusError,
        entry: Option<&mut Entry>,
    ) {
        // A peer can send as many of these as it likes.
        debug!(
            %peer,
            slot = slot.0,
            hash = %id.0.to_hex(),
            era = %id.1,
            "Header check (not enforced): would refuse the header: {reason}"
        );
        if let Some(entry) = entry {
            entry.refused.get_or_insert_with(|| reason.to_string());
            entry.settle(id, &self.metrics);
        }
    }
}

impl HeaderShadow {
    pub(crate) fn new(metrics: Arc<NodeMetrics>) -> Self {
        Self {
            shared: Arc::new(Shared {
                own: ArcSwapOption::empty(),
                verdicts: parking_lot::Mutex::default(),
                refused_early: parking_lot::Mutex::default(),
                votes: parking_lot::Mutex::default(),
                metrics,
            }),
            queue: OnceLock::new(),
            changed: tokio::sync::watch::Sender::new(()),
            slot_times: None,
            invalid_blocks: InvalidBlocks::default(),
            chain_db: None,
        }
    }

    /// The store that has the blocks before our header states.
    pub(crate) fn with_chain_db(mut self, db: Arc<tokio::sync::RwLock<ChainDB>>) -> Self {
        self.chain_db = Some(db);
        self
    }

    /// Count the blocks from the voting deadline of `tip`'s epoch up to `tip`, from
    /// the store. False when it cannot tell.
    pub(crate) async fn count_votes(&self, tip: HeaderTip) -> bool {
        let (Some(own), Some(db)) = (self.shared.own.load_full(), &self.chain_db) else {
            return false;
        };
        let deadline = own.clock.voting_deadline(tip.slot);
        let counted = db.read().await.count_blocks_back_from(&tip.hash, deadline);
        let blocks = match counted {
            // The first block of a chain has number 0. A number that may be too low
            // is as good when it is enough.
            Ok(Some(c))
                if c.complete || c.blocks > tip.block_no.0 || c.blocks >= own.security_param =>
            {
                c.blocks
            }
            Ok(_) => return false,
            Err(e) => {
                warn!("Header check: the blocks after the voting deadline are unreadable: {e}");
                return false;
            }
        };
        let mut votes = self.shared.votes.lock();
        // One entry for each state our header history was started from.
        if votes.len() >= VOTES {
            votes.clear();
        }
        votes.insert(tip.hash, blocks);
        true
    }

    /// The blocks chain selection knows to be invalid.
    pub(crate) fn with_invalid_blocks(mut self, blocks: InvalidBlocks) -> Self {
        self.invalid_blocks = blocks;
        self
    }

    pub(crate) fn invalid_blocks(&self) -> InvalidBlocks {
        Arc::clone(&self.invalid_blocks)
    }

    /// Without the times no header is held to our clock: only a node without a
    /// Shelley genesis, and tests.
    pub(crate) fn with_slot_times(mut self, times: Option<SlotTimes>) -> Self {
        self.slot_times = times;
        self
    }

    pub(crate) fn slot_times(&self) -> Option<&SlotTimes> {
        self.slot_times.as_ref()
    }

    /// Our ledger has a new tip, after a block or a rollback. Called with the
    /// ledger locked, before the sessions are told of the tip.
    pub(crate) fn publish(&self, ls: &LedgerState) {
        self.publish_from(ls, false);
    }

    /// The same after `LedgerState::recompute_snapshot_pool_stakes`, which
    /// changes stake distributions in place.
    pub(crate) fn publish_recomputed(&self, ls: &LedgerState) {
        self.publish_from(ls, true);
    }

    fn publish_from(&self, ls: &LedgerState, recomputed: bool) {
        let clock = HeaderClock::of(ls);
        let history = ls.header_history();
        let before = self.shared.own.load_full();
        let mut views = before
            .as_ref()
            .map_or_else(HeaderViews::default, |b| b.views.clone());
        if recomputed {
            views.forget_distributions();
        }
        views.update(
            ls,
            history
                .oldest()
                .map_or(EpochNo(0), |t| clock.epoch_of_slot(t.slot)),
        );
        // The blocks applied since: usually one.
        let known = before.and_then(|b| b.history.current().tip());
        let most = usize::try_from(ls.security_param).unwrap_or(usize::MAX);
        let applied: Vec<HeaderTip> = history.newest_after(known, most).collect();
        let own = Arc::new(OwnChain {
            clock,
            security_param: ls.security_param,
            history,
            views,
        });
        self.shared.own.store(Some(Arc::clone(&own)));
        self.changed.send_replace(());
        let mut verdicts = self.shared.verdicts.lock();
        if verdicts.is_empty() {
            return;
        }
        for tip in applied {
            let Some(Some(era)) = own.era_of(own.clock.epoch_of_slot(tip.slot)) else {
                continue;
            };
            let id = (tip.hash, era);
            if let Some(entry) = verdicts.get_mut(&id) {
                entry.ledger = Some(Ledger::Applied);
                entry.settle(&id, &self.shared.metrics);
            }
        }
    }

    /// The ledger refuses the header of a block, for what the header is.
    pub(crate) fn refused_by_ledger(&self, hash: Hash32, era: Era, why: &ConsensusError) {
        // These are about our clock and our tip.
        if matches!(
            why,
            ConsensusError::FutureBlock { .. } | ConsensusError::OutsideForecast(_)
        ) {
            return;
        }
        let id = (hash, era);
        let mut verdicts = self.shared.verdicts.lock();
        if let Some(entry) = verdicts.get_mut(&id) {
            entry.ledger = Some(Ledger::Refused);
            entry.settle(&id, &self.shared.metrics);
        } else {
            self.shared.refused_early.lock().add(id);
        }
    }

    /// Hand a check to the thread, unless the header is known. One that finds no
    /// room in the queue leaves nothing behind: another arrival can try again.
    fn enqueue(&self, job: Job) -> Outcome {
        let queue = self.queue.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::sync_channel(QUEUE);
            let shared = Arc::clone(&self.shared);
            // Not linked to the node: the check enforces nothing. Without its thread
            // every check counts as dropped.
            let started = std::thread::Builder::new()
                .name("header-check".into())
                .spawn(move || shared.run(rx.into_iter()));
            if let Err(e) = started {
                // Its receiver is gone with it: every check counts as dropped.
                warn!("Header check (not enforced): no thread to run it: {e}");
            }
            tx
        });
        let (id, slot) = (job.id, job.slot);
        // Locked over both, or another session could take a check for queued that
        // is then dropped. Sending does not wait.
        let mut verdicts = self.shared.verdicts.lock();
        if let Some(entry) = verdicts.get_mut(&id) {
            entry.holders += 1;
            return Outcome::Repeated;
        }
        if queue.try_send(job).is_err() {
            return Outcome::Unmeasured(Unmeasured::QueueFull);
        }
        self.shared.hold(&mut verdicts, id, slot);
        Outcome::Queued
    }

    /// Leave the checks in the queue until the test runs them.
    #[cfg(test)]
    pub(super) fn without_thread(&self) -> TestQueue {
        let (tx, jobs) = std::sync::mpsc::sync_channel(QUEUE);
        assert!(self.queue.set(tx).is_ok(), "the thread runs already");
        TestQueue {
            shared: Arc::clone(&self.shared),
            jobs,
        }
    }

    /// Whether a header in `epoch` on our own chain can be judged.
    #[cfg(test)]
    pub(super) fn has_view(&self, epoch: u64) -> bool {
        let own = self.shared.own.load_full();
        own.is_some_and(|own| own.era_of(EpochNo(epoch)).is_some())
    }

    /// Tell the sessions of a change without one.
    #[cfg(test)]
    pub(super) fn touch(&self) {
        self.changed.send_replace(());
    }

    /// The number of headers whose results are kept.
    #[cfg(test)]
    pub(super) fn kept(&self) -> usize {
        self.shared.verdicts.lock().len()
    }
}

#[cfg(test)]
pub(super) struct TestQueue {
    shared: Arc<Shared>,
    jobs: Receiver<Job>,
}

#[cfg(test)]
impl TestQueue {
    /// Run what is in the queue, in the caller's thread.
    pub(super) fn run(&self) {
        self.shared.run(self.jobs.try_iter());
    }
}

/// One session's view of its peer's chain.
pub(crate) struct PeerShadow {
    shadow: Arc<HeaderShadow>,
    consensus: Arc<OuroborosPraos>,
    peer: SocketAddr,
    /// The last point of the peer's chain.
    at: Point,
    /// The header states up to there. `None` when they are not known, or the
    /// header there would have ended the session. They start again from our own
    /// chain once it has that point.
    chain: Option<HeaderHistory>,
    /// The last header whose state is known to be the ledger's.
    compared: Option<HeaderTip>,
    /// The era tag of the peer's headers from this epoch on, while our own chain is
    /// empty and cannot tell.
    assumed: Option<(EpochNo, Era)>,
    mismatch_logged: bool,
    /// The headers whose results this session holds, the oldest first.
    held: VecDeque<HeaderId>,
}

/// Why it is not known where a peer's chain stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unplaced {
    /// Our ledger has shown nothing yet.
    NoOwnChain,
    /// The header state at the peer's last point is not known.
    NoState,
}

/// Where a peer's next header stands, against our own chain as it is now.
pub(crate) struct Standing {
    /// The last block the two chains share. `None` for Origin.
    pub intersection: Option<SlotNo>,
    /// The era the slot is in, or why it is not known yet. The inner `None`: our
    /// own chain is empty.
    pub era: Result<Option<Era>, Wait>,
    /// The two tips. The peer's is the header before this one.
    pub ours: Option<HeaderTip>,
    pub theirs: Option<HeaderTip>,
}

/// A header off the wire.
pub(crate) struct WireHeader<'a> {
    pub tip: HeaderTip,
    /// `None` when it cannot be read.
    pub prev_hash: Option<Hash32>,
    pub wrapped: &'a [u8],
}

/// `[era, #6.24(header)]`: the era, and the length of the header, which is 0 for
/// Byron's other wrapper. `None` when it is not a header's.
pub(crate) fn era_and_size(wrapped: &[u8]) -> Option<(Era, u64)> {
    let mut d = minicbor::Decoder::new(wrapped);
    d.array().ok()?;
    let era = match d.u64().ok()? {
        0 => return Some((Era::Byron, 0)),
        1 => Era::Shelley,
        2 => Era::Allegra,
        3 => Era::Mary,
        4 => Era::Alonzo,
        5 => Era::Babbage,
        6 => Era::Conway,
        7 => Era::Dijkstra,
        _ => return None,
    };
    d.tag().ok()?;
    Some((era, d.bytes().ok()?.len() as u64))
}

impl PeerShadow {
    pub(crate) fn new(
        shadow: Arc<HeaderShadow>,
        consensus: &OuroborosPraos,
        peer: SocketAddr,
    ) -> Self {
        // Its refusals decide nothing, and a peer can cause as many as it likes.
        let mut consensus = consensus.clone();
        consensus.log_refusals_at_debug();
        Self {
            shadow,
            consensus: Arc::new(consensus),
            peer,
            at: Point::Origin,
            chain: None,
            compared: None,
            assumed: None,
            mismatch_logged: false,
            held: VecDeque::new(),
        }
    }

    /// The peer's chain is now at `point`: the intersection, or the target of a
    /// rollback.
    pub(crate) fn anchor(&mut self, point: &Point) {
        self.at = point.clone();
        if self.chain.as_mut().is_some_and(|c| c.rewind(point)) {
            let tip = self.chain.as_ref().and_then(|c| c.current().tip());
            if self.compared.map(|t| t.slot) > tip.map(|t| t.slot) {
                self.compared = tip;
            }
            return;
        }
        self.chain = None;
        if let Some(own) = self.shadow.shared.own.load_full() {
            self.start_again(&own);
        }
    }

    /// The last point of the peer's chain.
    pub(crate) fn at(&self) -> &Point {
        &self.at
    }

    /// The oldest header a rollback to `point` takes away. `None` also when the
    /// header states are not known.
    pub(crate) fn oldest_rewound(&self, point: &Point) -> Option<HeaderTip> {
        self.chain.as_ref()?.first_after(point)
    }

    /// Follow the peer from our own state at the last point, when we have it.
    fn start_again(&mut self, own: &OwnChain) {
        let mut chain = own.history.clone();
        if chain.rewind(&self.at) {
            self.compared = chain.current().tip();
            self.assumed = None;
            self.chain = Some(chain);
        }
    }

    /// Changes of our own chain, as far as [`Self::standing`] shows it.
    pub(crate) fn changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.shadow.changed.subscribe()
    }

    pub(crate) fn shadow(&self) -> &HeaderShadow {
        &self.shadow
    }

    /// Our own chain as it is now, and where the peer's leaves it
    /// (`intersectsWithCurrentChain`).
    fn meet(&mut self) -> Result<(Arc<OwnChain>, HeaderMark), Unplaced> {
        let own = self
            .shadow
            .shared
            .own
            .load_full()
            .ok_or(Unplaced::NoOwnChain)?;
        self.check_assumed(&own);
        if self.chain.is_none() {
            self.start_again(&own);
        }
        let intersection = self
            .chain
            .as_ref()
            .and_then(|c| c.intersection(&own.history))
            .ok_or(Unplaced::NoState)?;
        self.compare(&own, intersection);
        let intersection = self.shadow.shared.with_votes(intersection);
        Ok((own, intersection))
    }

    /// Where a next header at `slot` would stand.
    pub(crate) fn standing(&mut self, slot: SlotNo) -> Result<Standing, Unplaced> {
        let (own, intersection) = self.meet()?;
        let parent = self.chain.as_ref().ok_or(Unplaced::NoState)?.current();
        let from = Chain {
            intersection,
            parent,
        };
        Ok(Standing {
            intersection: intersection.tip.map(|t| t.slot),
            era: slot_view(&own.clock, &own.views, own.security_param, &from, slot)
                .map(|(_, era)| era),
            ours: own.history.current().tip(),
            theirs: parent.tip(),
        })
    }

    /// The peer's next header.
    pub(crate) fn roll_forward(&mut self, arrived: &WireHeader<'_>) {
        let outcome = self.judge(arrived);
        self.at = Point::Specific(arrived.tip.slot, arrived.tip.hash);
        use Unmeasured::*;
        // A chain is followed past a header that is right as far as we can tell.
        let followed = match &outcome {
            Outcome::Queued | Outcome::Repeated => true,
            Outcome::Refused | Outcome::OutOfPlace => false,
            Outcome::Unmeasured(why) => match why {
                QueueFull | Byron | OlderEra => true,
                NoState | Wait | Undecodable => false,
            },
        };
        if !followed {
            self.chain = None;
        }
        let m = &self.shadow.shared.metrics;
        count(&m.header_check_received_total, 1);
        let counter = match outcome {
            Outcome::Queued => return,
            Outcome::Refused => &m.header_check_refused_total,
            Outcome::Repeated => &m.header_check_repeated_total,
            Outcome::OutOfPlace => &m.header_check_out_of_place_total,
            Outcome::Unmeasured(why) => match why {
                NoState => &m.header_check_unmeasured_no_state_total,
                Wait => &m.header_check_unmeasured_wait_total,
                QueueFull => &m.header_check_unmeasured_queue_full_total,
                Byron => &m.header_check_unmeasured_byron_total,
                OlderEra => &m.header_check_unmeasured_older_era_total,
                Undecodable => &m.header_check_unmeasured_undecodable_total,
            },
        };
        count(counter, 1);
    }

    fn judge(&mut self, arrived: &WireHeader<'_>) -> Outcome {
        use Outcome::Unmeasured as Not;
        let Ok((own, intersection)) = self.meet() else {
            return Not(Unmeasured::NoState);
        };

        let Some((era, size)) = era_and_size(arrived.wrapped) else {
            return Not(Unmeasured::Undecodable);
        };
        let header = if era == Era::Byron {
            None
        } else {
            match dugite_serialization::decode_wire_wrapped_block_header(arrived.wrapped) {
                Ok(header) => Some(header),
                Err(_) => return Not(Unmeasured::Undecodable),
            }
        };
        let (id, slot, prev_hash) = match &header {
            Some(h) => ((h.header_hash, era), h.slot, Some(h.prev_hash)),
            None => ((arrived.tip.hash, era), arrived.tip.slot, arrived.prev_hash),
        };
        let Some(prev_hash) = prev_hash else {
            return Not(Unmeasured::Undecodable);
        };

        let Some(chain) = &mut self.chain else {
            return Not(Unmeasured::NoState);
        };
        if let Some(oldest) = own.history.oldest() {
            chain.trim_before(oldest.slot);
        }
        let parent = chain.current();
        let in_place = match parent.tip() {
            Some(tip) => prev_hash == tip.hash,
            // Byron's first header names the genesis.
            None => header.is_none() || prev_hash == Hash32::ZERO,
        };
        if !in_place {
            return Outcome::OutOfPlace;
        }
        let from = Chain {
            intersection,
            parent,
        };
        let due = match slot_view(&own.clock, &own.views, own.security_param, &from, slot) {
            Ok((_, due)) => due,
            Err(why) => return self.wait(slot, why),
        };
        if due.is_none() {
            let epoch = own.clock.epoch_of_slot(slot);
            if self.assumed.get_or_insert((epoch, era)).1 != era {
                self.assumed = None;
                return Not(Unmeasured::NoState);
            }
        }

        let Some(header) = header else {
            if let Some(due) = due.filter(|due| *due != Era::Byron) {
                return self.refuse(slot, id, &wrong_era(slot, due, Era::Byron));
            }
            chain.follow_byron(&own.clock, arrived.tip);
            return Not(Unmeasured::Byron);
        };
        let prepared = prepare(
            &own.clock,
            &own.views,
            own.security_param,
            &self.consensus,
            &from,
            &Arrived {
                header: &header,
                era,
                size,
            },
        );
        let entropy = extra_entropy(&own.clock, &own.views, intersection, parent.mark(), slot);
        let outcome = match prepared {
            Prepared::Wait(why) => return self.wait(slot, why),
            Prepared::Bad(e) => return self.refuse(slot, id, &e),
            Prepared::OlderEra => Not(Unmeasured::OlderEra),
            Prepared::Check(check) => self.shadow.enqueue(Job {
                id,
                slot,
                peer: self.peer,
                check,
                consensus: Arc::clone(&self.consensus),
            }),
        };
        chain.follow(&own.clock, era, entropy, &header);
        if matches!(outcome, Outcome::Queued | Outcome::Repeated) {
            self.hold(id);
        }
        outcome
    }

    fn wait(&self, slot: SlotNo, why: Wait) -> Outcome {
        debug!(
            peer = %self.peer,
            slot = slot.0,
            ?why,
            "Header check (not enforced): would wait for our own chain"
        );
        Outcome::Unmeasured(Unmeasured::Wait)
    }

    fn refuse(&mut self, slot: SlotNo, id: HeaderId, reason: &ConsensusError) -> Outcome {
        let shared = &self.shadow.shared;
        {
            let mut verdicts = shared.verdicts.lock();
            let entry = shared.hold(&mut verdicts, id, slot);
            shared.refuse(self.peer, slot, &id, reason, Some(entry));
        }
        self.hold(id);
        Outcome::Refused
    }

    /// Remember that this session holds the header's entry, and let go of its
    /// oldest one when it holds too many.
    fn hold(&mut self, id: HeaderId) {
        self.held.push_back(id);
        if self.held.len() > HELD {
            self.shadow
                .shared
                .release(self.held.pop_front().into_iter());
        }
    }

    /// With a chain of our own, the era the peer's headers were tagged with before
    /// can be checked. With another one their states are not those of our blocks.
    fn check_assumed(&mut self, own: &OwnChain) {
        let Some((epoch, era)) = self.assumed else {
            return;
        };
        match own.era_of(epoch) {
            Some(None) => {}
            Some(Some(due)) if due == era => self.assumed = None,
            _ => {
                self.assumed = None;
                self.chain = None;
            }
        }
    }

    /// Our ledger has applied the peer's blocks up to the intersection: compare
    /// the states after them with the ledger's.
    fn compare(&mut self, own: &OwnChain, intersection: HeaderMark) {
        let (Some(chain), tip) = (&self.chain, intersection.tip) else {
            return;
        };
        let known = std::mem::replace(&mut self.compared, tip);
        // Our own chain can have gone back: those are compared already.
        let Some(last) = tip.filter(|t| {
            known.is_none_or(|k| k.slot < t.slot || (k.slot == t.slot && k.hash != t.hash))
        }) else {
            return;
        };
        let m = &self.shadow.shared.metrics;
        match chain.compare(&own.history, tip, known) {
            Ok(n) => {
                count(&m.header_check_states_compared_total, n);
                // Our history no longer has them.
                let new = known.map_or(last.block_no.0.saturating_add(1), |k| {
                    last.block_no.0.saturating_sub(k.block_no.0)
                });
                let left = usize::try_from(new).unwrap_or(usize::MAX).saturating_sub(n);
                count(&m.header_check_states_skipped_total, left);
            }
            Err(at) => {
                count(&m.header_check_state_mismatches_total, 1);
                if !std::mem::replace(&mut self.mismatch_logged, true) {
                    warn!(
                        peer = %self.peer,
                        slot = at.slot.0,
                        hash = %at.hash.to_hex(),
                        "Header check (not enforced): the header state of the peer's \
                         chain is not the ledger's own"
                    );
                }
            }
        }
    }
}

impl Drop for PeerShadow {
    fn drop(&mut self) {
        self.shadow.shared.release(self.held.drain(..));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two sessions can judge one header from different points of our chain, so an
    /// accepted header can be refused as well. The refusal is an alarm when the
    /// ledger applies the block, and the acceptance one when it refuses it: one
    /// alarm a header, whichever comes first.
    #[test]
    fn a_header_both_accepted_and_refused_is_one_alarm() {
        let peer = "127.0.0.1:1".parse().unwrap();
        let slot = SlotNo(7);
        for ledger in [Ledger::Applied, Ledger::Refused] {
            for order in [
                [0, 1, 2],
                [0, 2, 1],
                [1, 0, 2],
                [1, 2, 0],
                [2, 0, 1],
                [2, 1, 0],
            ] {
                let metrics = Arc::new(NodeMetrics::new());
                let shadow = HeaderShadow::new(metrics.clone());
                let id = (Hash32::from_bytes([9; 32]), Era::Conway);
                let mut verdicts = shadow.shared.verdicts.lock();
                let entry = shadow.shared.hold(&mut verdicts, id, slot);
                for step in order {
                    match step {
                        0 => {
                            entry.accepted = true;
                            entry.settle(&id, &metrics);
                        }
                        1 => shadow.shared.refuse(
                            peer,
                            slot,
                            &id,
                            &ConsensusError::InvalidKesSignature,
                            Some(&mut *entry),
                        ),
                        _ => {
                            entry.ledger = Some(ledger);
                            entry.settle(&id, &metrics);
                        }
                    }
                }
                let alarms = (
                    metrics
                        .header_check_false_refusals_total
                        .load(Ordering::Relaxed),
                    metrics.header_check_missed_total.load(Ordering::Relaxed),
                );
                let expected = if ledger == Ledger::Applied {
                    (1, 0)
                } else {
                    (0, 1)
                };
                assert_eq!(alarms, expected, "{ledger:?} {order:?}");
            }
        }
    }

    #[test]
    fn only_the_newest_early_refusals_are_remembered() {
        let id = |n: usize| {
            let mut hash = [0; 32];
            hash[..8].copy_from_slice(&(n as u64).to_be_bytes());
            (Hash32::from_bytes(hash), Era::Conway)
        };
        let mut early = RefusedEarly::default();
        for n in 0..=REFUSED_EARLY {
            early.add(id(n));
            early.add(id(n));
        }
        assert_eq!(early.0.len(), REFUSED_EARLY);
        assert!(!early.0.contains(&id(0)));
        assert!(early.0.contains(&id(1)) && early.0.contains(&id(REFUSED_EARLY)));
    }
}
