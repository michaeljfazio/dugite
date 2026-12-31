//! What to fetch of which endorser block from which peer: `leiosFetchLogicIteration` and its
//! state `LeiosOutstanding` (ouroboros-consensus 12.0.1 `MiniProtocol/LeiosFetch/Decision.hs`,
//! `Jobs.hs`). No I/O and no waiting here.
//!
//! An endorser block is fetched only while an election has it in focus: the first one that the
//! election announces, or the one that a valid certificate names. Every peer that offers it is
//! asked, so one that does not answer holds nothing up: for the body at most once, and for the
//! transactions in jobs of [`JOB_BYTES`], the least requested one first.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use dugite_network::protocol::leios_fetch::client::Request;
use dugite_network::protocol::leios_fetch::{Bitmap, PEER_BYTES};
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::leios::{EbReference, EndorserBlockLimits, LeiosPoint};
use dugite_primitives::time::SlotNo;
use tokio::sync::mpsc;

/// `maxRequestBytesSize`: the transactions of one request.
const REQUEST_BYTES: u64 = 500_000;

/// `maxJobBytesSize`.
const JOB_BYTES: u64 = 64 * 1024;

/// One run of the hot protocols with a peer.
pub(crate) type Run = u64;

/// `ElectionId`: a slot and the pool that leads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Election {
    pub slot: SlotNo,
    pub pool: Hash28,
}

/// Transactions that are fetched together.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Job {
    /// Their places in the endorser block, ascending.
    pub indices: Vec<usize>,
    pub bytes: u64,
}

impl Job {
    /// The jobs for the transactions at the places `missing`, ascending.
    pub(crate) fn split(references: &[EbReference], missing: &[usize]) -> Vec<Self> {
        let mut jobs: Vec<Self> = Vec::new();
        for &index in missing {
            let bytes = u64::from(references[index].size);
            match jobs.last_mut() {
                Some(job) if job.bytes + bytes <= JOB_BYTES => {
                    job.indices.push(index);
                    job.bytes += bytes;
                }
                _ => jobs.push(Self {
                    indices: vec![index],
                    bytes,
                }),
            }
        }
        jobs
    }
}

/// What was asked of a peer, for its reply.
#[derive(Debug, Clone)]
pub(crate) enum Asked {
    Body {
        point: LeiosPoint,
        /// The size that the peer offered.
        size: u32,
        limits: EndorserBlockLimits,
    },
    Transactions {
        point: LeiosPoint,
        /// By their numbers.
        jobs: BTreeMap<usize, Arc<Job>>,
    },
}

impl Asked {
    fn point(&self) -> LeiosPoint {
        let (Self::Body { point, .. } | Self::Transactions { point, .. }) = self;
        *point
    }

    fn bytes(&self) -> u64 {
        match self {
            Self::Body { size, .. } => u64::from(*size),
            Self::Transactions { jobs, .. } => jobs.values().map(|job| job.bytes).sum(),
        }
    }
}

/// `EbFetchState`.
#[derive(Debug)]
enum Progress {
    NoBody,
    /// The jobs whose transactions are not stored, each with the runs it is requested of.
    Body(BTreeMap<usize, (Arc<Job>, HashSet<Run>)>),
}

/// What a peer offers of an endorser block.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Offer {
    /// The limits at the slot of the announcement, when the offer is a header of ChainSync: that
    /// chain can be past the range of our forecast.
    limits: Option<EndorserBlockLimits>,
    /// Its body, of this size.
    body: Option<u32>,
    transactions: bool,
}

struct Peer {
    /// What it offers and was not asked for.
    offers: BTreeMap<LeiosPoint, Offer>,
    /// All that it has offered.
    offered: BTreeMap<LeiosPoint, Offer>,
    requests: mpsc::Sender<Request>,
    /// The requests without a reply, in order.
    asked: VecDeque<Asked>,
    /// Their bytes.
    bytes: u64,
}

struct Unstored {
    run: Run,
    asked: Asked,
    /// There was no room for it. There is if a certificate names it, and not before.
    no_room: bool,
}

pub(crate) struct Fetch {
    peers: BTreeMap<Run, Peer>,
    /// The first endorser block that each election announced.
    announced: HashMap<Election, Hash32>,
    /// Those that a valid certificate names. Haskell lets it replace the one that the election
    /// announced; here both are fetched, if a pool announces two.
    certified: HashSet<LeiosPoint>,
    /// The endorser blocks that have been in focus.
    points: BTreeMap<LeiosPoint, Progress>,
    /// What came and could not be stored, with the run that sent it.
    unstored: Vec<Unstored>,
    /// Everything older is forgotten: the slot of our last final block.
    oldest: SlotNo,
    /// The run that is asked first next time.
    first: Run,
}

impl Fetch {
    pub(crate) fn new() -> Self {
        Self {
            peers: BTreeMap::new(),
            announced: HashMap::new(),
            certified: HashSet::new(),
            points: BTreeMap::new(),
            unstored: Vec::new(),
            oldest: SlotNo(0),
            first: 0,
        }
    }

    /// `requests` leads to the peer's LeiosFetch client, which sends them in order.
    pub(crate) fn add_peer(&mut self, run: Run, requests: mpsc::Sender<Request>) {
        let peer = Peer {
            offers: BTreeMap::new(),
            offered: BTreeMap::new(),
            requests,
            asked: VecDeque::new(),
            bytes: 0,
        };
        self.peers.insert(run, peer);
    }

    /// Its requests can go to other peers.
    pub(crate) fn remove_peer(&mut self, run: Run) {
        let Some(peer) = self.peers.remove(&run) else {
            return;
        };
        let unstored = std::mem::take(&mut self.unstored);
        let (gone, kept) = unstored.into_iter().partition(|other| other.run == run);
        self.unstored = kept;
        let gone: Vec<Unstored> = gone;
        gone.iter().for_each(|gone| self.release(run, &gone.asked));
        for asked in peer.asked {
            self.release(run, &asked);
        }
    }

    fn release(&mut self, run: Run, asked: &Asked) {
        let Asked::Transactions { point, jobs } = asked else {
            return;
        };
        let Some(Progress::Body(pending)) = self.points.get_mut(point) else {
            return;
        };
        for number in jobs.keys() {
            if let Some((_, runs)) = pending.get_mut(number) {
                runs.remove(&run);
            }
        }
    }

    pub(crate) fn offer_body(
        &mut self,
        run: Run,
        point: LeiosPoint,
        size: u32,
        limits: Option<EndorserBlockLimits>,
    ) {
        self.offer(run, point, |offer| {
            offer.body = Some(size);
            offer.limits = offer.limits.or(limits);
        });
    }

    pub(crate) fn offer_transactions(&mut self, run: Run, point: LeiosPoint) {
        self.offer(run, point, |offer| offer.transactions = true);
    }

    fn offer(&mut self, run: Run, point: LeiosPoint, change: impl Fn(&mut Offer)) {
        if point.slot < self.oldest {
            return;
        }
        if let Some(peer) = self.peers.get_mut(&run) {
            change(peer.offers.entry(point).or_default());
            change(peer.offered.entry(point).or_default());
        }
    }

    /// The first endorser block that an election announces is the one to fetch. `complete`: it is
    /// stored already.
    pub(crate) fn announced(&mut self, election: Election, hash: Hash32, complete: bool) {
        if election.slot >= self.oldest && !self.announced.contains_key(&election) {
            self.announced.insert(election, hash);
            let slot = election.slot;
            self.track(LeiosPoint { slot, hash }, complete);
        }
    }

    /// A valid certificate names this endorser block. The store can have deleted it since it was
    /// fetched, to make room, or have found it damaged, which it can at any time. Then it is
    /// fetched again.
    pub(crate) fn certified(&mut self, point: LeiosPoint, complete: bool) {
        if point.slot < self.oldest {
            return;
        }
        self.certified.insert(point);
        self.track(point, complete);
        let done = matches!(&self.points[&point], Progress::Body(jobs) if jobs.is_empty());
        if done && !complete {
            self.body_is_gone(point);
        }
        // There is room for it now.
        self.ask_again();
    }

    /// The store has no body of it any more. It is fetched again if it is certified.
    pub(crate) fn body_is_gone(&mut self, point: LeiosPoint) {
        let Some(progress) = self.points.get_mut(&point) else {
            return;
        };
        if !self.certified.contains(&point) {
            *progress = Progress::Body(BTreeMap::new());
            return;
        }
        *progress = Progress::NoBody;
        for peer in self.peers.values_mut() {
            if let Some(offered) = peer.offered.get(&point) {
                peer.offers.insert(point, *offered);
            }
        }
    }

    /// This came from the peer and could not be stored, which is not the peer's fault.
    pub(crate) fn not_stored(&mut self, run: Run, asked: Asked, no_room: bool) {
        self.unstored.push(Unstored {
            run,
            asked,
            no_room,
        });
    }

    /// What could not be stored can be asked for again, of the same peers.
    pub(crate) fn ask_again(&mut self) {
        for unstored in std::mem::take(&mut self.unstored) {
            let point = unstored.asked.point();
            if unstored.no_room && !self.certified.contains(&point) {
                self.unstored.push(unstored);
                continue;
            }
            self.release(unstored.run, &unstored.asked);
            if let Some(peer) = self.peers.get_mut(&unstored.run) {
                if let Some(offered) = peer.offered.get(&point) {
                    peer.offers.insert(point, *offered);
                }
            }
        }
    }

    fn track(&mut self, point: LeiosPoint, complete: bool) {
        let progress = self.points.entry(point);
        progress.or_insert_with(|| match complete {
            true => Progress::Body(BTreeMap::new()),
            false => Progress::NoBody,
        });
    }

    /// Forget what is older than our last final block.
    pub(crate) fn prune(&mut self, oldest: SlotNo) {
        if oldest <= self.oldest {
            return;
        }
        self.oldest = oldest;
        let first = LeiosPoint {
            slot: oldest,
            hash: Hash32::ZERO,
        };
        self.points = self.points.split_off(&first);
        self.announced.retain(|election, _| election.slot >= oldest);
        self.certified.retain(|point| point.slot >= oldest);
        self.unstored
            .retain(|unstored| unstored.asked.point().slot >= oldest);
        for peer in self.peers.values_mut() {
            peer.offers = peer.offers.split_off(&first);
            peer.offered = peer.offered.split_off(&first);
        }
    }

    #[cfg(test)]
    pub(crate) fn is_certified(&self, point: LeiosPoint) -> bool {
        self.certified.contains(&point)
    }

    /// How many bytes this peer owes us.
    #[cfg(test)]
    pub(crate) fn owed(&self, run: Run) -> u64 {
        self.peers[&run].bytes
    }

    /// What this peer's next reply answers.
    pub(crate) fn replied(&mut self, run: Run) -> Option<Asked> {
        let peer = self.peers.get_mut(&run)?;
        let asked = peer.asked.pop_front()?;
        peer.bytes -= asked.bytes();
        Some(asked)
    }

    /// Whether its body is still to come.
    pub(crate) fn wants_body(&self, point: LeiosPoint) -> bool {
        matches!(self.points.get(&point), Some(Progress::NoBody))
    }

    /// The body is stored and these transactions are not. Or it breaks a limit, and `jobs` is
    /// empty: nothing more is fetched for it. `false` if somebody else was first.
    pub(crate) fn has_body(&mut self, point: LeiosPoint, jobs: Vec<Job>) -> bool {
        match self.points.get_mut(&point) {
            Some(progress @ Progress::NoBody) => {
                let jobs = jobs.into_iter().enumerate();
                let jobs = jobs.map(|(number, job)| (number, (Arc::new(job), HashSet::new())));
                *progress = Progress::Body(jobs.collect());
                true
            }
            _ => false,
        }
    }

    /// Those of `jobs` whose transactions are not stored yet.
    pub(crate) fn pending(
        &self,
        point: LeiosPoint,
        jobs: &BTreeMap<usize, Arc<Job>>,
    ) -> Vec<Arc<Job>> {
        let Some(Progress::Body(pending)) = self.points.get(&point) else {
            return Vec::new();
        };
        let jobs = jobs
            .iter()
            .filter(|(number, job)| is_pending(pending, number, job));
        jobs.map(|(_, job)| Arc::clone(job)).collect()
    }

    /// The transactions of `jobs` are stored. Whether they were the last.
    pub(crate) fn has_transactions(
        &mut self,
        point: LeiosPoint,
        jobs: &BTreeMap<usize, Arc<Job>>,
    ) -> bool {
        let Some(Progress::Body(pending)) = self.points.get_mut(&point) else {
            return false;
        };
        let before = pending.len();
        for (number, job) in jobs {
            if is_pending(pending, number, job) {
                pending.remove(number);
            }
        }
        before > 0 && pending.is_empty()
    }

    /// Sends the requests that can be made now. `limits_at` are the limits of an announcement in
    /// a slot, `None` past the range of our forecast. `voting` is the slot of the clock and for how
    /// many slots after an announcement its votes can matter, `None` while our chain is too old to
    /// tell.
    pub(crate) fn decide(
        &mut self,
        limits_at: impl Fn(SlotNo) -> Option<EndorserBlockLimits>,
        voting: Option<(SlotNo, u64)>,
    ) {
        let runs = self.peers.range(self.first..).map(|(run, _)| *run);
        let runs: Vec<Run> = runs
            .chain(self.peers.range(..self.first).map(|(run, _)| *run))
            .collect();
        self.first = runs.get(1).copied().unwrap_or(0);
        for run in runs {
            for point in self.by_priority(run, voting) {
                if !self.ask(run, point, &limits_at) {
                    break;
                }
            }
        }
    }

    /// The offers of a peer that are in focus (`fetchPriorityTiers`): the certified ones, the
    /// oldest first; those whose votes can matter, the oldest first; the others, the newest first.
    fn by_priority(&self, run: Run, voting: Option<(SlotNo, u64)>) -> Vec<LeiosPoint> {
        let announced = self.announced.iter().map(|(election, hash)| LeiosPoint {
            slot: election.slot,
            hash: *hash,
        });
        let announced: HashSet<LeiosPoint> = announced.collect();
        let offers = self.peers[&run].offers.keys().filter_map(|point| {
            let certified = self.certified.contains(point);
            (certified || announced.contains(point)).then_some((*point, certified))
        });
        let mut offers: Vec<_> = offers.collect();
        offers.sort_by_key(|(point, certified)| {
            let slot = point.slot.0;
            let late = voting.is_some_and(|(now, slots)| slot.saturating_add(slots) < now.0);
            match (certified, late) {
                (true, _) => (0, slot),
                (false, false) => (1, slot),
                (false, true) => (2, u64::MAX - slot),
            }
        });
        offers.into_iter().map(|(point, _)| point).collect()
    }

    /// Asks this peer for what is left of the endorser block. `false` if something of it did not
    /// fit: nothing of a lower priority is asked for in its place.
    fn ask(
        &mut self,
        run: Run,
        point: LeiosPoint,
        limits_at: &impl Fn(SlotNo) -> Option<EndorserBlockLimits>,
    ) -> bool {
        let peer = self.peers.get_mut(&run).expect("a run of ours");
        let offer = peer.offers.get_mut(&point).expect("an offer of this peer");
        let fits = |bytes: u64, peer: u64| peer + bytes <= PEER_BYTES;
        let progress = self.points.get_mut(&point).expect("it is in focus");
        let jobs = match progress {
            Progress::NoBody => {
                let Some(size) = offer.body else {
                    return true;
                };
                let Some(limits) = offer.limits.or_else(|| limits_at(point.slot)) else {
                    return true;
                };
                if !fits(size.into(), peer.bytes) {
                    return false;
                }
                if peer.requests.try_send(Request::Body(point)).is_err() {
                    return false;
                }
                offer.body = None;
                peer.bytes += u64::from(size);
                peer.asked.push_back(Asked::Body {
                    point,
                    size,
                    limits,
                });
                return true;
            }
            Progress::Body(jobs) => jobs,
        };
        offer.body = None;
        if jobs.is_empty() {
            peer.offers.remove(&point);
            return true;
        }
        if !offer.transactions {
            return true;
        }
        loop {
            // One request: the least requested jobs first, one at random among equals.
            let mut candidates: Vec<_> = jobs
                .iter()
                .filter(|(_, (_, runs))| !runs.contains(&run))
                .map(|(number, (_, runs))| (runs.len(), rand::random::<u32>(), *number))
                .collect();
            if candidates.is_empty() {
                // Nothing is left to ask of this peer.
                peer.offers.remove(&point);
                return true;
            }
            candidates.sort_unstable();
            let mut picked = BTreeMap::new();
            let mut bytes = 0;
            let mut full = false;
            for (_, _, number) in candidates {
                let job = &jobs[&number].0;
                if !fits(bytes + job.bytes, peer.bytes) {
                    full = true;
                    break;
                }
                if bytes > 0 && bytes + job.bytes > REQUEST_BYTES {
                    break;
                }
                bytes += job.bytes;
                picked.insert(number, Arc::clone(job));
            }
            let indices = picked.values().flat_map(|job| job.indices.iter().copied());
            let Some(bitmap) = Bitmap::new(indices) else {
                return false;
            };
            let request = Request::Transactions(point, bitmap);
            if peer.requests.try_send(request).is_err() {
                return false;
            }
            for number in picked.keys() {
                jobs.get_mut(number).expect("a job of it").1.insert(run);
            }
            peer.bytes += bytes;
            peer.asked.push_back(Asked::Transactions {
                point,
                jobs: picked,
            });
            if full {
                return false;
            }
        }
    }
}

/// Whether it is this job. The numbers begin again when the body is fetched again.
fn is_pending(
    pending: &BTreeMap<usize, (Arc<Job>, HashSet<Run>)>,
    number: &usize,
    job: &Arc<Job>,
) -> bool {
    pending
        .get(number)
        .is_some_and(|(of_now, _)| Arc::ptr_eq(of_now, job))
}

#[cfg(test)]
#[path = "fetch_tests.rs"]
mod tests;
