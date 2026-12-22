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

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, OnceLock};

use arc_swap::ArcSwapOption;
use tracing::{debug, warn};

use dugite_consensus::praos::OuroborosPraos;
use dugite_ledger::state::header_state::{
    HeaderClock, HeaderHistory, HeaderTip, HeaderViews, ViewLookup,
};
use dugite_ledger::LedgerState;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{EpochNo, SlotNo};

use super::header_check::{prepare, Arrived, Chain, CryptoCheck, Prepared};
use crate::metrics::NodeMetrics;

/// Checks waiting for the thread.
const QUEUE: usize = 256;
/// Headers whose result is kept until our ledger gets to their block: more than a
/// peer can be ahead of it on an honest chain (`3k/f` slots).
const VERDICTS: usize = 16_384;
/// States compared with the ledger's for one header.
const COMPARE: usize = 64;

/// Our own chain, as far as judging a header needs it.
struct OwnChain {
    clock: HeaderClock,
    security_param: u64,
    history: HeaderHistory,
    views: HeaderViews,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdict {
    /// In the queue, or dropped from it.
    Open,
    Accepted,
    Refused(String),
}

/// The era tag is not in a header's hash, and with another tag the same header is
/// refused.
type HeaderId = (Hash32, Era);

#[derive(Default)]
struct Verdicts {
    by_id: HashMap<HeaderId, Verdict>,
    order: VecDeque<HeaderId>,
}

impl Verdicts {
    /// `false` when the header is known already.
    fn insert(&mut self, id: HeaderId, verdict: Verdict) -> bool {
        if self.by_id.contains_key(&id) {
            return false;
        }
        if self.order.len() >= VERDICTS {
            if let Some(old) = self.order.pop_front() {
                self.by_id.remove(&old);
            }
        }
        self.order.push_back(id);
        self.by_id.insert(id, verdict);
        true
    }
}

struct Job {
    id: HeaderId,
    slot: SlotNo,
    peer: SocketAddr,
    check: Box<CryptoCheck>,
    consensus: Arc<OuroborosPraos>,
}

/// What the sessions, the thread and the ledger share.
struct Shared {
    own: ArcSwapOption<OwnChain>,
    verdicts: parking_lot::Mutex<Verdicts>,
    metrics: Arc<NodeMetrics>,
}

pub(crate) struct HeaderShadow {
    shared: Arc<Shared>,
    queue: OnceLock<SyncSender<Job>>,
}

fn count(counter: &AtomicU64, by: usize) {
    counter.fetch_add(by as u64, Ordering::Relaxed);
}

impl Shared {
    /// Our ledger has applied the block of a header that was refused.
    fn false_refusal(&self, slot: u64, hash: &Hash32, reason: &str) {
        count(&self.metrics.header_check_false_refusals_total, 1);
        warn!(
            slot,
            hash = %hash.to_hex(),
            "Header check (not enforced): refused a header whose block the ledger applied: {reason}"
        );
    }

    /// Keep a result until the ledger gets to the block, or settle it now when it
    /// has been there. Here and in [`HeaderShadow::publish`], which stores our
    /// chain first, the one that takes the entry out reports it.
    fn record(&self, id: HeaderId, slot: SlotNo, verdict: Verdict) {
        let refused = match &verdict {
            Verdict::Refused(reason) => Some(reason.clone()),
            _ => None,
        };
        {
            let mut verdicts = self.verdicts.lock();
            if let Some(v) = verdicts.by_id.get_mut(&id) {
                *v = verdict;
            } else if refused.is_some() {
                verdicts.insert(id, verdict);
            }
        }
        let Some(reason) = refused else { return };
        let applied = self.own.load().as_ref().is_some_and(|own| {
            let epoch = own.clock.epoch_of_slot(slot);
            own.history.contains(slot, id.0)
                && matches!(
                    own.views.lookup(epoch, epoch, epoch),
                    ViewLookup::Known(v) if v.era == Some(id.1)
                )
        });
        if applied && self.verdicts.lock().by_id.remove(&id).is_some() {
            self.false_refusal(slot.0, &id.0, &reason);
        }
    }

    fn run(&self, jobs: Receiver<Job>) {
        for job in jobs {
            let verdict = match job.check.run(&job.consensus) {
                Ok(()) => {
                    count(&self.metrics.header_check_accepted_total, 1);
                    Verdict::Accepted
                }
                Err(e) => self.refused(job.peer, job.slot, &job.id, e.to_string()),
            };
            self.record(job.id, job.slot, verdict);
        }
    }

    fn refused(&self, peer: SocketAddr, slot: SlotNo, id: &HeaderId, reason: String) -> Verdict {
        count(&self.metrics.header_check_refused_total, 1);
        // A peer can send as many of these as it likes.
        debug!(
            %peer,
            slot = slot.0,
            hash = %id.0.to_hex(),
            era = %id.1,
            "Header check (not enforced): would refuse the header: {reason}"
        );
        Verdict::Refused(reason)
    }
}

impl HeaderShadow {
    pub(crate) fn new(metrics: Arc<NodeMetrics>) -> Self {
        Self {
            shared: Arc::new(Shared {
                own: ArcSwapOption::empty(),
                verdicts: parking_lot::Mutex::default(),
                metrics,
            }),
            queue: OnceLock::new(),
        }
    }

    /// Our ledger has a new tip, after a block or a rollback. Called with the
    /// ledger locked, before the sessions are told of the tip.
    pub(crate) fn publish(&self, ls: &LedgerState) {
        let clock = HeaderClock::of(ls);
        let history = ls.header_history();
        let before = self.shared.own.load_full();
        let mut views = before
            .as_ref()
            .map_or_else(HeaderViews::default, |b| b.views.clone());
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
        self.shared.own.store(Some(Arc::new(OwnChain {
            clock,
            security_param: ls.security_param,
            history,
            views,
        })));
        for tip in applied {
            let verdict = self
                .shared
                .verdicts
                .lock()
                .by_id
                .remove(&(tip.hash, ls.era));
            if let Some(Verdict::Refused(reason)) = verdict {
                self.shared.false_refusal(tip.slot.0, &tip.hash, &reason);
            }
        }
    }

    /// The ledger refuses the header of a block it was about to apply.
    pub(crate) fn refused_by_ledger(&self, slot: u64, hash: Hash32, era: Era) {
        let verdict = self.shared.verdicts.lock().by_id.remove(&(hash, era));
        if verdict == Some(Verdict::Accepted) {
            count(&self.shared.metrics.header_check_missed_total, 1);
            warn!(
                slot,
                hash = %hash.to_hex(),
                "Header check (not enforced): accepted a header the ledger refuses"
            );
        }
    }

    fn enqueue(&self, job: Job) {
        if !self.shared.verdicts.lock().insert(job.id, Verdict::Open) {
            // Another peer sent the same header.
            return;
        }
        let queue = self.queue.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::sync_channel(QUEUE);
            let shared = Arc::clone(&self.shared);
            let started = std::thread::Builder::new()
                .name("header-check".into())
                .spawn(move || shared.run(rx));
            if let Err(e) = started {
                // Its receiver is gone with it: every check counts as dropped.
                warn!("Header check (not enforced): no thread to run it: {e}");
            }
            tx
        });
        if queue.try_send(job).is_err() {
            count(&self.shared.metrics.header_check_unmeasured_total, 1);
        }
    }
}

/// One session's view of its peer's chain.
pub(crate) struct PeerShadow {
    shadow: Arc<HeaderShadow>,
    consensus: Arc<OuroborosPraos>,
    peer: SocketAddr,
    /// `None` when the state at the last point is not known, or a header was
    /// refused that enforcing would have ended the session with.
    chain: Option<HeaderHistory>,
    /// The last header whose state was compared with the ledger's.
    compared: Option<HeaderTip>,
    mismatch_logged: bool,
}

/// A header off the wire.
pub(crate) struct WireHeader<'a> {
    pub tip: HeaderTip,
    pub wrapped: &'a [u8],
}

/// `[era, #6.24(header)]`: the era, and the length of the header. `None` for
/// Byron's wrapper, or one that is not a header's.
fn era_and_size(wrapped: &[u8]) -> Option<(Era, u64)> {
    let mut d = minicbor::Decoder::new(wrapped);
    d.array().ok()?;
    let era = match d.u64().ok()? {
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
        consensus: Arc<OuroborosPraos>,
        peer: SocketAddr,
    ) -> Self {
        Self {
            shadow,
            consensus,
            peer,
            chain: None,
            compared: None,
            mismatch_logged: false,
        }
    }

    /// The peer's chain is now at `point`: the intersection, or the target of a
    /// rollback.
    pub(crate) fn anchor(&mut self, point: &Point) {
        self.compared = None;
        if self.chain.as_mut().is_some_and(|c| c.rewind(point)) {
            return;
        }
        self.chain = self.shadow.shared.own.load().as_ref().and_then(|own| {
            let mut chain = own.history.clone();
            chain.rewind(point).then_some(chain)
        });
    }

    /// The peer's next header.
    pub(crate) fn roll_forward(&mut self, arrived: &WireHeader<'_>) {
        if self.follow(arrived).is_none() {
            // Not judged, and with it nothing after it.
            self.chain = None;
            count(&self.shadow.shared.metrics.header_check_unmeasured_total, 1);
        }
    }

    fn follow(&mut self, arrived: &WireHeader<'_>) -> Option<()> {
        let shared = &self.shadow.shared;
        let own = shared.own.load_full()?;
        let chain = self.chain.as_mut()?;
        let clock = &own.clock;
        let intersection = chain.intersection(&own.history)?;

        // Our ledger has applied the blocks up to there.
        if intersection.tip != self.compared {
            match chain.compare(&own.history, intersection.tip, self.compared, COMPARE) {
                Ok(n) => count(&shared.metrics.header_check_states_compared_total, n),
                Err(at) => {
                    count(&shared.metrics.header_check_state_mismatches_total, 1);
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
            self.compared = intersection.tip;
        }
        if let Some(oldest) = own.history.oldest() {
            chain.trim_before(oldest.slot);
        }

        let Some((era, size)) = era_and_size(arrived.wrapped) else {
            chain.follow_byron(clock, arrived.tip);
            return Some(());
        };
        let header =
            dugite_serialization::decode_wire_wrapped_block_header(arrived.wrapped).ok()?;
        let id = (header.header_hash, era);
        let slot = header.slot;
        let parent = chain.current();
        let prepared = prepare(
            clock,
            &own.views,
            own.security_param,
            &self.consensus,
            &Chain {
                intersection,
                parent,
            },
            &Arrived {
                header: &header,
                era,
                size,
            },
        );
        let extra_entropy = super::header_check::extra_entropy(
            clock,
            &own.views,
            intersection,
            parent.mark(),
            slot,
        );
        match prepared {
            Prepared::Wait(why) => {
                count(&shared.metrics.header_check_waits_total, 1);
                debug!(
                    peer = %self.peer,
                    slot = slot.0,
                    ?why,
                    "Header check (not enforced): would wait for our own chain"
                );
            }
            Prepared::OlderEra => {}
            Prepared::Bad(e) => {
                let verdict = shared.refused(self.peer, slot, &id, e.to_string());
                shared.record(id, slot, verdict);
                return None;
            }
            Prepared::Check(check) => self.shadow.enqueue(Job {
                id,
                slot,
                peer: self.peer,
                check,
                consensus: Arc::clone(&self.consensus),
            }),
        }
        chain.follow(clock, era, extra_entropy, &header);
        Some(())
    }
}
