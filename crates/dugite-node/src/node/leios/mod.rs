//! Endorser blocks over the network: LeiosNotify and LeiosFetch with every peer that runs
//! NodeToNodeV_16 (CIP-0164; ouroboros-consensus 12.0.1 `MiniProtocol/LeiosNotify`,
//! `MiniProtocol/LeiosFetch`).
//!
//! A peer announces an endorser block with the header that announces it, which is judged by our
//! last final block ([`HeaderShadow::judge_announcement`]), and then offers its body and its
//! transactions. A header of ChainSync that carries a certificate offers what its predecessor
//! announced. [`fetch::Fetch`] decides what is fetched from whom, and what arrives is stored
//! after it was checked. Chain selection hears of a complete one from the store.
//!
//! No lock of this module is held over a wait or over file access. The ChainDB is read under its
//! own lock, which is shared by its readers, and a block that is needed is read from its file
//! under it.

mod certificates;
pub(crate) mod fetch;
pub(super) mod fetching;
mod headers;
pub(super) mod notified;
pub(super) mod serving;
mod votes;
pub(super) mod voting;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use dugite_consensus::era_history::SlotAtTime;
use dugite_consensus::praos::OuroborosPraos;
use dugite_mempool::Mempool;
use dugite_network::error::ProtocolError;
use dugite_network::protocol::leios_fetch::client::Request;
use dugite_network::protocol::{leios_fetch, leios_notify};
use dugite_primitives::block::BlockHeader;
use dugite_primitives::hash::{blake2b_224, Hash32};
use dugite_primitives::leios::{EndorserBlockLimits, LeiosPoint};
use dugite_primitives::time::SlotNo;
use dugite_storage::{EndorserBlocks, LeiosDb, SharedChainDb};
use parking_lot::Mutex;
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::header_shadow::HeaderShadow;
use super::wire_header::WireHeader;
pub(super) use certificates::Judge;
use fetch::{Election, Fetch, Run};
use headers::{Claim, Headers};

/// `interval` of the fetch logic: it decides at most this often.
const DECIDE_EVERY: Duration = Duration::from_millis(20);

/// How often what is older than our last final block is forgotten.
const PRUNE_EVERY: Duration = Duration::from_secs(1);

/// How often what could not be stored is asked for again.
const RETRY_EVERY: Duration = Duration::from_secs(10);

/// The requests of one peer that its client has not sent. The byte limits allow more only of tiny
/// endorser blocks.
const UNSENT_REQUESTS: usize = 1_000;

/// A pool can announce two endorser blocks in one slot, and both are passed on as the proof of
/// it. A third says nothing new.
const ANNOUNCEMENTS_PER_ELECTION: usize = 2;

/// What the runs of the two protocols share.
pub(crate) struct LeiosNet {
    pub(super) store: Arc<LeiosDb>,
    pub(super) shadow: Arc<HeaderShadow>,
    consensus: Arc<OuroborosPraos>,
    chain_db: Arc<SharedChainDb>,
    mempool: Arc<Mempool>,
    pub(super) fetch: Mutex<Fetch>,
    pub(super) log: serving::NotifyLog,
    /// The headers that announced in each election and were passed on, two at most, and how long
    /// after the start of the slot each was accepted.
    passed_on: Mutex<HashMap<Election, Vec<(Hash32, TimeDelta)>>>,
    /// Marked changed whenever one is added.
    accepted: tokio::sync::watch::Sender<()>,
    /// Something changed that a decision of [`Fetch`] depends on.
    changed: Notify,
    pub(super) votes: votes::Votes,
    /// The headers that came by ChainSync since our last final block.
    headers: Arc<Mutex<Headers>>,
    /// The stored blocks whose certificate was judged.
    judged: Mutex<HashSet<Hash32>>,
    /// The slot of our last final block, as [`Self::run`] last saw it. It can only be behind, so
    /// no peer is blamed too early.
    pub(super) last_final: AtomicU64,
    runs: AtomicU64,
}

impl LeiosNet {
    pub(crate) fn new(
        store: Arc<LeiosDb>,
        shadow: Arc<HeaderShadow>,
        consensus: Arc<OuroborosPraos>,
        chain_db: Arc<SharedChainDb>,
        mempool: Arc<Mempool>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            shadow,
            consensus,
            chain_db,
            mempool,
            fetch: Mutex::new(Fetch::new()),
            log: serving::NotifyLog::new(),
            passed_on: Mutex::default(),
            accepted: tokio::sync::watch::Sender::new(()),
            changed: Notify::new(),
            votes: votes::Votes::default(),
            headers: Arc::default(),
            judged: Mutex::default(),
            last_final: AtomicU64::new(0),
            runs: AtomicU64::new(1),
        })
    }

    /// Decides what to fetch, and verifies the certificates of stored blocks. Never ends.
    pub(crate) async fn run(self: Arc<Self>) {
        tokio::join!(self.decide_as_it_changes(), self.judge_as_they_come());
    }

    async fn decide_as_it_changes(&self) {
        let every = |period| {
            let mut ticks = tokio::time::interval(period);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticks
        };
        let (mut prune, mut retry) = (every(PRUNE_EVERY), every(RETRY_EVERY));
        loop {
            tokio::select! {
                _ = prune.tick() => {
                    self.log.prune(Utc::now());
                    self.votes.prune_votes(Utc::now());
                    let tip = self.chain_db.read().await.get_immutable_tip_point();
                    let slot = tip.and_then(|tip| tip.slot()).unwrap_or(SlotNo(0));
                    if self.last_final.swap(slot.0, Ordering::Relaxed) == slot.0 {
                        continue;
                    }
                    self.fetch.lock().prune(slot);
                    self.headers.lock().prune(slot);
                    self.votes.prune_certificates(slot);
                    self.passed_on.lock().retain(|election, _| election.slot >= slot);
                }
                _ = retry.tick() => self.fetch.lock().ask_again(),
                () = self.changed.notified() => {}
            }
            let voting = self.voting(Utc::now()).await;
            let limits_at = |slot| self.limits_at(slot);
            self.fetch.lock().decide(limits_at, voting);
            tokio::time::sleep(DECIDE_EVERY).await;
        }
    }

    /// The slot at `time`, and how many slots after an announcement a block can certify it at the
    /// earliest (`minCertificationSlot`). `None` while our chain is too old to tell.
    pub(super) async fn voting(&self, time: DateTime<Utc>) -> Option<(SlotNo, u64)> {
        let now = self.slot_at(time).await?;
        let limits = self.limits_at(now.slot)?;
        // `3 * L_hdr + L_vote + L_diff`
        let period =
            3 * limits.announcement_period_ms + limits.vote_period_ms + limits.diffusion_period_ms;
        let slot_length = (now.time_in_slot_pico + now.time_left_pico) / 1_000_000_000;
        Some((now.slot, period.div_ceil((slot_length as u64).max(1))))
    }

    fn last_final(&self) -> SlotNo {
        SlotNo(self.last_final.load(Ordering::Relaxed))
    }

    /// What an endorser block that is announced at `slot` is held to. `None` past the range of a
    /// forecast from our last final block, and before Dijkstra.
    pub(super) fn limits_at(&self, slot: SlotNo) -> Option<EndorserBlockLimits> {
        self.shadow.endorser_block_limits(slot)
    }

    pub(in crate::node) async fn slot_at(&self, time: DateTime<Utc>) -> Option<SlotAtTime> {
        let times = self.shadow.slot_times()?;
        let summary = times.era_history.read().await;
        let summary = summary.summary_at_tip(self.shadow.oldest_slot());
        summary.wallclock_to_slot(time, &times.system_start).ok()
    }

    /// `hasAnnouncement`: whether we passed on what the block with this header announces.
    fn has_passed_on(&self, slot: SlotNo, header: Hash32) -> bool {
        self.accepted_after(slot, header).is_some()
    }

    /// `acceptedAnnouncementAge`: how long after the start of the slot the announcement by this
    /// header was accepted.
    fn accepted_after(&self, slot: SlotNo, header: Hash32) -> Option<TimeDelta> {
        let passed_on = self.passed_on.lock();
        let at_slot = passed_on.iter().filter(|(by, _)| by.slot == slot);
        let mut headers = at_slot.flat_map(|(_, headers)| headers);
        headers
            .find(|(known, _)| *known == header)
            .map(|(_, age)| *age)
    }

    /// The same, once it is accepted.
    async fn is_accepted(&self, slot: SlotNo, header: Hash32) -> TimeDelta {
        let mut accepted = self.accepted.subscribe();
        loop {
            accepted.borrow_and_update();
            if let Some(age) = self.accepted_after(slot, header) {
                return age;
            }
            // The sender is in `self`.
            let _ = accepted.changed().await;
        }
    }

    /// `isEquivocated`: whether the pool of this header announced by another one too in this slot.
    fn is_equivocated(&self, slot: SlotNo, header: Hash32) -> bool {
        let passed_on = self.passed_on.lock();
        let mut at_slot = passed_on.iter().filter(|(by, _)| by.slot == slot);
        at_slot.any(|(_, headers)| {
            headers.len() > 1 && headers.iter().any(|(known, _)| *known == header)
        })
    }

    pub(in crate::node) async fn onset_of(&self, slot: SlotNo) -> Option<DateTime<Utc>> {
        let times = self.shadow.slot_times()?;
        let summary = times.era_history.read().await;
        let summary = summary.summary_at_tip(self.shadow.oldest_slot());
        summary.slot_to_wallclock(slot, &times.system_start).ok()
    }

    /// A valid certificate of a stored block names this endorser block: a quorum of the stake
    /// voted for it. The block is not selected before we have it.
    pub(crate) fn certified(&self, point: LeiosPoint) {
        self.store.certify(point);
        let complete = self.store.is_complete(point);
        self.fetch.lock().certified(point, complete);
        self.changed.notify_one();
    }

    /// A header that passed every check announces this endorser block. It came `age` after the
    /// start of its slot, `onset`.
    pub(in crate::node) fn announced(
        &self,
        announced: &Announced,
        header: &[u8],
        onset: DateTime<Utc>,
        age: TimeDelta,
    ) {
        if announced.election.slot >= self.last_final() {
            let mut passed_on = self.passed_on.lock();
            let headers = passed_on.entry(announced.election).or_default();
            let is_known = headers.iter().any(|(known, _)| *known == announced.header);
            if headers.len() < ANNOUNCEMENTS_PER_ELECTION && !is_known {
                headers.push((announced.header, age));
                self.log.announcement(announced.point(), header, onset);
                self.accepted.send_replace(());
            }
        }
        let complete = self.store.is_complete(announced.point());
        let mut fetch = self.fetch.lock();
        fetch.announced(announced.election, announced.hash, complete);
        drop(fetch);
        self.changed.notify_one();
    }

    /// One run of the hot protocols with a peer. It ends when the last of its parts is dropped.
    pub(crate) fn start_peer(self: &Arc<Self>) -> (Arc<LeiosPeer>, mpsc::Receiver<Request>) {
        let run = self.runs.fetch_add(1, Ordering::Relaxed);
        let (ask, requests) = mpsc::channel(UNSENT_REQUESTS);
        self.fetch.lock().add_peer(run, ask);
        let net = Arc::clone(self);
        let certified = Mutex::default();
        let peer = LeiosPeer {
            net,
            run,
            certified,
        };
        (Arc::new(peer), requests)
    }
}

/// One run of the hot protocols with a peer: its ChainSync, LeiosNotify and LeiosFetch clients.
pub(crate) struct LeiosPeer {
    net: Arc<LeiosNet>,
    pub(super) run: Run,
    /// The endorser blocks that the headers of its ChainSync claim to be certified.
    certified: Mutex<HashMap<Election, Hash32>>,
}

impl Drop for LeiosPeer {
    fn drop(&mut self) {
        self.net.fetch.lock().remove_peer(self.run);
        self.net.changed.notify_one();
    }
}

impl LeiosPeer {
    /// The LeiosNotify client, until `stop`.
    pub(crate) async fn run_notify(
        self: &Arc<Self>,
        channel: &mut dugite_network::MuxChannel,
        stop: &CancellationToken,
    ) -> Result<(), ProtocolError> {
        let mut handler = notified::Notified::new(Arc::clone(self));
        leios_notify::client::run(channel, &mut handler, stop).await
    }

    /// The LeiosFetch client, until `stop`.
    pub(crate) async fn run_fetch(
        self: &Arc<Self>,
        channel: &mut dugite_network::MuxChannel,
        requests: &mut mpsc::Receiver<Request>,
        stop: &CancellationToken,
    ) -> Result<(), ProtocolError> {
        let mut handler = fetching::Fetching::new(Arc::clone(self));
        leios_fetch::client::run(channel, requests, &mut handler, stop).await
    }
}

impl LeiosNet {
    /// Waits until a forecast from our last final block reaches the present: before that, no
    /// announcement can be judged, and a peer would be blamed for it.
    async fn reaches_the_present(&self) {
        let mut changes = self.shadow.changes();
        loop {
            changes.borrow_and_update();
            let now = self.slot_at(Utc::now()).await;
            if now.is_some_and(|now| self.limits_at(now.slot).is_some()) {
                return;
            }
            debug!("LeiosNotify waits until our chain is near the present");
            tokio::select! {
                _ = changes.changed() => {}
                () = tokio::time::sleep(Duration::from_secs(10)) => {}
            }
        }
    }
}

/// The endorser block that the last header of a peer's chain announces, for the next one, which
/// can certify it. One for each ChainSync client.
#[derive(Default)]
pub(crate) struct Predecessor {
    at: Option<Hash32>,
    announced: Option<Arc<Announced>>,
    /// From the first header on that came after the hard fork.
    chain: Option<headers::Chain>,
}

#[derive(Debug)]
pub(in crate::node) struct Announced {
    /// The hash of the header that announces it.
    pub(in crate::node) header: Hash32,
    pub(in crate::node) election: Election,
    pub(in crate::node) hash: Hash32,
    pub(in crate::node) size: u32,
}

impl Announced {
    fn by(header: &BlockHeader) -> Option<Self> {
        let announcement = header.leios.as_deref()?.eb_announcement?;
        Some(Self {
            header: header.header_hash,
            election: Election {
                slot: header.slot,
                pool: blake2b_224(&header.issuer_vkey),
            },
            hash: announcement.hash,
            size: announcement.size,
        })
    }

    fn point(&self) -> LeiosPoint {
        LeiosPoint {
            slot: self.election.slot,
            hash: self.hash,
        }
    }
}

impl LeiosNet {
    /// A header that came by ChainSync has passed: `wrapped`, as it came. If it certifies the
    /// endorser block that its predecessor announces, the peer has that one with all
    /// transactions: it has the block, and no node has a block without them. `peer` is `None`
    /// below NodeToNodeV_16. The error is what the peer did wrong.
    pub(crate) async fn header_passed(
        &self,
        peer: Option<&LeiosPeer>,
        before: &mut Predecessor,
        arrived: &WireHeader,
        wrapped: &[u8],
    ) -> Result<(), String> {
        let Some(header) = &arrived.header else {
            return Ok(());
        };
        let leios = header.leios.as_deref();
        let mut claims = None;
        if leios.is_some_and(|leios| leios.contains_leios_cert) {
            if before.at != Some(header.prev_hash) {
                before.announced = self.announced_by(header.prev_hash).await;
            }
            claims = before.announced.as_deref().map(|announced| Claim {
                election: announced.election,
                hash: announced.hash,
                size: announced.size,
                limits: self
                    .shadow
                    .own_endorser_block_limits(announced.election.slot),
            });
            if let (Some(claim), Some(peer)) = (&claims, peer) {
                self.offered_by_claim(peer, claim)?;
            }
        }
        before.at = Some(header.header_hash);
        before.announced = Announced::by(header).map(Arc::new);
        if leios.is_some() {
            let by = Election {
                slot: header.slot,
                pool: blake2b_224(&header.issuer_vkey),
            };
            let announces = before.announced.clone();
            let new = || headers::Chain::new(Arc::clone(&self.headers));
            let chain = before.chain.get_or_insert_with(new);
            let after = (header.prev_hash, self.last_final());
            chain.push(after, by, header.header_hash, announces, claims);
        }
        if let Some(announced) = &before.announced {
            if let Some(onset) = self.onset_of(header.slot).await {
                self.announced(announced, wrapped, onset, Utc::now() - onset);
            }
        }
        Ok(())
    }

    /// The peer has said that it has these blocks, whose headers another peer sent us: a jump of
    /// Genesis (`recordLeiosJumpOffers`). So it has what they certify. The error is what the peer
    /// did wrong.
    pub(crate) fn jumped(
        &self,
        peer: &LeiosPeer,
        headers: impl Iterator<Item = Hash32>,
    ) -> Result<(), String> {
        let claims: Vec<Claim> = {
            let known = self.headers.lock();
            headers.filter_map(|hash| known.claimed_by(&hash)).collect()
        };
        for claim in &claims {
            self.offered_by_claim(peer, claim)?;
        }
        Ok(())
    }

    /// A header of the peer's chain claims that this endorser block is certified, so the peer
    /// offers it (`recordLeiosCertOffer`).
    fn offered_by_claim(&self, peer: &LeiosPeer, claim: &Claim) -> Result<(), String> {
        let point = claim.point();
        if point.slot < self.last_final() {
            return Ok(());
        }
        {
            let mut known = peer.certified.lock();
            known.retain(|election, _| election.slot >= self.last_final());
            match known.insert(claim.election, claim.hash) {
                Some(before) if before == claim.hash => return Ok(()),
                Some(_) => {
                    return Err(format!(
                        "its headers certify two endorser blocks of one pool in slot {}",
                        point.slot.0
                    ))
                }
                None => {}
            }
        }
        {
            let mut fetch = self.fetch.lock();
            fetch.offer_body(peer.run, point, claim.size, claim.limits);
            fetch.offer_transactions(peer.run, point);
        }
        self.changed.notify_one();
        Ok(())
    }
}

impl LeiosNet {
    /// Of a header that is not the last one that came from the peer: after a rollback, or where
    /// the peer's chain begins for us. That is a header that we have seen, or a block of ours.
    async fn announced_by(&self, hash: Hash32) -> Option<Arc<Announced>> {
        if let Some(announced) = self.headers.lock().announced_by(&hash) {
            return announced;
        }
        let block = self.chain_db.read().await.get_block(&hash).ok()??;
        let block = dugite_serialization::decode_block_minimal(&block).ok()?;
        Announced::by(&block.header).map(Arc::new)
    }
}
