//! The full check of every ChainSync header: `checkValid` (ouroboros-consensus 5.5.0.0
//! `MiniProtocol/ChainSync/Client.hs` L1900-1970). A header that is refused, or cannot be
//! judged, ends the session before it becomes part of the peer's chain. Byron's headers
//! and those from Shelley to Alonzo go on without their signatures being verified.
//!
//! A peer's session follows the peer's chain with a [`PeerShadow`]: the header
//! state after each of its headers, started from our own chain's where the two
//! meet. Each header goes through [`super::header_check::prepare`]; what is left,
//! the cryptography, runs on the blocking pool, at most [`checks_at_once`] at a
//! time. The session waits for it, so no header goes unjudged for lack of room and
//! a peer has one check at a time.
//!
//! What it finds is compared with the ledger, which validates every block's
//! header again before it applies the block:
//!
//! * a header refused here whose block the ledger applies
//!   (`dugite_header_check_false_refusals_total`): it cost us an honest
//!   peer;
//! * a header accepted here whose block's header the ledger refuses
//!   (`dugite_header_check_missed_total`);
//! * a header state of a peer's chain that is not the ledger's own for the same
//!   block (`dugite_header_check_state_mismatches_total`).
//!
//! All three must stay 0. How many headers went on to be followed and fetched, and
//! what the check had found of each, is counted in
//! `dugite_chainsync_headers_followed_total`, by [`Finding`].
//!
//! # What a run has measured
//!
//! Every header handed over is counted in `..received_total` and in exactly one
//! of `..accepted_total`, `..refused_total`, `..repeated_total` (another arrival
//! of a header already accepted, accepted again), `..out_of_place_total` and the
//! `..unmeasured_*_total`, the last two when it was not judged. One whose check has
//! not ended is in none of them.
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
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use arc_swap::ArcSwapOption;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use dugite_consensus::praos::{ConsensusError, OuroborosPraos};
use dugite_consensus::EraHistory;
use dugite_crypto::leios::{verify_certificate, Seat};
use dugite_ledger::state::header_state::{
    HeaderClock, HeaderHistory, HeaderMark, HeaderTip, HeaderViews, ViewLookup,
};
use dugite_ledger::state::LeiosSeat;
use dugite_ledger::LedgerState;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::leios::EndorserBlockLimits;
use dugite_primitives::time::{EpochNo, SlotNo, SystemStart};
use dugite_primitives::transaction::Rational;
use dugite_storage::SharedChainDb;

use super::header_check::{
    extra_entropy, prepare, prepare_announcement, slot_view, wrong_era, AnnouncementCheck, Arrived,
    Chain, CryptoCheck, KnownProofs, Prepared, Wait,
};
use super::header_refusal::{class_of, Blame, Refusal, RefusedPeers};
use super::header_wait::OWN_CHAIN_STALL;
use super::invalid_blocks::InvalidBlocks;
use super::leios::Judge;
use super::stalled_sessions::StalledSessions;
use super::wire_header::WireHeader;
use crate::metrics::NodeMetrics;

/// Header checks that run at once: half the cores, so that block apply and the
/// network have the others.
fn checks_at_once() -> usize {
    std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1))
}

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
                    hash, "Refused a header whose block the ledger applied: {reason}"
                );
            } else {
                count(&metrics.header_check_missed_total, 1);
                warn!(slot, hash, "Accepted a header the ledger refuses");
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

/// What became of one header that arrived.
enum Outcome {
    /// Right as far as [`prepare`] can tell.
    Check(HeaderId, SlotNo, Box<CryptoCheck>),
    Accepted,
    Refused(ConsensusError),
    /// Accepted, as before.
    Repeated,
    LeftOut(LeftOut),
    Unfinished(Unfinished),
}

/// Why a header was not judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeftOut {
    /// The header names another predecessor than the one it was sent after.
    OutOfPlace,
    /// The header state before it is not known.
    NoState,
    /// Our own chain is not far enough to judge it. It is not judged later.
    Wait,
    Byron,
    /// From Shelley to Alonzo.
    OlderEra,
}

/// What the check found of a header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Finding {
    Passed,
    Refused,
    LeftOut(LeftOut),
}

impl Finding {
    /// Each of them with its `check` in the metrics.
    pub(crate) const ALL: [(Self, &'static str); 7] = [
        (Self::Passed, "passed"),
        (Self::Refused, "refused"),
        (Self::LeftOut(LeftOut::OutOfPlace), "out_of_place"),
        (Self::LeftOut(LeftOut::NoState), "no_state"),
        (Self::LeftOut(LeftOut::Wait), "wait"),
        (Self::LeftOut(LeftOut::Byron), "byron"),
        (Self::LeftOut(LeftOut::OlderEra), "older_era"),
    ];
}

/// The verdict on a header that arrived.
#[derive(Debug)]
#[must_use]
pub(crate) enum Verdict {
    Passed,
    Refused(Refusal),
    LeftOut(LeftOut),
}

impl Verdict {
    pub(crate) fn finding(&self) -> Finding {
        match self {
            Self::Passed => Finding::Passed,
            Self::Refused(_) => Finding::Refused,
            Self::LeftOut(why) => Finding::LeftOut(*why),
        }
    }
}

/// Why nobody knows what is to be found of a header. It ends the session that
/// brought it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub(crate) enum Unfinished {
    /// The check panicked: nobody knows whether the header is right.
    Failed,
    /// The checks that ran made no room for this one in [`OWN_CHAIN_STALL`].
    Stalled,
    Cancelled,
    Closed,
}

/// What the sessions, their checks and the ledger share.
struct Shared {
    own: ArcSwapOption<OwnChain>,
    /// What [`HeaderShadow::hold`] keeps for the next `own`.
    held: parking_lot::Mutex<Option<HeaderViews>>,
    verdicts: parking_lot::Mutex<Verdicts>,
    /// Locked after `verdicts`, and only while that is held.
    refused_early: parking_lot::Mutex<RefusedEarly>,
    /// The headers a session refused, which has ended since. Locked as the one above.
    refused_lately: parking_lot::Mutex<RefusedEarly>,
    /// The blocks after the voting deadline up to a block ([`HeaderShadow::count_votes`]).
    votes: parking_lot::Mutex<HashMap<Hash32, u64>>,
    proofs: KnownProofs,
    suspicion: parking_lot::Mutex<Suspicion>,
    metrics: Arc<NodeMetrics>,
}

/// What the operator does about a wrong ledger state.
const MAKE_THE_STATE_AGAIN: &str = "stop the node, and import the ledger state again \
    (`mithril-import`), or move `utxo-store` and every `ledger-snapshot*` out of the database \
    directory, so that the state is made again from the stored blocks";

/// Whether the state we judge headers by may be wrong.
#[derive(Default)]
struct Suspicion {
    /// The last block whose header the ledger found right. Once it is applied, it speaks
    /// for our state.
    judged: Option<Hash32>,
    refused: RefusedPeers,
    stalled: StalledSessions,
}

/// The verdict on the header of an announcement.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub(crate) enum Announcement {
    Right,
    /// The peer is at fault.
    Wrong(String),
    /// Nothing is known to be wrong with it, but we cannot use it: our chain is not far enough,
    /// or knows a later operational certificate of the issuer.
    NotJudged,
}

pub(crate) struct HeaderShadow {
    shared: Arc<Shared>,
    /// One for each check that runs. A check holds it, never a wait.
    permits: Arc<Semaphore>,
    /// Marked changed by every [`Self::publish`].
    changed: tokio::sync::watch::Sender<()>,
    slot_times: Option<SlotTimes>,
    invalid_blocks: InvalidBlocks,
    /// `None` in tests that count nothing.
    chain_db: Option<Arc<SharedChainDb>>,
    #[cfg(test)]
    unsigned: bool,
}

/// What gives a slot its time.
pub(crate) struct SlotTimes {
    pub era_history: Arc<tokio::sync::RwLock<EraHistory>>,
    pub system_start: SystemStart,
}

/// Bring the views up to `ls`, whose header states are `history`.
fn update_views(
    views: &mut HeaderViews,
    ls: &LedgerState,
    clock: &HeaderClock,
    history: &HeaderHistory,
) {
    let oldest = history.oldest();
    let oldest = oldest.map_or(EpochNo(0), |tip| clock.epoch_of_slot(tip.slot));
    views.update(ls, oldest);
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

    /// Keep the verdict on one arrival of a header, which holds the entry.
    fn record(
        &self,
        peer: SocketAddr,
        slot: SlotNo,
        id: HeaderId,
        verdict: Result<(), ConsensusError>,
    ) -> Outcome {
        let mut verdicts = self.verdicts.lock();
        let entry = self.hold(&mut verdicts, id, slot);
        match verdict {
            Ok(()) => {
                let again = std::mem::replace(&mut entry.accepted, true);
                entry.settle(&id, &self.metrics);
                if again {
                    Outcome::Repeated
                } else {
                    Outcome::Accepted
                }
            }
            Err(e) => {
                self.refuse(peer, slot, &id, &e, entry);
                Outcome::Refused(e)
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
        entry: &mut Entry,
    ) {
        // A peer can send as many of these as it likes.
        debug!(
            %peer,
            slot = slot.0,
            hash = %id.0.to_hex(),
            era = %id.1,
            "Header check: refused the header: {reason}"
        );
        self.refused_lately.lock().add(*id);
        entry.refused.get_or_insert_with(|| reason.to_string());
        entry.settle(id, &self.metrics);
    }
}

/// Who votes on the endorser blocks that are announced in an epoch, and when it is decided.
#[derive(Clone)]
pub(crate) struct Committee {
    pub(crate) limits: EndorserBlockLimits,
    pub(crate) seats: Arc<Vec<LeiosSeat>>,
    /// `quorumStakeThreshold`: the share of the active stake that certifies.
    pub(crate) quorum: Rational,
}

impl HeaderShadow {
    pub(crate) fn new(metrics: Arc<NodeMetrics>) -> Self {
        Self {
            shared: Arc::new(Shared {
                own: ArcSwapOption::empty(),
                held: parking_lot::Mutex::default(),
                verdicts: parking_lot::Mutex::default(),
                refused_early: parking_lot::Mutex::default(),
                refused_lately: parking_lot::Mutex::default(),
                votes: parking_lot::Mutex::default(),
                proofs: KnownProofs::default(),
                suspicion: parking_lot::Mutex::default(),
                metrics,
            }),
            permits: Arc::new(Semaphore::new(checks_at_once())),
            changed: tokio::sync::watch::Sender::new(()),
            slot_times: None,
            invalid_blocks: InvalidBlocks::default(),
            chain_db: None,
            #[cfg(test)]
            unsigned: false,
        }
    }

    /// For tests of what comes before and after the check, with headers that nobody
    /// signed: one that has its place on the peer's chain passes.
    #[cfg(test)]
    pub(crate) fn without_signatures(mut self) -> Self {
        self.unsigned = true;
        self
    }

    /// Our own chain is now these blocks, the oldest first, for a test without a ledger
    /// that has applied them. The first is the oldest whose state is known.
    #[cfg(test)]
    pub(crate) fn show_chain(&self, blocks: &[HeaderTip]) {
        let own = self.shared.own.load_full().expect("a published ledger");
        let genesis = LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        let mut history = genesis.header_history();
        for block in blocks {
            history.follow_byron(&own.clock, *block);
        }
        // Up to k blocks from genesis, and genesis itself.
        if let Some(first) = blocks.first().filter(|first| first.block_no.0 > 1) {
            history.trim_before(first.slot);
        }
        self.shared.own.store(Some(Arc::new(OwnChain {
            clock: own.clock,
            security_param: own.security_param,
            history,
            views: own.views.clone(),
        })));
        self.changed.send_replace(());
    }

    /// Whether the header states of our own chain go back from its tip.
    #[cfg(test)]
    pub(crate) fn has_history(&self) -> bool {
        let own = self.shared.own.load_full();
        own.is_some_and(|own| !own.history.is_empty())
    }

    /// The store that has the blocks before our header states.
    pub(crate) fn with_chain_db(mut self, db: Arc<SharedChainDb>) -> Self {
        self.chain_db = Some(db);
        self
    }

    /// Count the blocks from the voting deadline of `tip`'s epoch up to `tip`, from
    /// the store. False when it cannot tell.
    pub(crate) async fn count_votes(&self, tip: HeaderTip) -> bool {
        let (Some(own), Some(db)) = (self.shared.own.load_full(), &self.chain_db) else {
            return false;
        };
        let from = own.clock.votes_count_from(tip.slot);
        // Off the async threads: the immutable part is read from disk. What is before a
        // block never changes, so nothing here depends on when this runs.
        let db = Arc::clone(db);
        let count = move || db.blocking_read().count_blocks_back_from(&tip.hash, from);
        let counted = match tokio::task::spawn_blocking(count).await {
            Ok(counted) => counted,
            Err(e) => {
                error!("Header check: counting the blocks after the voting deadline failed: {e}");
                return false;
            }
        };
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

    /// The same for a tip that may not stay: a fork switch is on its way, and the sessions are
    /// told nothing until it has settled. The views of the epochs it passes are kept for then,
    /// because only a ledger in an epoch can give them. The sessions that wait are woken, and
    /// see that the node is at work and does not stand still.
    pub(crate) fn hold(&self, ls: &LedgerState) {
        {
            let mut held = self.shared.held.lock();
            let views = held.get_or_insert_with(|| self.known_views());
            update_views(views, ls, &HeaderClock::of(ls), &ls.header_history());
        }
        self.changed.send_replace(());
    }

    fn known_views(&self) -> HeaderViews {
        let own = self.shared.own.load();
        own.as_ref()
            .map_or_else(HeaderViews::default, |own| own.views.clone())
    }

    /// Our own history started again, and is short of states it had when the ledger was
    /// last published. A rollback to an older ledger snapshot starts it again too, but
    /// further back.
    fn count_lost_states(&self, before: &HeaderHistory, now: &HeaderHistory, k: u64) {
        let oldest = |h: &HeaderHistory| h.oldest().map(|t| t.slot);
        if now.restarts() == before.restarts()
            || now.len() as u64 >= k
            || oldest(now) <= oldest(before)
        {
            return;
        }
        let total = &self.shared.metrics.header_history_lost_total;
        // Once: the count tells of the others.
        if total.fetch_add(1, Ordering::Relaxed) == 0 {
            warn!(
                states = now.len() + 1,
                before = before.len() + 1,
                tip = %now.current().point(),
                "Header states of our own last k blocks are lost: they did not lead to the \
                 ledger's state. Headers of a chain that leaves ours before the oldest one \
                 left cannot be checked until k more blocks are applied"
            );
        }
    }

    /// The ledger, at the parent of this block, found its header right.
    pub(crate) fn passed_by_ledger(&self, hash: Hash32) {
        self.shared.suspicion.lock().judged = Some(hash);
    }

    /// Count and report a refused header, and find who answers for it.
    fn refused(
        &self,
        peer: SocketAddr,
        era: Era,
        tip: HeaderTip,
        error: ConsensusError,
    ) -> Refusal {
        let (reason, blame) = class_of(&error);
        self.shared.metrics.record_header_refused(reason);
        let blames = blame != Blame::Nobody;
        let suspect = if blames {
            let now = tokio::time::Instant::now();
            let by_our_state = blame == Blame::PeerByOurState;
            let mut suspicion = self.shared.suspicion.lock();
            suspicion.refused.add(peer, by_our_state, now)
        } else {
            None
        };
        warn!(
            %peer,
            slot = tip.slot.0,
            hash = %tip.hash.to_hex(),
            %era,
            held_against_peer = blames,
            "ChainSync: refused a header: {error}"
        );
        if let Some(addresses) = suspect {
            error!(
                addresses,
                "This node's own ledger state may be wrong: by it, headers from several peers \
                 were refused, and no block of another pool has been applied since. Those \
                 peers are disconnected. If this goes on, the node cannot follow the chain: \
                 {MAKE_THE_STATE_AGAIN}"
            );
        }
        Refusal { error, blames }
    }

    /// Tell the operator when for minutes nothing of a peer was applied and every peer that
    /// sent headers was refused ([`RefusedPeers::nobody_left`]). `sessions` are the peers
    /// we follow now.
    pub(crate) fn tell_if_every_peer_is_refused<'a>(
        &self,
        sessions: impl Iterator<Item = &'a SocketAddr>,
        now: tokio::time::Instant,
    ) {
        let left = self
            .shared
            .suspicion
            .lock()
            .refused
            .nobody_left(sessions, now);
        if let Some((peers, time)) = left {
            error!(
                peers,
                minutes = time.as_secs() / 60,
                "Every peer that sent headers was refused, and no block of a peer has been \
                 applied in that time: this node follows nobody. Either the peers or this \
                 node's own state are wrong. Check that the peers are of this network and \
                 that you trust them, and add others. If they are right, this node's own \
                 ledger state is wrong: {MAKE_THE_STATE_AGAIN}"
            );
        }
    }

    /// The session with `peer` ended because our own state could not judge its header.
    pub(crate) fn stalled(&self, peer: SocketAddr, now: tokio::time::Instant) {
        self.shared.suspicion.lock().stalled.ended(peer, now);
    }

    /// Tell the operator when our own state ends the sessions and nothing moves
    /// ([`StalledSessions::look`]). `sessions` are the peers we follow now.
    pub(crate) fn tell_if_our_state_ends_every_session<'a>(
        &self,
        sessions: impl Iterator<Item = &'a SocketAddr>,
        now: tokio::time::Instant,
    ) {
        let stalled = self.shared.suspicion.lock().stalled.look(sessions, now);
        if let Some((ended, peers, time)) = stalled {
            let own = self.shared.own.load_full();
            let tip = own.map_or(Point::Origin, |own| own.history.current().point());
            error!(
                sessions = ended,
                peers,
                minutes = time.as_secs() / 60,
                ledger_tip = %tip,
                "This node cannot judge the headers of its peers, and its ledger has applied no \
                 block in that time: the node stands still by its own state, and no peer is at \
                 fault. The warnings before this name what each header waited for. Restart the \
                 node; if this comes again, {MAKE_THE_STATE_AGAIN}"
            );
        }
    }

    fn publish_from(&self, ls: &LedgerState, recomputed: bool) {
        let clock = HeaderClock::of(ls);
        let history = ls.header_history();
        let before = self.shared.own.load_full();
        if let Some(before) = &before {
            self.count_lost_states(&before.history, &history, ls.security_param);
        }
        let held = self.shared.held.lock().take();
        let mut views = held.unwrap_or_else(|| self.known_views());
        if recomputed {
            views.forget_distributions();
        }
        update_views(&mut views, ls, &clock, &history);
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
        {
            let mut suspicion = self.shared.suspicion.lock();
            if suspicion
                .judged
                .is_some_and(|hash| applied.iter().any(|tip| tip.hash == hash))
            {
                suspicion.judged = None;
                suspicion.refused.block_applied();
            }
            if !applied.is_empty() {
                suspicion.stalled.block_applied();
            }
        }
        self.changed.send_replace(());
        let mut verdicts = self.shared.verdicts.lock();
        let mut refused_lately = self.shared.refused_lately.lock();
        if verdicts.is_empty() && refused_lately.0.is_empty() {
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
            } else if refused_lately.0.contains(&id) {
                count(&self.shared.metrics.header_check_false_refusals_total, 1);
                warn!(
                    slot = tip.slot.0,
                    hash = %tip.hash.to_hex(),
                    "Refused a header whose block the ledger has now applied. Its session has \
                     ended"
                );
            }
            refused_lately.0.retain(|refused| *refused != id);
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

    /// Marked changed whenever our own chain has.
    pub(crate) fn changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.changed.subscribe()
    }

    /// The slot of the oldest state of our header history: that of our last final block, or a
    /// later one when the history began after it. `None` on a chain that is still short enough
    /// to go back to the genesis.
    pub(crate) fn oldest_slot(&self) -> Option<SlotNo> {
        let own = self.shared.own.load();
        Some(own.as_ref()?.history.oldest()?.slot)
    }

    /// What an endorser block announced at `slot` is held to, by a forecast from the oldest state
    /// of our header history. `None` past its range and before Dijkstra.
    pub(crate) fn endorser_block_limits(&self, slot: SlotNo) -> Option<EndorserBlockLimits> {
        let own = self.shared.own.load();
        let own = own.as_ref()?;
        let oldest = own.history.oldest().map(|oldest| oldest.slot);
        if slot.0 >= own.clock.forecast_end(oldest, slot) {
            return None;
        }
        self.own_endorser_block_limits(slot)
    }

    /// What an endorser block announced at `slot` is held to, and who votes on it. `None` as
    /// [`Self::endorser_block_limits`].
    pub(crate) fn endorser_block_committee(&self, slot: SlotNo) -> Option<Committee> {
        let limits = self.endorser_block_limits(slot)?;
        let own = self.shared.own.load();
        let own = own.as_ref()?;
        let epoch = own.clock.epoch_of_slot(slot);
        match own.views.lookup(epoch, epoch, epoch) {
            ViewLookup::Known(view) => Some(Committee {
                limits,
                seats: Arc::clone(view.leios_committee()),
                quorum: view.leios_quorum.clone()?,
            }),
            _ => None,
        }
    }

    /// As [`Self::endorser_block_limits`], by our own chain as it is now: for a header that was
    /// judged by the view of its epoch.
    pub(crate) fn own_endorser_block_limits(&self, slot: SlotNo) -> Option<EndorserBlockLimits> {
        let own = self.shared.own.load();
        let own = own.as_ref()?;
        let epoch = own.clock.epoch_of_slot(slot);
        match own.views.lookup(epoch, epoch, epoch) {
            ViewLookup::Known(view) => view.endorser_blocks,
            _ => None,
        }
    }

    /// Judges certificates of what is announced at `slot`, whose block is stored and so had its
    /// header judged. It is certified in the same epoch, or not at all. `None` if our chain has no
    /// view of that epoch.
    pub(crate) fn certificate_judge(&self, slot: SlotNo) -> Option<Judge> {
        let own = self.shared.own.load();
        let own = own.as_ref()?;
        let epoch = own.clock.epoch_of_slot(slot);
        let ViewLookup::Known(view) = own.views.lookup(epoch, epoch, epoch) else {
            return None;
        };
        let quorum = view.leios_quorum.clone()?;
        let committee = Arc::clone(view.leios_committee());
        Some(Box::new(move |announcing, certificate| {
            let total = committee.first().map_or(0, |s| s.total_active_stake.0);
            let seats = committee.iter().map(|seat| Seat {
                stake: seat.stake.0,
                public_key: seat.public_key.as_deref(),
            });
            let seats: Vec<_> = seats.collect();
            verify_certificate(&seats, total, &quorum, announcing.as_ref(), certificate)
        }))
    }

    /// Judges a header that announces an endorser block and came without its chain, but for the
    /// time of its slot. No verdict of it is kept: what is wrong with it can be its place.
    pub(crate) async fn judge_announcement(
        &self,
        consensus: &Arc<OuroborosPraos>,
        arrived: &WireHeader,
        cancel: &CancellationToken,
        closed: impl Future<Output = ()>,
    ) -> Announcement {
        let AnnouncementCheck { check, stale } = match self.prepare_announcement(consensus, arrived)
        {
            Ok(check) => check,
            Err(judged) => return judged,
        };
        let (shared, consensus) = (Arc::clone(&self.shared), Arc::clone(consensus));
        let run = move || check.run(&consensus, &shared.proofs);
        match self.run(run, cancel, closed).await {
            Ok(Ok(())) if stale => Announcement::NotJudged,
            Ok(Ok(())) => Announcement::Right,
            Ok(Err(e)) => Announcement::Wrong(e.to_string()),
            Err(_) => Announcement::NotJudged,
        }
    }

    /// [`Self::judge_announcement`] of a header of our own, at once. The forger must not wait for
    /// the checks of what peers sent.
    pub(super) fn judge_own_announcement(
        &self,
        consensus: &OuroborosPraos,
        made: &WireHeader,
    ) -> Announcement {
        match self.prepare_announcement(consensus, made) {
            Err(judged) => judged,
            Ok(AnnouncementCheck { check, stale }) => {
                match check.run(consensus, &self.shared.proofs) {
                    Ok(()) if stale => Announcement::NotJudged,
                    Ok(()) => Announcement::Right,
                    Err(e) => Announcement::Wrong(e.to_string()),
                }
            }
        }
    }

    /// All of [`Self::judge_announcement`] but the proofs and signatures. An error is the verdict.
    fn prepare_announcement(
        &self,
        consensus: &OuroborosPraos,
        arrived: &WireHeader,
    ) -> Result<AnnouncementCheck, Announcement> {
        let own = self.shared.own.load_full();
        let (Some(own), Some(header)) = (own, &arrived.header) else {
            return Err(Announcement::NotJudged);
        };
        // The state after our last final block.
        let mut last_final = own.history.clone();
        let oldest = last_final.oldest();
        let at = oldest.map_or(Point::Origin, |t| Point::Specific(t.slot, t.hash));
        if !last_final.rewind(&at) || oldest.is_some_and(|oldest| header.slot < oldest.slot) {
            return Err(Announcement::NotJudged);
        }
        let parent = last_final.current();
        let chain = Chain {
            intersection: self.shared.with_votes(parent.mark()),
            parent,
        };
        let arrived = Arrived {
            header,
            era: arrived.era,
            size: arrived.size,
        };
        match prepare_announcement(
            &own.clock,
            &own.views,
            own.security_param,
            consensus,
            &chain,
            &arrived,
        ) {
            Ok(Ok(check)) => Ok(check),
            Ok(Err(e)) => Err(Announcement::Wrong(e.to_string())),
            Err(Wait::ForecastRange) => {
                let why = "its slot is past the range of our forecast (OutsideHorizon)";
                Err(Announcement::Wrong(why.into()))
            }
            Err(_) => Err(Announcement::NotJudged),
        }
    }

    /// Run a check on the blocking pool once there is room for it. No lock is held
    /// over the wait.
    ///
    /// The check keeps its permit until it is over, also when its session has gone.
    pub(super) async fn run<T: Send + 'static>(
        &self,
        check: impl FnOnce() -> T + Send + 'static,
        cancel: &CancellationToken,
        closed: impl Future<Output = ()>,
    ) -> Result<T, Unfinished> {
        let permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Unfinished::Cancelled),
            permit = Arc::clone(&self.permits).acquire_owned() => permit,
            _ = closed => return Err(Unfinished::Closed),
            _ = tokio::time::sleep(OWN_CHAIN_STALL) => return Err(Unfinished::Stalled),
        };
        let Ok(permit) = permit else {
            return Err(Unfinished::Failed);
        };
        let check = move || {
            let _permit = permit;
            check()
        };
        // A test's log is that of its own thread.
        #[cfg(test)]
        let check = {
            let log = tracing::dispatcher::get_default(Clone::clone);
            move || tracing::dispatcher::with_default(&log, check)
        };
        tokio::task::spawn_blocking(check).await.map_err(|e| {
            if e.is_panic() {
                error!("The check of a header panicked, its session ends: {e}");
                Unfinished::Failed
            } else {
                // The runtime shuts down.
                Unfinished::Cancelled
            }
        })
    }

    /// The last header of our own chain, as the sessions know it.
    #[cfg(test)]
    pub(super) fn own_tip(&self) -> Option<HeaderTip> {
        self.shared.own.load().as_ref()?.history.current().tip()
    }

    #[cfg(test)]
    pub(super) fn permits(&self) -> Arc<Semaphore> {
        Arc::clone(&self.permits)
    }

    #[cfg(test)]
    pub(super) fn with_permits(mut self, n: usize) -> Self {
        self.permits = Arc::new(Semaphore::new(n));
        self
    }

    /// Whether a header in `epoch` on our own chain can be judged.
    #[cfg(test)]
    pub(super) fn has_view(&self, epoch: u64) -> bool {
        let own = self.shared.own.load_full();
        own.is_some_and(|own| own.era_of(EpochNo(epoch)).is_some())
    }

    /// Whether the view of `epoch` is kept: what a header of it is checked with.
    #[cfg(test)]
    pub(super) fn keeps_view(&self, epoch: u64) -> bool {
        let epoch = EpochNo(epoch);
        let own = self.shared.own.load_full().expect("it was published");
        matches!(own.views.lookup(epoch, epoch, epoch), ViewLookup::Known(_))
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
    /// Our own chain as the wait for the header in this slot last saw it, once that
    /// can judge the slot. The header is judged by it, as Haskell's `checkValid` takes
    /// the ledger view of `checkTime`: our chain may have moved since.
    pinned: Option<Pinned>,
}

struct Pinned {
    slot: SlotNo,
    own: Arc<OwnChain>,
    intersection: HeaderMark,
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

impl PeerShadow {
    pub(crate) fn new(
        shadow: Arc<HeaderShadow>,
        consensus: &OuroborosPraos,
        peer: SocketAddr,
    ) -> Self {
        // One line a refusal, which names the peer: [`HeaderShadow::refused`].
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
            pinned: None,
        }
    }

    /// The peer's chain is now at `point`: the intersection, or the target of a
    /// rollback.
    pub(crate) fn anchor(&mut self, point: &Point) {
        self.at = point.clone();
        self.pinned = None;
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

    /// Whether the peer's last point is past our ledger's tip.
    pub(crate) fn is_ahead_of_our_ledger(&self) -> bool {
        let own = self.shadow.shared.own.load_full();
        let ours = own.and_then(|own| own.history.current().tip());
        self.at.slot() > ours.map(|tip| tip.slot)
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

    /// Where a next header at `slot` would stand. When our chain can judge it, the
    /// header is judged by that chain ([`Self::roll_forward`]).
    pub(crate) fn standing(&mut self, slot: SlotNo) -> Result<Standing, Unplaced> {
        self.pinned = None;
        let (own, intersection) = self.meet()?;
        let parent = self.chain.as_ref().ok_or(Unplaced::NoState)?.current();
        let from = Chain {
            intersection,
            parent,
        };
        let standing = Standing {
            intersection: intersection.tip.map(|t| t.slot),
            era: slot_view(&own.clock, &own.views, own.security_param, &from, slot)
                .map(|(_, era)| era),
            ours: own.history.current().tip(),
            theirs: parent.tip(),
        };
        self.pinned = standing.era.is_ok().then_some(Pinned {
            slot,
            own,
            intersection,
        });
        Ok(standing)
    }

    /// The peer's next header, and the verdict on it. The error ends the session.
    pub(crate) async fn roll_forward(
        &mut self,
        arrived: &WireHeader,
        cancel: &CancellationToken,
        closed: impl Future<Output = ()>,
    ) -> Result<Verdict, Unfinished> {
        // The next headers of a chain are judged also when a signature in it is wrong.
        let mut signed_wrong = false;
        let outcome = match self.judge(arrived) {
            Outcome::Check(id, slot, check) => {
                let shared = Arc::clone(&self.shadow.shared);
                let consensus = Arc::clone(&self.consensus);
                let check = move || check.run(&consensus, &shared.proofs);
                match self.shadow.run(check, cancel, closed).await {
                    Ok(verdict) => {
                        let outcome = self.shadow.shared.record(self.peer, slot, id, verdict);
                        self.hold(id);
                        signed_wrong = matches!(outcome, Outcome::Refused(_));
                        outcome
                    }
                    Err(why) => Outcome::Unfinished(why),
                }
            }
            outcome => outcome,
        };
        let tip = arrived.tip();
        self.at = Point::Specific(tip.slot, tip.hash);
        use LeftOut::*;
        // A chain is followed past a header that is right as far as we can tell.
        let followed = match &outcome {
            Outcome::Check(..) | Outcome::Accepted | Outcome::Repeated => true,
            Outcome::Refused(_) => signed_wrong,
            Outcome::LeftOut(Byron | OlderEra) => true,
            Outcome::LeftOut(OutOfPlace | NoState | Wait) => false,
            Outcome::Unfinished(_) => false,
        };
        if !followed {
            self.chain = None;
        }
        let m = &self.shadow.shared.metrics;
        count(&m.header_check_received_total, 1);
        let (counter, found) = match outcome {
            Outcome::Check(..) | Outcome::Accepted => {
                (&m.header_check_accepted_total, Ok(Verdict::Passed))
            }
            Outcome::Repeated => (&m.header_check_repeated_total, Ok(Verdict::Passed)),
            Outcome::Refused(e) => {
                let refusal = self.shadow.refused(self.peer, arrived.era, tip, e);
                (&m.header_check_refused_total, Ok(Verdict::Refused(refusal)))
            }
            Outcome::Unfinished(why) => (&m.header_check_unmeasured_unfinished_total, Err(why)),
            Outcome::LeftOut(why) => (
                match why {
                    OutOfPlace => &m.header_check_out_of_place_total,
                    NoState => &m.header_check_unmeasured_no_state_total,
                    Wait => &m.header_check_unmeasured_wait_total,
                    Byron => &m.header_check_unmeasured_byron_total,
                    OlderEra => &m.header_check_unmeasured_older_era_total,
                },
                Ok(Verdict::LeftOut(why)),
            ),
        };
        count(counter, 1);
        if matches!(
            found,
            Ok(Verdict::Passed | Verdict::LeftOut(Byron | OlderEra))
        ) {
            let now = tokio::time::Instant::now();
            let mut suspicion = self.shadow.shared.suspicion.lock();
            suspicion.refused.followed(self.peer, now);
        }
        found
    }

    /// Everything but the cryptography.
    fn judge(&mut self, arrived: &WireHeader) -> Outcome {
        use Outcome::LeftOut as Not;
        let tip = arrived.tip();
        let slot = tip.slot;
        let seen = self.pinned.take().filter(|p| p.slot == slot);
        let (own, intersection) = match seen {
            Some(pinned) => (pinned.own, pinned.intersection),
            None => match self.meet() {
                Ok(met) => met,
                Err(_) => return Not(LeftOut::NoState),
            },
        };

        let era = arrived.era;
        let id = (tip.hash, era);
        let prev_hash = Hash32::from_bytes(arrived.facts.prev_hash);

        let Some(chain) = &mut self.chain else {
            return Not(LeftOut::NoState);
        };
        if let Some(oldest) = own.history.oldest() {
            chain.trim_before(oldest.slot);
        }
        let parent = chain.current();
        let in_place = match parent.tip() {
            Some(tip) => prev_hash == tip.hash,
            // Byron's first header names the genesis.
            None => arrived.header.is_none() || prev_hash == Hash32::ZERO,
        };
        if !in_place {
            return Not(LeftOut::OutOfPlace);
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
                return Not(LeftOut::NoState);
            }
        }

        #[cfg(test)]
        if self.shadow.unsigned {
            match &arrived.header {
                Some(header) => {
                    let mark = parent.mark();
                    let entropy = extra_entropy(&own.clock, &own.views, intersection, mark, slot);
                    chain.follow(&own.clock, era, entropy, header);
                }
                None => chain.follow_byron(&own.clock, tip),
            }
            return Outcome::Accepted;
        }

        let Some(header) = &arrived.header else {
            if let Some(due) = due.filter(|due| *due != Era::Byron) {
                return self.refuse(slot, id, wrong_era(slot, due, Era::Byron));
            }
            chain.follow_byron(&own.clock, tip);
            return Not(LeftOut::Byron);
        };
        let prepared = prepare(
            &own.clock,
            &own.views,
            own.security_param,
            &self.consensus,
            &from,
            &Arrived {
                header,
                era,
                size: arrived.size,
            },
        );
        let entropy = extra_entropy(&own.clock, &own.views, intersection, parent.mark(), slot);
        let outcome = match prepared {
            Prepared::Wait(why) => return self.wait(slot, why),
            Prepared::Bad(e) => return self.refuse(slot, id, e),
            Prepared::OlderEra => Not(LeftOut::OlderEra),
            Prepared::Check(check) => Outcome::Check(id, slot, check),
        };
        chain.follow(&own.clock, era, entropy, header);
        outcome
    }

    fn wait(&self, slot: SlotNo, why: Wait) -> Outcome {
        debug!(
            peer = %self.peer,
            slot = slot.0,
            ?why,
            "Header check: the header would have to wait for our own chain"
        );
        Outcome::LeftOut(LeftOut::Wait)
    }

    fn refuse(&mut self, slot: SlotNo, id: HeaderId, reason: ConsensusError) -> Outcome {
        let shared = &self.shadow.shared;
        let outcome = shared.record(self.peer, slot, id, Err(reason));
        self.hold(id);
        outcome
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
                        "The header state of the peer's chain is not the ledger's own"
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
                            &mut *entry,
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
