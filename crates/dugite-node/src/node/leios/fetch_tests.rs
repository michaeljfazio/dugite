use super::*;
use dugite_primitives::hash::Hash28;

const LIMITS: EndorserBlockLimits = EndorserBlockLimits {
    max_references_size: 600_000,
    max_transactions_size: 12_000_000,
    max_transaction_size: 16_547,
    announcement_period_ms: 1_000,
    vote_period_ms: 4_000,
    diffusion_period_ms: 7_000,
};

fn point(slot: u64) -> LeiosPoint {
    LeiosPoint {
        slot: SlotNo(slot),
        hash: Hash32::from_bytes([slot as u8; 32]),
    }
}

fn election(slot: u64) -> Election {
    Election {
        slot: SlotNo(slot),
        pool: Hash28::from_bytes([1; 28]),
    }
}

/// `n` jobs of `bytes` each, one transaction a job.
fn jobs(n: usize, bytes: u64) -> Vec<Job> {
    let job = |index| Job {
        indices: vec![index],
        bytes,
    };
    (0..n).map(job).collect()
}

struct Net {
    fetch: Fetch,
    wires: BTreeMap<Run, mpsc::Receiver<Request>>,
}

impl Net {
    fn new(peers: u64) -> Self {
        let mut fetch = Fetch::new();
        let mut wires = BTreeMap::new();
        for run in 1..=peers {
            let (ask, wire) = mpsc::channel(1_000);
            fetch.add_peer(run, ask);
            wires.insert(run, wire);
        }
        Self { fetch, wires }
    }

    fn announce(&mut self, slot: u64) {
        let hash = point(slot).hash;
        self.fetch.announced(election(slot), hash, false);
    }

    fn certify(&mut self, slot: u64) {
        self.fetch.certified(point(slot), false);
    }

    fn decide(&mut self) {
        self.fetch.decide(|_| Some(LIMITS), Some((SlotNo(100), 20)));
    }

    /// The slots of the bodies, and how many transactions of which, asked of a peer.
    fn asked(&mut self, run: Run) -> Vec<(u64, usize)> {
        let wire = self.wires.get_mut(&run).unwrap();
        std::iter::from_fn(|| wire.try_recv().ok())
            .map(|request| match request {
                Request::Body(point) => (point.slot.0, 0),
                Request::Transactions(point, bitmap) => (point.slot.0, bitmap.count()),
            })
            .collect()
    }
}

#[test]
fn a_body_is_asked_once_of_each_peer_that_offers_it() {
    let mut net = Net::new(3);
    net.fetch.offer_body(1, point(90), 100, None);
    net.decide();
    assert_eq!(net.asked(1), [], "nothing has it in focus");
    net.announce(90);
    net.fetch.offer_body(2, point(90), 100, None);
    net.fetch.offer_transactions(3, point(90));
    for _ in 0..2 {
        net.decide();
    }
    assert_eq!(net.asked(1), [(90, 0)]);
    assert_eq!(net.asked(2), [(90, 0)]);
    assert_eq!(net.asked(3), [], "it does not offer the body");
}

/// The first announcement of an election decides, and a certificate adds what it names.
#[test]
fn an_election_has_one_endorser_block_in_focus() {
    let mut net = Net::new(1);
    net.announce(90);
    let other = LeiosPoint {
        slot: SlotNo(90),
        hash: Hash32::from_bytes([7; 32]),
    };
    net.fetch.announced(election(90), other.hash, false);
    net.fetch.offer_body(1, other, 100, None);
    net.decide();
    assert_eq!(net.asked(1), []);
    net.fetch.certified(other, false);
    net.decide();
    assert_eq!(net.asked(1), [(90, 0)]);
}

/// Certified ones, then those that can be voted on, then the newest of the others.
#[test]
fn the_order_of_the_requests() {
    let mut net = Net::new(1);
    for slot in [60, 70, 80, 90, 95] {
        net.announce(slot);
    }
    net.certify(30);
    net.certify(20);
    for slot in [95, 90, 80, 70, 60, 30, 20] {
        net.fetch.offer_body(1, point(slot), 100, None);
    }
    net.decide();
    let order: Vec<_> = net.asked(1).into_iter().map(|(slot, _)| slot).collect();
    assert_eq!(order, [20, 30, 80, 90, 95, 70, 60]);
}

#[test]
fn a_peer_owes_at_most_five_million_bytes() {
    let mut net = Net::new(2);
    net.announce(90);
    net.announce(91);
    net.fetch.offer_body(1, point(90), 5_000_000, None);
    net.fetch.offer_body(1, point(91), 1, None);
    net.fetch.offer_body(2, point(90), 5_000_001, None);
    net.fetch.offer_body(2, point(91), 1, None);
    net.decide();
    assert_eq!(net.asked(1), [(90, 0)], "full");
    assert_eq!(
        net.asked(2),
        [],
        "nothing takes the place of what does not fit"
    );
    assert!(matches!(net.fetch.replied(1), Some(Asked::Body { .. })));
    net.decide();
    assert_eq!(net.asked(1), [(91, 0)]);
}

/// (`peerBudget`: a limit for all peers would starve the honest ones.)
#[test]
fn peers_that_do_not_answer_take_nothing_from_the_others() {
    let mut net = Net::new(40);
    net.announce(90);
    for run in 1..=40 {
        net.fetch.offer_body(run, point(90), 5_000_000, None);
    }
    net.decide();
    let asked = (1..=40).filter(|run| !net.asked(*run).is_empty());
    assert_eq!(asked.count(), 40);
}

#[test]
fn what_could_not_be_stored_is_asked_for_again() {
    let mut net = Net::new(1);
    net.announce(90);
    net.fetch.offer_body(1, point(90), 9, None);
    net.fetch.offer_transactions(1, point(90));
    net.decide();
    assert_eq!(net.asked(1), [(90, 0)]);
    let body = net.fetch.replied(1).unwrap();
    net.fetch.not_stored(1, body, false);
    net.decide();
    assert_eq!(net.asked(1), [], "not at once");
    net.fetch.ask_again();
    net.decide();
    assert_eq!(net.asked(1), [(90, 0)]);
    net.fetch.replied(1).unwrap();
    net.fetch.has_body(point(90), jobs(2, 10));
    net.decide();
    assert_eq!(net.asked(1), [(90, 2)]);
    let both = net.fetch.replied(1).unwrap();
    net.fetch.not_stored(1, both, false);
    net.fetch.ask_again();
    net.decide();
    assert_eq!(net.asked(1), [(90, 2)]);
    net.fetch.ask_again();
    net.decide();
    assert_eq!(net.asked(1), [], "once");
}

/// Else a full store would make us load the same bytes for ever.
#[test]
fn what_had_no_room_is_asked_for_again_when_it_is_certified() {
    let mut net = Net::new(1);
    net.announce(90);
    net.fetch.offer_body(1, point(90), 9, None);
    net.decide();
    assert_eq!(net.asked(1), [(90, 0)]);
    let body = net.fetch.replied(1).unwrap();
    net.fetch.not_stored(1, body, true);
    net.fetch.ask_again();
    net.decide();
    assert_eq!(net.asked(1), []);
    net.fetch.certified(point(90), false);
    net.decide();
    assert_eq!(net.asked(1), [(90, 0)]);
}

/// The store deletes one without a certificate when it needs the room.
#[test]
fn a_certified_one_that_the_store_has_deleted_is_fetched_again() {
    for complete in [false, true] {
        let mut net = Net::new(1);
        net.announce(90);
        net.fetch.offer_body(1, point(90), 9, None);
        net.decide();
        assert_eq!(net.asked(1), [(90, 0)]);
        net.fetch.replied(1).unwrap();
        net.fetch.has_body(point(90), Vec::new());
        net.decide();
        assert_eq!(net.asked(1), [], "nothing is left to ask for");
        net.fetch.certified(point(90), complete);
        net.decide();
        let again: &[_] = if complete { &[] } else { &[(90, 0)] };
        assert_eq!(net.asked(1), again);
    }
}

/// The store has found a damaged one, long after it was certified and complete.
#[test]
fn a_certified_one_that_is_damaged_is_fetched_again() {
    let mut net = Net::new(1);
    net.certify(90);
    net.fetch.offer_body(1, point(90), 9, None);
    net.fetch.offer_transactions(1, point(90));
    for _ in 0..2 {
        net.decide();
        assert_eq!(net.asked(1), [(90, 0)]);
        // Said again while it is on its way.
        net.certify(90);
        net.decide();
        assert_eq!(net.asked(1), []);
        net.fetch.replied(1).unwrap();
        net.fetch.has_body(point(90), jobs(1, 5));
        net.decide();
        assert_eq!(net.asked(1), [(90, 1)]);
        net.certify(90);
        net.decide();
        assert_eq!(net.asked(1), []);
        let Some(Asked::Transactions { jobs, .. }) = net.fetch.replied(1) else {
            panic!("control");
        };
        assert!(net.fetch.has_transactions(point(90), &jobs));
        net.fetch.certified(point(90), true);
        net.decide();
        assert_eq!(net.asked(1), [], "it is complete");
        net.certify(90);
    }
}

/// Our chain is too old to tell whose votes can matter: `fetchPriorityTiers` has one tier then.
#[test]
fn while_we_sync_the_oldest_comes_first() {
    let mut net = Net::new(1);
    for slot in [3, 1, 2] {
        net.announce(slot);
        net.fetch.offer_body(1, point(slot), 9, None);
    }
    net.fetch.decide(|_| Some(LIMITS), None);
    assert_eq!(net.asked(1), [(1, 0), (2, 0), (3, 0)]);
}

/// No limits are known for a slot past our forecast: only a header of ChainSync brings its own.
#[test]
fn a_body_without_limits_is_not_asked_for() {
    let mut net = Net::new(2);
    net.certify(90);
    net.fetch.offer_body(1, point(90), 100, None);
    net.fetch.offer_body(2, point(90), 100, Some(LIMITS));
    net.fetch.decide(|_| None, None);
    assert_eq!(net.asked(1), []);
    assert_eq!(net.asked(2), [(90, 0)]);
}

/// Two peers get different jobs first, and then the other's, each job once.
#[test]
fn jobs_go_to_the_peers_that_offer_the_transactions() {
    let mut net = Net::new(3);
    net.announce(90);
    net.fetch.offer_body(3, point(90), 100, None);
    assert!(net.fetch.has_body(point(90), jobs(100, 60_000)));
    assert!(!net.fetch.has_body(point(90), jobs(1, 1)), "too late");
    net.fetch.offer_transactions(1, point(90));
    net.fetch.offer_transactions(2, point(90));
    net.decide();
    let asked = |net: &mut Net, run| -> usize {
        let requests = net.asked(run);
        assert!(requests.iter().all(|(_, count)| (1..=8).contains(count)));
        requests.iter().map(|(_, count)| count).sum()
    };
    assert_eq!(asked(&mut net, 1), 83);
    assert_eq!(asked(&mut net, 2), 83);
    assert_eq!(asked(&mut net, 3), 0);
    let Some(Progress::Body(pending)) = net.fetch.points.get(&point(90)) else {
        panic!("it has a body");
    };
    assert!(pending.values().all(|(_, runs)| !runs.is_empty()));

    // What one peer brings is not wanted of the other.
    let mut done = false;
    for run in [1, 2] {
        while let Some(Asked::Transactions { point, jobs }) = net.fetch.replied(run) {
            assert!(!done || net.fetch.pending(point, &jobs).is_empty());
            done |= net.fetch.has_transactions(point, &jobs);
        }
    }
    assert!(done);
    net.decide();
    assert_eq!(asked(&mut net, 1) + asked(&mut net, 2), 0);
    assert_eq!(net.fetch.peers[&1].bytes, 0);
}

/// The jobs of a peer that goes are the least requested ones again.
#[test]
fn a_peer_that_goes_leaves_its_jobs_to_others() {
    let mut net = Net::new(2);
    net.announce(90);
    net.fetch.has_body(point(90), jobs(10, 1_000));
    net.fetch.offer_transactions(1, point(90));
    net.decide();
    assert_eq!(net.asked(1), [(90, 10)]);
    net.fetch.remove_peer(1);
    let Some(Progress::Body(pending)) = net.fetch.points.get(&point(90)) else {
        panic!("it has a body");
    };
    assert!(pending.values().all(|(_, runs)| runs.is_empty()));
    net.fetch.offer_transactions(1, point(90));
    net.fetch.offer_transactions(2, point(90));
    net.decide();
    assert_eq!(net.asked(2), [(90, 10)]);
}

#[test]
fn what_is_older_than_our_last_final_block_is_forgotten() {
    let mut net = Net::new(1);
    for slot in [50, 60] {
        net.announce(slot);
        net.fetch.offer_body(1, point(slot), 100, None);
    }
    net.fetch.prune(SlotNo(60));
    net.fetch.offer_body(1, point(59), 100, None);
    net.announce(59);
    net.certify(58);
    net.decide();
    assert_eq!(net.asked(1), [(60, 0)]);
    assert!(!net.fetch.has_body(point(50), Vec::new()));
    assert_eq!(net.fetch.points.len(), 1);
    assert_eq!(net.fetch.announced.len() + net.fetch.certified.len(), 1);
}

/// One that is stored already is not fetched, and nothing of it announced again.
#[test]
fn a_stored_endorser_block_is_not_fetched() {
    let mut net = Net::new(1);
    net.fetch.announced(election(90), point(90).hash, true);
    net.fetch.offer_body(1, point(90), 100, None);
    net.fetch.offer_transactions(1, point(90));
    net.decide();
    assert_eq!(net.asked(1), []);
    assert!(!net.fetch.wants_body(point(90)));
    assert!(!net.fetch.has_transactions(point(90), &BTreeMap::new()));
}

#[test]
fn jobs_hold_64_kib_and_only_what_is_missing() {
    let reference = |size| EbReference {
        tx_hash: Hash32::ZERO,
        size,
    };
    let references: Vec<_> = [30_000, 30_000, 5_536, 1, 70_000, 5]
        .into_iter()
        .map(reference)
        .collect();
    let split = |missing: &[usize]| {
        let jobs = Job::split(&references, missing).into_iter();
        jobs.map(|job| (job.indices, job.bytes)).collect::<Vec<_>>()
    };
    assert_eq!(
        split(&[0, 1, 2, 3, 4, 5]),
        [
            (vec![0, 1, 2], 65_536),
            (vec![3], 1),
            (vec![4], 70_000),
            (vec![5], 5),
        ]
    );
    assert_eq!(split(&[0, 3, 5]), [(vec![0, 3, 5], 30_006)]);
    assert_eq!(split(&[]), []);
}
