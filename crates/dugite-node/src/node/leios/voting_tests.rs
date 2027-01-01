//! When this node votes on an endorser block, and when it does not.

use chrono::TimeDelta;
use dugite_ledger::state::EbAnnouncement;
use dugite_primitives::block::EbReferencesAnnouncement;
use dugite_primitives::hash::{Hash, Hash28};
use futures::FutureExt;

use tracing::instrument::WithSubscriber;

use super::*;
use crate::leios_headers::Election;
use crate::node::era_tag_tests::{pool_credentials, EPOCH_LENGTH};
use crate::node::forge_clock_tests::Capture;
use crate::node::forging_control::ForgingControl;
use crate::node::leios::voting::{make_ready, NotVoted, Voter};
use crate::node::visible_chain::OurTip;

/// A node with the key of the only seat, or with one that has none.
struct Voting {
    h: Harness,
    net: Arc<LeiosNet>,
    forging: Arc<ForgingControl>,
    voter: Option<tokio::task::JoinHandle<()>>,
    log: Capture,
}

const HEADER: Hash32 = Hash([0xaa; 32]);
const TWIN: Hash32 = Hash([0xbb; 32]);
/// Within the 1 s that an announcement has.
const IN_TIME: i64 = 900;

fn forging(seed: [u8; 32]) -> Arc<ForgingControl> {
    let (mut credentials, _) = pool_credentials();
    let key = leios::VotingKey::from_secret(&leios::secret_of_seed(&seed)).unwrap();
    credentials.voting_keys = vec![key];
    let metrics = Arc::new(crate::metrics::NodeMetrics::new());
    Arc::new(ForgingControl::new(Some(credentials), metrics))
}

impl Voting {
    async fn new(seed: [u8; 32]) -> Self {
        let (h, net) = net(100).await;
        Self {
            h,
            net,
            forging: forging(seed),
            voter: None,
            log: Capture::default(),
        }
    }

    fn start(&mut self) {
        let ledgers = self.h.node.visible_chain.ledgers();
        let tip = self.h.node.visible_chain.our_tip();
        let voter = Voter::new(
            Arc::clone(&self.net),
            ledgers,
            tip,
            Arc::clone(&self.forging),
        );
        crate::test_log::keep_callsites_live();
        let log = tracing_subscriber::fmt()
            .with_writer(self.log.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .finish();
        let mut run = Box::pin(voter.run().with_subscriber(log));
        // It has looked at what is stored before the test goes on: that is not voted on.
        assert!(run.as_mut().now_or_never().is_none(), "the voter goes on");
        self.voter = Some(tokio::spawn(run));
    }

    /// The slot that began this many seconds ago, and a part of one.
    async fn slot_ago(&self, seconds: u64) -> SlotNo {
        let now = self.net.slot_at(Utc::now()).await.unwrap();
        SlotNo(now.slot.0 - seconds)
    }

    fn stored(&self, slot: SlotNo, of: Announced) -> LeiosPoint {
        let (body, transactions) = of.endorser_block();
        let hash = of.announcement().hash;
        let point = LeiosPoint { slot, hash };
        let _ = self.net.store.put_body(point, &body).unwrap();
        for (i, tx) in transactions.iter().enumerate() {
            let put = self.net.store.put_transactions(point, &[(i, tx)]);
            let _ = put.unwrap();
        }
        assert!(self.net.store.is_complete(point), "control");
        point
    }

    /// The ledger's tip becomes a block in this slot with this announcement.
    async fn tip(&self, slot: SlotNo, header_hash: Hash32, of: Announced) {
        let announcement: EbReferencesAnnouncement = of.announcement();
        let mut ls = self.h.node.ledger_state.write().await;
        ls.tip.point = Point::Specific(slot, header_hash);
        ls.last_eb_announcement = Some(EbAnnouncement {
            announcement,
            issuer: self.h.creds.pool_id,
            slot,
            header_hash,
            is_applied: false,
        });
        drop(ls);
        if self.h.node.switching_fork.is_under_way() {
            let ls = self.h.node.ledger_state.read().await;
            self.h.node.publish_header_states(&ls);
        } else {
            self.shown().await;
        }
    }

    /// The ledger is at a tip of ours: `Node::show_applied_chain`, for blocks that are not stored.
    async fn shown(&self) {
        let ls = self.h.node.ledger_state.read().await;
        self.h.node.publish_header_states(&ls);
        self.h.node.visible_chain.show_tip(OurTip::of(&ls));
        drop(ls);
        self.h.node.copy_ledger_for_forger().await;
    }

    /// A fork switch begins, as far as others see it.
    fn switch_begins(&self) {
        self.h.node.switching_fork.begin();
    }

    async fn switch_ends(&self) {
        self.h.node.switching_fork.end();
        self.shown().await;
    }

    /// The announcement is accepted `ms` after the start of its slot.
    async fn accepted(&self, slot: SlotNo, header: Hash32, of: Announced, ms: i64) {
        let pool = self.h.creds.pool_id;
        self.accepted_from(pool, slot, header, of, ms).await;
    }

    async fn accepted_from(
        &self,
        pool: Hash28,
        slot: SlotNo,
        header: Hash32,
        of: Announced,
        ms: i64,
    ) {
        let announcement = of.announcement();
        let announced = crate::leios_headers::Announced {
            header,
            election: Election { slot, pool },
            hash: announcement.hash,
            size: announcement.size,
        };
        let onset = self.net.onset_of(slot).await.unwrap();
        let age = TimeDelta::milliseconds(ms);
        self.net.announced(&announced, &[], onset, age);
    }

    /// All that it takes for a vote.
    async fn all_for(&self, slot: SlotNo, header: Hash32) -> LeiosPoint {
        let of = Announced::Payments;
        self.accepted(slot, header, of, IN_TIME).await;
        self.tip(slot, header, of).await;
        self.stored(slot, of)
    }

    async fn votes(&self) -> Vec<LeiosVote> {
        let told = told(&self.net).await.into_iter();
        let votes = told.filter_map(|told| match told {
            Notification::Votes(votes) => Some(votes),
            _ => None,
        });
        votes.flatten().collect()
    }

    async fn wait_for_votes(&self, count: usize) -> Vec<LeiosVote> {
        for _ in 0..400 {
            let votes = self.votes().await;
            if votes.len() >= count {
                return votes;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("{count} votes were expected: {:?}", self.votes().await);
    }

    /// Time for the voter to see what has changed.
    async fn settled(&self) {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    async fn running(&self) {
        let voter = self.voter.as_ref().unwrap();
        // Past the end of the time to vote on what a test has announced.
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        assert!(!voter.is_finished(), "the voter goes on");
    }

    async fn onset(&self, slot: SlotNo) -> chrono::DateTime<Utc> {
        self.net.onset_of(slot).await.unwrap()
    }

    async fn ready(&self, slot: SlotNo, header: Hash32, of: Announced) -> Result<(), NotVoted> {
        let hash = of.announcement().hash;
        let announcing = (LeiosPoint { slot, hash }, header);
        let ledgers = self.h.node.visible_chain.ledgers();
        let from = self.onset(slot).await + TimeDelta::seconds(3);
        make_ready(Arc::clone(&self.net), ledgers, announcing, 1_000, from).await
    }
}

/// The vote of our seat, from 3 s after the start of the slot, on the header that announces. The
/// other nodes accept it, and the only seat makes a certificate of it.
#[tokio::test(flavor = "multi_thread")]
async fn we_vote_for_what_our_tip_announces() {
    let mut v = Voting::new(VOTER).await;
    v.start();
    let slot = v.slot_ago(1).await;
    v.all_for(slot, HEADER).await;
    let votes = v.wait_for_votes(1).await;
    assert!(Utc::now() >= v.onset(slot).await + TimeDelta::seconds(3));
    let signature = leios::sign(&leios::secret_of_seed(&VOTER), HEADER.as_ref()).unwrap();
    let vote = LeiosVote {
        announcing_block: HEADER,
        seat: 0,
        signature,
    };
    assert_eq!(votes, [vote]);
    let judge = v.net.shadow.certificate_judge(slot).unwrap();
    // It is made after the vote is passed on.
    let certificate = async {
        loop {
            if let Some(made) = v.net.votes.certificate(&HEADER) {
                break made;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    let certificate = tokio::time::timeout(std::time::Duration::from_secs(20), certificate).await;
    let certificate = certificate.expect("the whole stake");
    assert_eq!(judge(&HEADER, &certificate), Ok(()));

    // After a switch to a fork: neither for the twin in the same slot, nor in an earlier slot.
    v.tip(slot, TWIN, Announced::Payments).await;
    v.accepted(slot, TWIN, Announced::Payments, IN_TIME).await;
    let before = SlotNo(slot.0 - 1);
    v.all_for(before, TWIN).await;
    v.settled().await;
    // Nor for another endorser block of another pool in the same slot.
    let (of, other) = (Announced::Payment, Hash::<32>([0xdd; 32]));
    let pool = Hash28::from_bytes([0x0d; 28]);
    v.accepted_from(pool, slot, other, of, IN_TIME).await;
    v.tip(slot, other, of).await;
    v.stored(slot, of);
    v.settled().await;
    // But in a later one.
    let after = SlotNo(slot.0 + 1);
    let later = Hash32::from_bytes([0xcc; 32]);
    v.all_for(after, later).await;
    let votes = v.wait_for_votes(2).await;
    assert_eq!(votes[1].announcing_block, later);
    v.running().await;
    assert_eq!(v.votes().await.len(), 2);
    assert_eq!(v.log.lines_with("WARN"), [""; 0]);
}

/// What was complete before the start is not voted on, as in cardano-node. That is all that keeps
/// a node from a second vote after a restart.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_from_before_the_start_is_voted_on() {
    let mut v = Voting::new(VOTER).await;
    let slot = v.slot_ago(1).await;
    v.all_for(slot, HEADER).await;
    v.start();
    v.settled().await;
    // Another one becomes complete, and the voter looks at what is.
    v.stored(SlotNo(slot.0 - 1), Announced::Payment);
    v.running().await;
    assert_eq!(v.votes().await, []);
}

/// A key without a seat, and a node without a key until a SIGHUP brings one.
#[tokio::test(flavor = "multi_thread")]
async fn without_a_seat_there_is_no_vote() {
    let mut v = Voting::new([0x17; 32]).await;
    v.start();
    let slot = v.slot_ago(1).await;
    v.all_for(slot, HEADER).await;
    v.running().await;
    assert_eq!(v.votes().await, []);
    assert_eq!(v.log.lines_with("none of our keys has a seat").len(), 1);
    assert_eq!(v.log.lines_with("WARN"), [""; 0]);

    // Without a key.
    v.forging.replace(None).await;
    let slot = v.slot_ago(1).await;
    v.all_for(slot, HEADER).await;
    v.settled().await;
    assert_eq!(v.log.lines_with("").len(), 1);
    // To the next slot.
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    let (mut credentials, _) = pool_credentials();
    let key = leios::VotingKey::from_secret(&leios::secret_of_seed(&VOTER)).unwrap();
    credentials.voting_keys = vec![key];
    v.forging.replace(Some(credentials)).await;
    let slot = v.slot_ago(1).await;
    v.all_for(slot, TWIN).await;
    assert_eq!(v.wait_for_votes(1).await[0].announcing_block, TWIN);
}

/// While the node is behind, the time to vote on what its tip announces is over.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_is_behind_does_not_vote() {
    let mut v = Voting::new(VOTER).await;
    v.start();
    // The votes of others on the second one would still be passed on.
    for (ended, ago, header) in [(1, 30, HEADER), (2, 9, TWIN)] {
        let slot = v.slot_ago(ago).await;
        v.all_for(slot, header).await;
        while v.log.lines_with("time to vote ended").len() < ended {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(v.votes().await, []);
    }
    assert_eq!(v.log.lines_with("time to vote ended").len(), 2);
    assert_eq!(v.log.lines_with("WARN"), [""; 0]);
    // Nor for what the tip does not announce, nor without the announcement.
    let slot = v.slot_ago(1).await;
    v.stored(slot, Announced::Payments);
    v.tip(slot, TWIN, Announced::Payments).await;
    v.running().await;
    assert_eq!(v.votes().await, []);
}

/// The reasons that come out of the judging, each alone.
#[tokio::test(flavor = "multi_thread")]
async fn what_rules_a_vote_out() {
    let v = Voting::new(VOTER).await;
    let of = Announced::Payments;
    let slot = v.slot_ago(10).await;
    v.stored(slot, of);
    v.tip(slot, HEADER, of).await;
    v.accepted(slot, HEADER, of, 1_000).await;
    assert_eq!(v.ready(slot, HEADER, of).await, Ok(()), "control: 1 s");

    v.accepted(slot, TWIN, of, IN_TIME).await;
    let equivocated = Err(NotVoted::Equivocated);
    assert_eq!(v.ready(slot, HEADER, of).await, equivocated);
    assert_eq!(v.ready(slot, TWIN, of).await, equivocated);

    let slot = SlotNo(slot.0 + 1);
    v.accepted(slot, HEADER, of, 1_001).await;
    let late = Err(NotVoted::AnnouncedLate(TimeDelta::milliseconds(1_001)));
    assert_eq!(v.ready(slot, HEADER, of).await, late);

    let slot = SlotNo(slot.0 + 1);
    v.accepted(slot, HEADER, of, IN_TIME).await;
    v.tip(slot, HEADER, of).await;
    assert_eq!(v.ready(slot, HEADER, of).await, Err(NotVoted::NotStored));
    v.stored(slot, of);
    // What the first one spends is gone.
    let mut ls = v.h.node.ledger_state.write().await;
    let output = ls.utxo.utxo_set.remove(&funds()).expect("control");
    drop(ls);
    v.h.node.copy_ledger_for_forger().await;
    let invalid = v.ready(slot, HEADER, of).await;
    assert!(
        matches!(&invalid, Err(NotVoted::Invalid(why)) if why.contains("BadInputsUTxO")),
        "{invalid:?}"
    );
    let mut ls = v.h.node.ledger_state.write().await;
    ls.utxo.utxo_set.insert(funds(), output);
    drop(ls);
    v.h.node.copy_ledger_for_forger().await;
    assert_eq!(v.ready(slot, HEADER, of).await, Ok(()));
    let ls = v.h.node.ledger_state.read().await;
    assert!(ls.utxo.utxo_set.contains(&funds()), "nothing is applied");
    drop(ls);

    let slot = SlotNo(slot.0 + 1);
    let of = Announced::Garbage;
    v.accepted(slot, HEADER, of, IN_TIME).await;
    v.tip(slot, HEADER, of).await;
    v.stored(slot, of);
    let garbage = v.ready(slot, HEADER, of).await;
    assert!(matches!(garbage, Err(NotVoted::Invalid(_))), "{garbage:?}");
}

/// A second announcement that comes while the node waits for the time to vote.
#[tokio::test(flavor = "multi_thread")]
async fn an_equivocation_until_the_time_to_vote_counts() {
    let v = Voting::new(VOTER).await;
    let of = Announced::Payments;
    let slot = v.slot_ago(0).await;
    v.all_for(slot, HEADER).await;
    let twin = async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        v.accepted(slot, TWIN, of, 1_500).await;
    };
    let (ready, ()) = tokio::join!(v.ready(slot, HEADER, of), twin);
    assert_eq!(ready, Err(NotVoted::Equivocated));
}

/// The ledger is free while an endorser block is judged, and nothing is ready once the tip has
/// moved.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_ready_for_another_tip() {
    let v = Voting::new(VOTER).await;
    let of = Announced::Payments;
    let slot = v.slot_ago(10).await;
    v.stored(slot, of);
    v.accepted(slot, HEADER, of, IN_TIME).await;
    v.tip(slot, TWIN, of).await;
    let second = std::time::Duration::from_secs(1);
    let ready = tokio::time::timeout(second, v.ready(slot, HEADER, of)).await;
    assert!(ready.is_err(), "{ready:?}");
    v.tip(slot, HEADER, of).await;
    assert_eq!(v.ready(slot, HEADER, of).await, Ok(()));
}

/// The ledger moves block by block in a fork switch, and may come back: only where it ends is the
/// tip of our chain (`getCurrentChain` changes once the whole candidate is valid).
#[tokio::test(flavor = "multi_thread")]
async fn the_ledger_on_its_way_in_a_switch_is_not_our_tip() {
    let mut v = Voting::new(VOTER).await;
    v.start();
    let slot = v.slot_ago(1).await;
    let of = Announced::Payments;
    // What the chain that turns out to be bad announces, in a later slot.
    let (on_the_way, other) = (SlotNo(slot.0 + 1), Announced::Payment);
    v.stored(on_the_way, other);
    let pool = Hash28::from_bytes([0x0d; 28]);
    v.accepted_from(pool, on_the_way, TWIN, other, 0).await;
    // Ours is complete before the switch, and accepted during it.
    v.tip(slot, HEADER, of).await;
    v.stored(slot, of);
    v.settled().await;
    v.switch_begins();
    v.tip(on_the_way, TWIN, other).await;
    v.settled().await;
    v.accepted(slot, HEADER, of, IN_TIME).await;
    v.settled().await;
    v.tip(slot, HEADER, of).await;
    v.settled().await;
    v.switch_ends().await;
    assert_eq!(v.wait_for_votes(1).await[0].announcing_block, HEADER);
    v.running().await;
    assert_eq!(v.votes().await.len(), 1);
}

/// While a fork switch has rolled the ledger back, peers still see our tip, and what it
/// announces is voted on.
#[tokio::test(flavor = "multi_thread")]
async fn a_ledger_that_was_rolled_back_does_not_hold_a_vote_up() {
    let mut v = Voting::new(VOTER).await;
    let slot = v.slot_ago(1).await;
    let of = Announced::Payments;
    let before = v.h.node.ledger_state.read().await.tip.clone();
    v.tip(slot, HEADER, of).await;
    v.switch_begins();
    v.h.node.ledger_state.write().await.tip = before;
    v.start();
    v.stored(slot, of);
    v.accepted(slot, HEADER, of, IN_TIME).await;
    assert_eq!(v.wait_for_votes(1).await[0].announcing_block, HEADER);
}

/// The end of a switch wakes the voter: nothing else comes for what the new tip announces.
#[tokio::test(flavor = "multi_thread")]
async fn the_tip_that_a_switch_ends_at_is_voted_on() {
    let mut v = Voting::new(VOTER).await;
    v.start();
    v.switch_begins();
    let slot = v.slot_ago(3).await;
    v.all_for(slot, HEADER).await;
    v.settled().await;
    assert_eq!(v.votes().await, [], "not yet our tip");
    v.switch_ends().await;
    assert_eq!(v.wait_for_votes(1).await[0].announcing_block, HEADER);
}

/// The time to vote begins while the next block is being applied: our tip still announces.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_that_is_being_applied_does_not_hold_a_vote_up() {
    let mut v = Voting::new(VOTER).await;
    v.start();
    let slot = v.slot_ago(1).await;
    v.all_for(slot, HEADER).await;
    while v.log.lines_with("is valid").is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(v.votes().await, [], "control: too early");
    let mut applying = v.h.node.ledger_state.write().await;
    assert_eq!(v.wait_for_votes(1).await[0].announcing_block, HEADER);
    applying.tip.point = Point::Specific(SlotNo(slot.0 + 1), TWIN);
    drop(applying);
    v.shown().await;
    v.running().await;
}

/// A transaction that runs a script may not reach past the time that is known from our tip
/// (`validateEndorserBlock`, ouroboros-consensus 12.0.1 `Shelley/Ledger/Ledger.hs` L335-412, with
/// the `epochInfoLedger` of the state after the announcing block): the first epoch boundary at or
/// after the safe zone, `3k/f` slots after the tip. This one is invalid for its input too.
#[tokio::test(flavor = "multi_thread")]
async fn a_vote_looks_as_far_ahead_as_its_tip_allows() {
    let v = Voting::new(VOTER).await;
    let slot = v.slot_ago(10).await;
    let safe_zone = v.h.node.ledger_state.read().await.stability_window_3kf;
    assert_eq!(safe_zone, 240, "3 * 40 / 0.5");
    let horizon = (slot.0 + 1 + safe_zone).next_multiple_of(EPOCH_LENGTH);
    for (i, (before, is_past)) in [(horizon - 1, false), (horizon, true)].iter().enumerate() {
        let header = Hash32::from_bytes([i as u8 + 1; 32]);
        let of = Announced::RunsV4(*before);
        let slot = SlotNo(slot.0 + i as u64);
        assert!(
            slot.0 + 1 + safe_zone <= horizon,
            "control: the same horizon"
        );
        v.accepted(slot, header, of, IN_TIME).await;
        v.tip(slot, header, of).await;
        v.stored(slot, of);
        let Err(NotVoted::Invalid(why)) = v.ready(slot, header, of).await else {
            panic!("its input does not exist");
        };
        assert!(why.contains("BadInputsUTxO"), "{why}");
        assert_eq!(why.contains("OutsideForecast"), *is_past, "{before}: {why}");
    }
}
