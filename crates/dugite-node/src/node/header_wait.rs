//! What a header waits for before it is judged: ouroboros-consensus 5.5.0.0
//! `checkTime` (`MiniProtocol/ChainSync/Client.hs` L1712-1882).
//!
//! First the time of its slot, then the ledger view of its slot. Both come from our
//! own chain where the peer's leaves it, so every change of our chain starts the
//! question again. The caller pauses the Limit on Patience meanwhile. No lock is
//! held over a wait.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use dugite_ledger::state::header_state::{HeaderClock, HeaderTip};
use dugite_primitives::era::Era;
use dugite_primitives::time::SlotNo;
use dugite_storage::SharedChainDb;
use tokio::sync::{watch, RwLock};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use super::connection_lifecycle::CandidateChainState;
use super::early_header::{judge_arrival, wait_for_onset, Arrival, Waited};
use super::header_check::Wait;
use super::header_shadow::{PeerShadow, Standing, Unplaced};
use super::plausible_candidate::{judge, meeting, view_of_pending};
use crate::genesis_peer_state::PeerChainState;

/// How long our own chain may stand still while a header waits for something that
/// only we can supply. Haskell has no such wait.
pub(crate) const OWN_CHAIN_STALL: Duration = Duration::from_secs(300);

/// A header that still waits is reported this often.
const REPORT_EVERY: Duration = Duration::from_secs(60);

/// How the wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub(crate) enum Gate {
    /// The header can be judged. `due` is the era its slot is in, `None` while our
    /// own chain is empty.
    Ready {
        due: Option<Era>,
    },
    /// The header state at the peer's last point is not known, so this cannot tell.
    NoState,
    /// `InFutureHeaderExceedsClockSkew`: more than the tolerated skew early.
    TooEarly {
        by: chrono::Duration,
    },
    /// `CandidateTooSparse`: the peer's chain is not better than ours, and has
    /// nothing for a whole forecast range.
    TooSparse,
    /// Our own chain did not move for [`OWN_CHAIN_STALL`].
    Stalled,
    Cancelled,
    Closed,
}

/// Where the headers of the two tips are, for chains of equal length.
pub(crate) struct Tips {
    pub chain_db: Arc<SharedChainDb>,
    pub candidates: Arc<RwLock<HashMap<SocketAddr, CandidateChainState>>>,
}

impl Tips {
    /// Whether we would switch from the block `ours` to `peer`'s header `theirs`.
    /// `None` when one of them is not at hand.
    async fn prefers(&self, ours: HeaderTip, peer: SocketAddr, theirs: HeaderTip) -> Option<bool> {
        let pending = self.candidates.read().await.get(&peer).and_then(|c| {
            view_of_pending(
                &c.pending_headers,
                theirs.hash.as_bytes(),
                theirs.block_no.0,
            )
        });
        let db = self.chain_db.read().await;
        let theirs = pending.or_else(|| db.read_volatile_view(&theirs.hash))?;
        Some(db.read_volatile_view(&ours.hash)?.prefers(&theirs))
    }
}

/// `checkPreferTheirsOverOurs` (`Client.hs` L1840-1857): `shouldSwitch $
/// preferAnchoredCandidate ourFrag theirFrag`, which compares the two tips by
/// `preferCandidate` (`Util/AnchoredFragment.hs` L197-203).
///
/// A tie that cannot be decided counts as better: the header waits, and nobody is
/// blamed for what we do not have.
async fn better_than_ours(standing: &Standing, peer: SocketAddr, tips: Option<&Tips>) -> bool {
    let (theirs, ours) = match (standing.theirs, standing.ours) {
        (Some(theirs), Some(ours)) => (theirs, ours),
        (theirs, _) => return theirs.is_some(),
    };
    match theirs.block_no.cmp(&ours.block_no) {
        Ordering::Greater => true,
        Ordering::Less => false,
        Ordering::Equal if theirs.hash == ours.hash => false,
        Ordering::Equal => match tips {
            Some(tips) => tips.prefers(ours, peer, theirs).await.unwrap_or(true),
            None => true,
        },
    }
}

/// `checkTime` for a header at `slot` that arrived at `arrived`, the next one on
/// `peer`'s chain. `now` reads the clock. Without `tips` every tie is undecided.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn wait_for_header(
    peer: &mut PeerShadow,
    addr: SocketAddr,
    slot: SlotNo,
    arrived: DateTime<Utc>,
    now: impl Fn() -> DateTime<Utc>,
    tips: Option<&Tips>,
    cancel: &CancellationToken,
    closed: impl Future<Output = ()>,
) -> Gate {
    tokio::pin!(closed);
    let mut changes = peer.changes();
    let started = Instant::now();
    let mut moved = started;
    let mut report = started + REPORT_EVERY;
    let mut has_begun = false;
    loop {
        // Before the chain is read: a change after that wakes the wait below.
        changes.borrow_and_update();
        // Whether Haskell waits here too, for as long as it takes.
        let (why, patient) = match peer.standing(slot) {
            Err(Unplaced::NoState) => return Gate::NoState,
            Err(Unplaced::NoOwnChain) => ("our ledger has no state yet", false),
            Ok(standing) => {
                let timed = has_begun
                    || match arrival(peer, &standing, slot, arrived).await {
                        Some(Arrival::TooEarly { by }) => return Gate::TooEarly { by },
                        Some(Arrival::Tolerated { onset }) => {
                            match wait_for_onset(onset, now(), cancel, closed.as_mut()).await {
                                Waited::Ready => {}
                                Waited::Cancelled => return Gate::Cancelled,
                                Waited::Closed => return Gate::Closed,
                            }
                            has_begun = true;
                            // Our chain can have moved in that time.
                            continue;
                        }
                        None => false,
                    };
                match standing.era {
                    Ok(due) if timed => return Gate::Ready { due },
                    // The horizon of the times is at or past the forecast range.
                    Ok(_) | Err(Wait::ForecastRange) => {
                        if !better_than_ours(&standing, addr, tips).await {
                            return Gate::TooSparse;
                        }
                        ("the slot is past the forecast range", true)
                    }
                    Err(Wait::BeyondIntersection) => ("the slot is two epochs on", false),
                    Err(Wait::UnknownVotes(tip)) => {
                        if peer.shadow().count_votes(tip).await {
                            continue;
                        }
                        (
                            "the blocks after the voting deadline cannot be counted",
                            false,
                        )
                    }
                    Err(Wait::NoView) => ("there is no view for the slot's epoch", false),
                }
            }
        };
        debug!(%addr, slot = slot.0, why, "ChainSync: a header waits for our own chain");
        loop {
            let end = moved + OWN_CHAIN_STALL;
            let wake = if patient { report } else { report.min(end) };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Gate::Cancelled,
                _ = closed.as_mut() => return Gate::Closed,
                // The sender is part of `peer`, so there is always one.
                _ = changes.changed() => {
                    moved = Instant::now();
                    break;
                }
                _ = tokio::time::sleep_until(wake) => {}
            }
            let at = Instant::now();
            if !patient && at >= end {
                return Gate::Stalled;
            }
            if at >= report {
                report = at + REPORT_EVERY;
                warn!(
                    %addr,
                    slot = slot.0,
                    why,
                    waited_secs = started.elapsed().as_secs(),
                    own_chain_unchanged_secs = moved.elapsed().as_secs(),
                    "ChainSync: a header still waits for our own chain"
                );
            }
        }
    }
}

/// `readLedgerStateHelper` with `projectLedgerView` (`Client.hs` L1770-1885) for a
/// peer whose header states are not known: the range is that of the last block the
/// peer's chain and ours share, not of our own tip, which can be on another fork.
///
/// A header past it waits until our chain has taken over enough of the peer's, for as
/// long as that takes. If the peer's chain is no better than ours we will never do
/// that (`checkPreferTheirsOverOurs`): [`Gate::TooSparse`]. Our chain is the one the
/// ledger has applied, so nothing is held against the peer while the selected chain
/// is ahead of that. That the two chains no longer meet is for the caller to see
/// (`CurrentChainCheck::no_longer_intersects`).
///
/// Ends with [`Gate::NoState`] when the header is in range: the rest is still unknown.
///
/// `clock` has the range, by the eras of the intersection and of the slot, `k` is the
/// security parameter.
#[allow(clippy::too_many_arguments)]
pub(super) async fn wait_from_intersection(
    peer: &PeerChainState,
    addr: SocketAddr,
    slot: SlotNo,
    clock: &HeaderClock,
    k: u64,
    tips: &Tips,
    mut ledger_tip: watch::Receiver<u64>,
    cancel: &CancellationToken,
    closed: impl Future<Output = ()>,
) -> Gate {
    tokio::pin!(closed);
    let started = Instant::now();
    loop {
        // Before the chain is read: a change after that wakes the wait below.
        let applied = *ledger_tip.borrow_and_update();
        let candidate = peer.fragment_snapshot();
        {
            // Locked in the order of the BlockFetch workers.
            let candidates = tips.candidates.read().await;
            let db = tips.chain_db.read().await;
            let tip = db.get_tip_info().map(|(slot, hash, _)| (slot, hash));
            // Mostly the peer's chain goes on from our tip, and then the rest of our
            // chain need not be read (as in `CurrentChainCheck::intersects`).
            let on_theirs = tip.and_then(|(slot, hash)| {
                let i = candidate.position(slot.0, hash.as_bytes())?;
                Some((slot, i + 1 < candidate.entries.len()))
            });
            let at = match on_theirs {
                Some((slot, _)) => Some(Some(slot)),
                None => match meeting(&candidate, &db, k) {
                    Ok(Some(meeting)) => Some(meeting.at.map(|(slot, _)| SlotNo(slot))),
                    Ok(None) | Err(_) => None,
                },
            };
            if let Some(at) = at {
                if slot.0 < clock.forecast_end(at, slot) {
                    return Gate::NoState;
                }
                let all_applied = tip.is_some_and(|(slot, _)| slot.0 == applied);
                let pending = candidates.get(&addr);
                let pending = pending.map_or(&[][..], |c| &c.pending_headers);
                let no_better = || match on_theirs {
                    Some((_, longer)) => !longer,
                    None => judge(&candidate, pending, &db, k) == Ok(false),
                };
                if all_applied && no_better() {
                    return Gate::TooSparse;
                }
            }
        }
        debug!(
            %addr,
            slot = slot.0,
            "ChainSync: a header past the forecast range of the intersection waits"
        );
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Gate::Cancelled,
            _ = closed.as_mut() => return Gate::Closed,
            changed = ledger_tip.changed() => {
                if changed.is_err() {
                    // The node stops, and cancels the session.
                    cancel.cancelled().await;
                    return Gate::Cancelled;
                }
            }
            // Our selected chain can change without the ledger: look again.
            _ = tokio::time::sleep(REPORT_EVERY) => warn!(
                %addr,
                slot = slot.0,
                waited_secs = started.elapsed().as_secs(),
                "ChainSync: a header past the forecast range of the intersection still \
                 waits for our own chain"
            ),
        }
    }
}

/// The header's slot against the time it arrived. `None` while the slot has no time.
async fn arrival(
    peer: &PeerShadow,
    standing: &Standing,
    slot: SlotNo,
    arrived: DateTime<Utc>,
) -> Option<Arrival> {
    let Some(times) = peer.shadow().slot_times() else {
        return Some(Arrival::Tolerated { onset: arrived });
    };
    let summary = times
        .era_history
        .read()
        .await
        .summary_at_tip(standing.intersection);
    judge_arrival(&summary, &times.system_start, slot, arrived).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::genesis_peer_state::{FragAnchor, FragEntry, PeerStateRegistry};
    use crate::node::connection_lifecycle::PendingHeader;
    use crate::node::fetch_better_chain_tests::{block, Leader, US};
    use dugite_primitives::block::Point;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::time::BlockNo;

    /// Without the headers a tie is undecided, and counts as better.
    #[tokio::test]
    async fn only_a_longer_chain_or_a_tie_can_be_better() {
        let tip = |number: u64, hash: u8| {
            Some(HeaderTip {
                slot: SlotNo(7),
                hash: Hash32::from_bytes([hash; 32]),
                block_no: BlockNo(number),
            })
        };
        for (theirs, ours, expected) in [
            (tip(5, 1), tip(4, 2), true),
            (tip(5, 1), tip(5, 2), true),
            (tip(5, 1), tip(5, 1), false),
            (tip(4, 1), tip(5, 2), false),
            (tip(0, 1), None, true),
            (None, tip(0, 1), false),
            (None, None, false),
        ] {
            let standing = Standing {
                intersection: None,
                era: Ok(None),
                ours,
                theirs,
            };
            let peer = "127.0.0.1:1".parse().unwrap();
            assert_eq!(
                better_than_ours(&standing, peer, None).await,
                expected,
                "{theirs:?} {ours:?}"
            );
        }
    }

    /// Where the peer's chain leaves ours in these tests, and our tip.
    const FORK: u64 = 6;
    const OURS: u64 = 10;
    const WINDOW: u64 = 20;
    const K: u64 = 40;

    fn hash(chain: u8, n: u64) -> [u8; 32] {
        let mut b = [chain; 32];
        b[24..].copy_from_slice(&n.to_be_bytes());
        b
    }

    /// The hash of the peer's block `n`: ours up to `FORK`.
    fn theirs_at(n: u64) -> [u8; 32] {
        hash(u8::from(n > FORK), n)
    }

    /// Slots of a chain with `byron_epochs` epochs of 100 slots before Shelley.
    fn clock(byron_epochs: u64) -> HeaderClock {
        let params = dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
        let mut ledger = dugite_ledger::LedgerState::new(params);
        ledger.stability_window_3kf = WINDOW;
        ledger.security_param = K;
        ledger.byron_epoch_length = 100;
        ledger.shelley_transition_epoch = byron_epochs;
        HeaderClock::of(&ledger)
    }

    /// A peer's session, and our chain.
    struct Session {
        _dir: tempfile::TempDir,
        peer: Arc<PeerChainState>,
        tips: Tips,
        clock: HeaderClock,
    }

    const ADDR: &str = "192.0.2.17:3001";

    impl Session {
        fn new(
            dir: tempfile::TempDir,
            db: dugite_storage::ChainDB,
            anchor: FragAnchor,
            theirs: impl IntoIterator<Item = FragEntry>,
        ) -> Self {
            let peer = PeerStateRegistry::new().register(ADDR.parse().unwrap(), anchor);
            for entry in theirs {
                peer.on_roll_forward(entry);
            }
            Self {
                _dir: dir,
                peer,
                tips: Tips {
                    chain_db: Arc::new(SharedChainDb::new(db)),
                    candidates: Arc::default(),
                },
                clock: clock(0),
            }
        }

        /// The peer's chain has our blocks up to `FORK` and its own up to `theirs`. Our
        /// chain has the blocks 1 to `OURS`. Block `n` is in slot `n`. The candidate
        /// starts after block `anchor`.
        fn forked(anchor: u64, theirs: u64) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let mut db = dugite_storage::ChainDB::open(dir.path()).unwrap();
            for n in 1..=OURS {
                add(&mut db, hash(0, n), n, hash(0, n - 1));
            }
            assert_eq!(db.get_tip_info().unwrap().0, SlotNo(OURS), "control");
            let anchor_point = match anchor {
                0 => FragAnchor::Origin,
                n => FragAnchor::Point(n, theirs_at(n)),
            };
            let entries = (anchor + 1..=theirs).map(|n| FragEntry {
                slot: n,
                hash: theirs_at(n),
                block_no: n,
            });
            Self::new(dir, db, anchor_point, entries)
        }

        async fn wait(
            &self,
            slot: u64,
            ledger_tip: &watch::Receiver<u64>,
            cancel: &CancellationToken,
        ) -> Gate {
            wait_from_intersection(
                &self.peer,
                ADDR.parse().unwrap(),
                SlotNo(slot),
                &self.clock,
                K,
                &self.tips,
                ledger_tip.clone(),
                cancel,
                std::future::pending(),
            )
            .await
        }

        /// The same with a ledger that has applied all of our chain, up to slot `at`.
        /// `None` when the header still waits after 50 s.
        async fn gate(&self, slot: u64, at: u64) -> Option<Gate> {
            let (_tx, rx) = watch::channel(at);
            let cancel = CancellationToken::new();
            let wait = self.wait(slot, &rx, &cancel);
            tokio::time::timeout(Duration::from_secs(50), wait)
                .await
                .ok()
        }

        /// Our chain becomes the peer's, up to its block `theirs`.
        async fn switch_to_theirs(&self, theirs: u64) {
            let mut db = self.tips.chain_db.write().await;
            let fork = Point::Specific(SlotNo(FORK), Hash32::from_bytes(theirs_at(FORK)));
            db.rollback_to_point(&fork).unwrap();
            for n in FORK + 1..=theirs {
                add(&mut db, theirs_at(n), n, theirs_at(n - 1));
            }
            let tip = db.get_tip_info().unwrap().1;
            assert_eq!(*tip.as_bytes(), theirs_at(theirs), "control");
        }
    }

    fn add(db: &mut dugite_storage::ChainDB, own: [u8; 32], n: u64, parent: [u8; 32]) {
        let parent = match n {
            1 => Hash32::ZERO,
            _ => Hash32::from_bytes(parent),
        };
        let own = Hash32::from_bytes(own);
        db.add_block(own, SlotNo(n), BlockNo(n), parent, vec![0])
            .unwrap();
    }

    /// The range of our tip reaches slot `OURS + WINDOW`, that of the intersection
    /// slot `FORK + WINDOW`. The intersection is a header of the candidate, or its
    /// anchor.
    #[tokio::test(start_paused = true)]
    async fn the_range_is_that_of_the_intersection_and_not_of_our_tip() {
        let last = FORK + WINDOW;
        for anchor in [0, FORK] {
            // A longer chain than ours: its header waits.
            let longer = Session::forked(anchor, OURS + 1);
            assert_eq!(longer.gate(last, OURS).await, Some(Gate::NoState));
            for slot in [last + 1, OURS + WINDOW] {
                assert_eq!(longer.gate(slot, OURS).await, None, "{anchor} {slot}");
            }
            // A shorter one: we would never switch to it.
            let shorter = Session::forked(anchor, OURS - 1);
            assert_eq!(
                shorter.gate(last + 1, OURS).await,
                Some(Gate::TooSparse),
                "{anchor}"
            );
            assert_eq!(shorter.gate(last, OURS).await, Some(Gate::NoState));
        }
    }

    /// Our chain moves to the peer's, and the header that waited passes: with the
    /// ledger's signal at once, without one when the timer looks again.
    #[tokio::test(start_paused = true)]
    async fn the_wait_ends_when_our_chain_has_moved_to_the_peers() {
        for signal in [true, false] {
            let session = Session::forked(0, OURS + 1);
            let (tx, rx) = watch::channel(OURS);
            let cancel = CancellationToken::new();
            let started = Instant::now();
            let (gate, ()) = tokio::join!(session.wait(FORK + WINDOW + 1, &rx, &cancel), async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                session.switch_to_theirs(OURS + 1).await;
                if signal {
                    tx.send_replace(OURS + 1);
                }
            });
            assert_eq!(gate, Gate::NoState, "{signal}");
            let waited = started.elapsed().as_secs();
            let expected = if signal { 5 } else { REPORT_EVERY.as_secs() };
            assert_eq!(waited, expected, "{signal}");
        }
    }

    /// The peer's chain is ours, or goes on from it: then the range is that of our tip.
    #[tokio::test(start_paused = true)]
    async fn on_our_own_chain_the_range_is_that_of_our_tip() {
        for (theirs, past_the_range) in [(OURS, Some(Gate::TooSparse)), (OURS + 1, None)] {
            let session = Session::forked(0, theirs);
            session.switch_to_theirs(OURS).await;
            let last = OURS + WINDOW;
            assert_eq!(session.gate(last, OURS).await, Some(Gate::NoState));
            assert_eq!(
                session.gate(last + 1, OURS).await,
                past_the_range,
                "{theirs}"
            );
        }
    }

    /// Chains of equal length: the header waits if its chain wins the tie, or if the
    /// header that decides it is not at hand.
    #[tokio::test(start_paused = true)]
    async fn a_chain_as_long_as_ours_waits_only_if_it_wins_the_tie() {
        for (vrf, known, expected) in [
            (US.vrf - 1, true, None),
            (US.vrf + 1, true, Some(Gate::TooSparse)),
            (US.vrf + 1, false, None),
        ] {
            let first = block(1, 20, Hash32::ZERO, US);
            let ours = block(2, 40, first.hash(), US);
            let theirs = block(2, 40, first.hash(), Leader { pool: 9, vrf, ..US });
            let (fork, tip) = (*first.hash().as_bytes(), *theirs.hash().as_bytes());
            let dir = tempfile::tempdir().unwrap();
            let mut db = dugite_storage::ChainDB::open(dir.path()).unwrap();
            for b in [first, ours] {
                let (hash, prev) = (b.hash(), b.header.prev_hash);
                let (slot, number) = (b.header.slot, b.header.block_number);
                db.add_block(hash, slot, number, prev, b.cbor).unwrap();
            }
            let entry = FragEntry {
                slot: 40,
                hash: tip,
                block_no: 2,
            };
            let session = Session::new(dir, db, FragAnchor::Point(20, fork), [entry]);
            if known {
                let header = PendingHeader {
                    slot: 40,
                    hash: tip,
                    header_cbor: theirs.wire_header,
                    body_size: None,
                    prev_hash: None,
                    block_no: None,
                    is_ebb: false,
                };
                let chain = CandidateChainState {
                    pending_headers: vec![header],
                    ..Default::default()
                };
                let mut candidates = session.tips.candidates.write().await;
                candidates.insert(ADDR.parse().unwrap(), chain);
            }
            let gate = session.gate(20 + WINDOW + 1, 40).await;
            assert_eq!(gate, expected, "{vrf} {known}");
        }
    }

    /// Byron ends at slot 100. From an intersection in Byron the range is `2k` for a
    /// slot of Byron, and all of Shelley's from its first slot for one of Shelley.
    #[tokio::test(start_paused = true)]
    async fn from_byron_the_range_depends_on_the_era_of_the_slot() {
        let mut session = Session::forked(0, OURS + 1);
        session.clock = clock(1);
        for (slot, expected) in [
            (FORK + 2 * K, Some(Gate::NoState)),
            (FORK + 2 * K + 1, None),
            (100 + WINDOW - 1, Some(Gate::NoState)),
            (100 + WINDOW, None),
        ] {
            assert_eq!(session.gate(slot, OURS).await, expected, "{slot}");
        }
    }

    /// Our selected chain is ahead of the ledger: the peer is not cut for that. A
    /// cancel ends the wait.
    #[tokio::test(start_paused = true)]
    async fn a_peer_is_not_cut_while_our_ledger_is_behind() {
        let shorter = Session::forked(0, OURS - 1);
        let slot = FORK + WINDOW + 1;
        assert_eq!(shorter.gate(slot, OURS - 1).await, None);
        // Once the ledger is there, it is.
        let (tx, behind) = watch::channel(OURS - 1);
        let cancel = CancellationToken::new();
        let (gate, ()) = tokio::join!(shorter.wait(slot, &behind, &cancel), async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            tx.send_replace(OURS);
        });
        assert_eq!(gate, Gate::TooSparse);
        cancel.cancel();
        let longer = Session::forked(0, OURS + 1);
        assert_eq!(longer.wait(slot, &behind, &cancel).await, Gate::Cancelled);
    }
}
