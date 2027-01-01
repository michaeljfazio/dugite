//! The certificates in the blocks that we make.

use std::sync::atomic::AtomicBool;
use std::time::Duration;

use parking_lot::Mutex;

use super::own::{announced, bytes, hashes, Forging};
use super::*;
use crate::node::era_tag_tests::EPOCH_LENGTH;
use crate::node::leios::own::OwnEndorserBlock;

/// What the store has of the endorser block.
#[derive(Clone, Copy, PartialEq)]
enum Have {
    Nothing,
    /// The body and the first transaction.
    Part,
    All,
}

/// What is there when our block is prepared.
#[derive(Clone, Copy)]
struct Case {
    /// The tip, which announces an endorser block, has this slot or a later one.
    tip_from: u64,
    of: Announced,
    /// We had the votes for it.
    certificate: bool,
    have: Have,
    /// Our block comes so many slots after the tip, or a few more.
    after: u64,
}

const ALL: Case = Case {
    tip_from: 20,
    of: Announced::Payments,
    certificate: true,
    have: Have::All,
    after: GAP,
};

/// The pool has the two transactions of the endorser block, and one that spends the output of the
/// second.
async fn forging(case: Case) -> (Forging, Block) {
    let (mut h, net) = net(300).await;
    let first = *h.ledger_tip_point().await.hash().unwrap();
    let content = Content {
        announces: Some(case.of),
        ..PLAIN
    };
    let tip = h.next(case.tip_from, 2, first, content).await;
    let tip = h.deliver(&tip).await;
    assert_eq!(h.ledger_tip_point().await.hash(), Some(tip.hash()));
    match case.have {
        Have::Nothing => {}
        Have::Part => {
            let (body, transactions) = case.of.endorser_block();
            let (slot, hash) = (tip.slot(), case.of.announcement().hash);
            let point = LeiosPoint { slot, hash };
            let _ = net.store.put_body(point, &body).unwrap();
            let first = [(0, &transactions[0][..])];
            let _ = net.store.put_transactions(point, &first).unwrap();
        }
        Have::All => put(&net.store, tip.slot().0, case.of),
    }
    if case.certificate {
        let signature = leios::sign(&leios::secret_of_seed(&VOTER), tip.hash().as_ref());
        let certificate = LeiosCert {
            signers: vec![0x80],
            signature: signature.expect("signs").into(),
        };
        assert!(net.votes.keep(*tip.hash(), tip.slot(), certificate));
    }
    let from = tip.slot().0 + case.after;
    (Forging::of((h, net), from, |_| ()).await, tip)
}

fn has_certificate(block: &Block) -> bool {
    let header = block.header.leios.as_ref().unwrap().contains_leios_cert;
    let body = block.dijkstra.as_ref().unwrap().leios.is_some();
    assert_eq!(header, body);
    body
}

/// Our own ledger takes the block, in the way that a peer's comes.
async fn adopted(f: &mut Forging, block: &Block) {
    let block = f.h.deliver(&bytes(block)).await;
    assert_eq!(f.h.ledger_tip_point().await.hash(), Some(block.hash()));
}

async fn has_output(f: &Forging, of: usize) -> bool {
    let ledger = f.h.node.ledger_state.read().await;
    ledger.utxo.utxo_set.contains(&output_of(&f.pooled[of]))
}

/// The block has no transactions of its own. What the mempool has beside those of the certified
/// endorser block goes into the next one, judged on the ledger after the certified one.
#[tokio::test(flavor = "multi_thread")]
async fn our_block_certifies_what_its_predecessor_announces() {
    let (mut f, tip) = forging(ALL).await;
    let block = f.forge(true).await;
    assert!(has_certificate(&block));
    assert_eq!(block.prev_hash(), tip.hash());
    assert_eq!(hashes(&block.transactions), []);
    let next = OwnEndorserBlock::of(&f.pooled[2..]).unwrap();
    let announcement = block.header.leios.as_ref().unwrap().eb_announcement;
    assert_eq!(announcement, Some(next.announcement()));
    assert_eq!(told(&f.net).await.len(), 1);
    assert!(!has_output(&f, 1).await, "control");
    adopted(&mut f, &block).await;
    assert!(has_output(&f, 1).await);
}

/// Without one of the conditions the block is one with transactions, as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_that_cannot_certify_has_transactions() {
    let cases = [
        ("too few slots have passed", Case { after: 1, ..ALL }),
        (
            "the epoch has changed",
            Case {
                tip_from: EPOCH_LENGTH - 10,
                ..ALL
            },
        ),
        (
            "we had no quorum of votes",
            Case {
                certificate: false,
                ..ALL
            },
        ),
        (
            "we do not have it",
            Case {
                have: Have::Nothing,
                ..ALL
            },
        ),
        (
            "we have a part of it",
            Case {
                have: Have::Part,
                ..ALL
            },
        ),
        (
            "it does not decode",
            Case {
                of: Announced::Garbage,
                ..ALL
            },
        ),
    ];
    let mut certified = Vec::new();
    for (why, case) in cases {
        let (mut f, tip) = forging(case).await;
        if case.after == 1 {
            assert!(f.slot.0 < tip.slot().0 + GAP, "control");
        }
        if case.tip_from > 20 {
            assert!(tip.slot().0 < EPOCH_LENGTH, "control");
            assert!(f.slot.0 >= EPOCH_LENGTH, "control");
        }
        let block = f.forge(true).await;
        if has_certificate(&block) {
            certified.push(why);
            continue;
        }
        let [first, ..] = f.hashes();
        assert_eq!(hashes(&block.transactions), [first], "{why}");
        let rest = OwnEndorserBlock::of(&f.pooled[1..]).unwrap();
        let announcement = block.header.leios.as_ref().unwrap().eb_announcement;
        assert_eq!(announcement, Some(rest.announcement()), "{why}");
        adopted(&mut f, &block).await;
    }
    assert_eq!(certified, Vec::<&str>::new());
}

/// The quorum vouches for the transactions. Nobody asks again whether they are valid, and only an
/// endorser block that does not decode is not certified (`applyEraEndorserBlock`,
/// ouroboros-consensus 12.0.1 `Shelley/Leios.hs` L181-188).
///
/// Shown for an endorser block whose transaction spends what is not there: it is certified, and the
/// block is adopted. What other invalid ones do to the ledger is in
/// `dugite-ledger/tests/dijkstra_certified_endorser_block.rs`.
#[tokio::test(flavor = "multi_thread")]
async fn what_the_quorum_says_is_not_judged_again() {
    // It spends what is not there.
    let of = Announced::RunsV4(1);
    let (mut f, _) = forging(Case { of, ..ALL }).await;
    let block = f.forge(true).await;
    assert!(has_certificate(&block));
    assert_eq!(hashes(&block.transactions), []);
    let next = OwnEndorserBlock::of(&f.pooled).unwrap();
    let announcement = block.header.leios.as_ref().unwrap().eb_announcement;
    assert_eq!(announcement, Some(next.announcement()));
    adopted(&mut f, &block).await;
}

/// A block that is made when its slot has begun certifies nothing, and so does one on another
/// predecessor than the one it was prepared on: the certificate is for that one's endorser block.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_prepared_block_certifies() {
    for switch in [false, true] {
        let case = Case { after: 30, ..ALL };
        let (mut f, tip) = forging(case).await;
        let forging = f.h.node.forging.clone();
        let session = forging.begin().await.expect("credentials");
        if switch {
            f.forger.prepare(&session, f.slot, &|| false).await;
            let (mut prev, mut slot) = (*tip.prev_hash(), tip.slot().0);
            for number in [2, 3] {
                let block = f.h.next(slot + 1, number, prev, PLAIN).await;
                let block = f.h.deliver(&block).await;
                (prev, slot) = (*block.hash(), block.slot().0);
            }
            assert!(slot < f.slot.0, "control");
            assert_eq!(f.h.ledger_tip_point().await.hash(), Some(&prev));
            f.h.node.copy_ledger_for_forger().await;
        }
        let block = f.forger.forge(&session, f.slot).await;
        let block = block.expect("we lead the slot");
        assert!(!has_certificate(&block));
        assert_eq!(announced(&block), None);
        assert!(!block.transactions.is_empty());
        assert_eq!(block.prev_hash() == tip.hash(), !switch);
        adopted(&mut f, &block).await;
    }
}

/// The slot begins while the endorser block is applied to the copy of the ledger. The block comes
/// at once, with the certificate and nothing else.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_certificate_does_not_wait_for_the_ledger() {
    let (mut f, _) = forging(ALL).await;
    let begun = Arc::new(AtomicBool::new(false));
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = Mutex::new(released);
    let begins = Arc::clone(&begun);
    f.forger.before_applying = Some(Arc::new(move || {
        begins.store(true, Ordering::SeqCst);
        let _ = released.lock().recv();
    }));
    let forging = f.h.node.forging.clone();
    let session = forging.begin().await.expect("credentials");
    let is_over = || begun.load(Ordering::SeqCst);
    let prepare = f.forger.prepare(&session, f.slot, &is_over);
    let prepared = tokio::time::timeout(Duration::from_secs(60), prepare).await;
    let block = match prepared {
        Ok(()) => f.forger.forge(&session, f.slot).await,
        Err(_) => None,
    };
    drop(release);
    let block = block.expect("nothing waits");
    assert!(has_certificate(&block));
    assert_eq!(hashes(&block.transactions), []);
    assert_eq!(announced(&block), None);
    adopted(&mut f, &block).await;
    assert!(has_output(&f, 1).await);
}

/// Nobody gets anything from the store until the answer is dropped.
fn hold(store: &Arc<dugite_storage::LeiosDb>) -> impl Drop {
    struct Held(Option<(std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>)>);
    impl Drop for Held {
        fn drop(&mut self) {
            let (release, holder) = self.0.take().unwrap();
            drop(release);
            holder.join().unwrap();
        }
    }
    let (held, is_held) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let store = Arc::clone(store);
    let holder = std::thread::spawn(move || {
        let guard = store.hold();
        held.send(()).unwrap();
        let _ = released.recv();
        drop(guard);
    });
    is_held.recv().unwrap();
    Held(Some((release, holder)))
}

/// The store is writing until the slot is over. If we have the endorser block, ours certifies it
/// and nothing else, as its transactions cannot be read in time. If not, ours has its transactions.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_store_that_is_busy_does_not_empty_our_block() {
    for have in [Have::All, Have::Part] {
        let (mut f, _) = forging(Case { have, ..ALL }).await;
        let reads = Arc::new(AtomicBool::new(false));
        let begins = Arc::clone(&reads);
        f.forger.before_applying = Some(Arc::new(move || begins.store(true, Ordering::SeqCst)));
        let started = std::time::Instant::now();
        let is_over =
            || reads.load(Ordering::SeqCst) || started.elapsed() > Duration::from_secs(20);
        let held = hold(&f.net.store);
        let forging = f.h.node.forging.clone();
        let session = forging.begin().await.expect("credentials");
        f.forger.prepare(&session, f.slot, &is_over).await;
        let block = f.forger.forge(&session, f.slot).await;
        drop(held);
        let block = block.expect("we lead the slot");
        assert_eq!(has_certificate(&block), have == Have::All);
        let [first, ..] = f.hashes();
        let own = if have == Have::All {
            vec![]
        } else {
            vec![first]
        };
        assert_eq!(hashes(&block.transactions), own);
        assert_eq!(announced(&block).is_some(), have == Have::Part);
        adopted(&mut f, &block).await;
    }
}

/// Another block came first in our slot. Ours competes with it, on the predecessor that announces
/// the endorser block, and certifies it all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_that_competes_in_its_slot_certifies_what_was_prepared() {
    let (mut f, tip) = forging(ALL).await;
    let forging = f.h.node.forging.clone();
    let session = forging.begin().await.expect("credentials");
    f.forger.prepare(&session, f.slot, &|| false).await;
    let theirs = f.h.dijkstra_block(f.slot.0, 3, *tip.hash(), PLAIN).await;
    let theirs = f.h.deliver(&theirs.expect("the pool leads the slot")).await;
    f.h.node.copy_ledger_for_forger().await;
    assert_eq!(f.h.ledger_tip_point().await.hash(), Some(theirs.hash()));
    let ours = f.forger.forge(&session, f.slot).await;
    let ours = ours.expect("we lead the slot");
    assert_eq!((ours.slot(), ours.prev_hash()), (theirs.slot(), tip.hash()));
    assert!(has_certificate(&ours));
    assert_eq!(hashes(&ours.transactions), []);
    let next = OwnEndorserBlock::of(&f.pooled[2..]).unwrap();
    let announcement = ours.header.leios.as_ref().unwrap().eb_announcement;
    assert_eq!(announcement, Some(next.announcement()));
}

/// A vote came in time. Whether it makes a certificate for our block is up to the quorum.
#[tokio::test(flavor = "multi_thread")]
async fn votes_certify_only_with_the_quorum() {
    use crate::leios_headers::Announced as Accepted;
    use crate::node::header_shadow::Committee;
    use crate::node::leios::votes::{AddedVote, Admitted, Window};
    use dugite_primitives::transaction::Rational;
    for needed in [40, 41] {
        let case = Case {
            certificate: false,
            ..ALL
        };
        let (mut f, tip) = forging(case).await;
        let (slot, header) = (tip.slot(), *tip.hash());
        let announcement = case.of.announcement();
        let accepted = Accepted {
            header,
            election: Election {
                slot,
                pool: f.h.creds.pool_id,
            },
            hash: announcement.hash,
            size: announcement.size,
        };
        let now = Utc::now();
        f.net
            .announced(&accepted, &[], now, chrono::TimeDelta::zero());
        let seat = dugite_ledger::state::LeiosSeat {
            pool: f.h.creds.pool_id,
            stake: dugite_primitives::value::Lovelace(40),
            total_active_stake: 100,
            public_key: Some(leios::key_with_proof(&VOTER).0),
        };
        let signature = leios::sign(&leios::secret_of_seed(&VOTER), header.as_ref());
        let added = f.net.add_vote(Admitted {
            vote: LeiosVote {
                announcing_block: header,
                seat: 0,
                signature: signature.unwrap(),
            },
            slot,
            window: Window::of(now - chrono::TimeDelta::seconds(5), &LIMITS),
            committee: Committee {
                limits: LIMITS,
                seats: Arc::new(vec![seat]),
                quorum: Rational {
                    numerator: needed,
                    denominator: 100,
                },
            },
        });
        assert_eq!(added.await, AddedVote::Added);
        let block = f.forge(true).await;
        assert_eq!(
            has_certificate(&block),
            needed == 40,
            "40 of 100, {needed} needed"
        );
        assert_eq!(block.transactions.is_empty(), needed == 40);
    }
}
