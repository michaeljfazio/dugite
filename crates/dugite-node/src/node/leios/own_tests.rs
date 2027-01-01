//! The endorser blocks that we make.

use std::time::Duration;

use dugite_primitives::dijkstra_params::DijkstraPParams;
use dugite_serialization::leios::decode_endorsed;

use super::*;
use crate::node::era_tag_tests::EPOCH_LENGTH;
use crate::node::forge_task::Forger;
use crate::node::forging_reload_tests::leader_slot;
use crate::node::leios::own::OwnEndorserBlock;

/// What a pooled transaction of the tests is said to take.
const SIZE: usize = 300;

/// A node that leads `slot`, with three transactions, one of which fits a block.
pub(super) struct Forging {
    pub(super) h: Harness,
    pub(super) net: Arc<LeiosNet>,
    pub(super) forger: Box<Forger>,
    pub(super) slot: SlotNo,
    pub(super) pooled: [Transaction; 3],
}

impl Forging {
    async fn new(change: fn(&mut DijkstraPParams)) -> Self {
        Self::of(net(100).await, 60, change).await
    }

    /// The first slot of `from` or later that the pool leads.
    pub(super) async fn of(
        (mut h, net): (Harness, Arc<LeiosNet>),
        from: u64,
        change: fn(&mut DijkstraPParams),
    ) -> Self {
        h.enable_forging().await;
        {
            let mut ls = h.node.ledger_state.write().await;
            let params = &mut ls.epochs.protocol_params;
            params.max_block_body_size = 1024 + SIZE as u64 + 4;
            change(params.dijkstra.as_mut().expect("the parameters of the era"));
        }
        h.node.copy_ledger_for_forger().await;
        let pooled = chained();
        for tx in &pooled {
            let added = h.node.mempool.add_tx(tx.hash, tx.clone(), SIZE);
            added.expect("pooled");
        }
        let slot = SlotNo(leader_slot(&h, from).await);
        let mut forger = h.node.new_forger();
        forger.leios = Some(Arc::clone(&net));
        forger.protocol_version.major = PV;
        Self {
            h,
            net,
            forger,
            slot,
            pooled,
        }
    }

    pub(super) async fn forge(&mut self, is_ahead: bool) -> Block {
        let forging = self.h.node.forging.clone();
        let session = forging.begin().await.expect("credentials");
        if is_ahead {
            self.forger.prepare(&session, self.slot, &|| false).await;
        }
        let block = self.forger.forge(&session, self.slot).await;
        block.expect("we lead the slot")
    }

    pub(super) fn hashes(&self) -> [Hash32; 3] {
        self.pooled.each_ref().map(|tx| tx.hash)
    }
}

pub(super) fn hashes(transactions: &[Transaction]) -> Vec<Hash32> {
    transactions.iter().map(|tx| tx.hash).collect()
}

pub(super) fn bytes(block: &Block) -> Vec<u8> {
    encode_block(block, &block.header.kes_signature)
}

pub(super) fn announced(block: &Block) -> Option<LeiosPoint> {
    let announcement = block.header.leios.as_ref()?.eb_announcement?;
    Some(LeiosPoint {
        slot: block.slot(),
        hash: announcement.hash,
    })
}

/// What does not fit the block goes into an endorser block, in the order of the mempool. Peers
/// hear of it before the block is stored, and nobody can fetch it before it is on the disk.
#[tokio::test(flavor = "multi_thread")]
async fn what_does_not_fit_the_block_is_endorsed() {
    let mut f = Forging::new(|_| ()).await;
    let block = f.forge(true).await;
    let [first, second, third] = f.hashes();
    assert_eq!(hashes(&block.transactions), [first]);
    let point = announced(&block).expect("it announces one");
    let header = wire_header(&bytes(&block));
    let heard = told(&f.net).await;
    assert!(
        matches!(&heard[..], [Notification::Announcement(h)] if *h == header),
        "{heard:?}"
    );
    assert_eq!(f.net.store.body(point), Ok(None));

    let net = tokio::spawn(Arc::clone(&f.net).run());
    let all_told = async {
        while told(&f.net).await.len() < 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let in_time = tokio::time::timeout(Duration::from_secs(20), all_told).await;
    in_time.expect("it is offered");
    let heard = told(&f.net).await;
    let size = block
        .header
        .leios
        .as_ref()
        .unwrap()
        .eb_announcement
        .unwrap();
    let size = size.size;
    assert!(
        matches!(
            heard[1..],
            [Notification::Body(body, s), Notification::Transactions(transactions)]
                if body == point && transactions == point && s == size
        ),
        "{heard:?}"
    );
    let source = Stored(Arc::clone(&f.net));
    let body = source.body(point).await.expect("a peer can fetch it");
    let transactions = f.net.store.transactions(point, &[0, 1]).unwrap().unwrap();
    let whole = decode_endorsed(&body, transactions.iter().map(Vec::as_slice)).unwrap();
    assert_eq!(hashes(&whole.transactions), [second, third]);
    net.abort();

    f.h.deliver(&bytes(&block)).await;
    let tip = f.h.ledger_tip_point().await;
    assert_eq!(tip, Point::Specific(block.slot(), *block.hash()));
}

/// The disk refuses our endorser block. Our block does not wait for it and is made, but we offer
/// nothing that we cannot give, and would not certify it.
#[tokio::test(flavor = "multi_thread")]
async fn an_endorser_block_that_cannot_be_stored_is_not_offered() {
    let mut f = Forging::new(|_| ()).await;
    // The store makes its directory with the first file.
    let leios = f.h.node.database_path.join("leios");
    std::fs::create_dir_all(&leios).unwrap();
    std::fs::write(leios.join("volatile"), b"no directory").unwrap();
    let block = f.forge(true).await;
    let point = announced(&block).expect("it announces one");

    let net = tokio::spawn(Arc::clone(&f.net).run());
    let made = OwnEndorserBlock::of(&f.pooled[1..]).unwrap();
    let again = Arc::clone(&f.net);
    let stored = tokio::task::spawn_blocking(move || again.store_own(point, &made));
    stored.await.unwrap();
    assert_eq!(told(&f.net).await.len(), 1, "the announcement only");
    assert!(!f.net.store.is_complete_and_volatile(point));
    assert!(!net.is_finished(), "the node goes on");
    net.abort();
}

/// Nothing is left for an endorser block, or there is no room or no use for one.
#[tokio::test(flavor = "multi_thread")]
async fn no_endorser_block_is_announced_without_need() {
    type Change = fn(&mut DijkstraPParams);
    let cases: [(&str, bool, bool, Change); 5] = [
        ("everything fits the block", true, true, |_| ()),
        ("the slot had begun", false, false, |_| ()),
        ("no quorum is possible", true, false, |p| {
            p.leios_quorum_stake_threshold.numerator = u64::MAX
        }),
        ("no transaction fits", true, false, |p| {
            p.max_endorser_block_txs_size = SIZE as u32 + 3
        }),
        ("no reference fits", true, false, |p| {
            p.max_endorser_block_references_size = 5 + 36
        }),
    ];
    for (why, is_ahead, fits, change) in cases {
        let mut f = Forging::new(change).await;
        if fits {
            let mut ls = f.h.node.ledger_state.write().await;
            ls.epochs.protocol_params.max_block_body_size = 90_112;
            drop(ls);
            f.h.node.copy_ledger_for_forger().await;
        }
        let block = f.forge(is_ahead).await;
        let taken = if fits { 3 } else { 1 };
        assert_eq!(block.transactions.len(), taken, "{why}");
        assert_eq!(announced(&block), None, "{why}");
        assert!(told(&f.net).await.is_empty(), "{why}");
    }
}

/// A limit of the endorser block that the third transaction breaks.
#[tokio::test(flavor = "multi_thread")]
async fn an_endorser_block_keeps_its_limits() {
    let limits: [fn(&mut DijkstraPParams); 2] = [
        |p| p.max_endorser_block_txs_size = 2 * (SIZE as u32 + 4) - 1,
        |p| p.max_endorser_block_references_size = 5 + 2 * 37 - 1,
    ];
    for limit in limits {
        let mut f = Forging::new(limit).await;
        let block = f.forge(true).await;
        let only = OwnEndorserBlock::of(&f.pooled[1..2]).unwrap();
        let announcement = block.header.leios.as_ref().unwrap().eb_announcement;
        assert_eq!(announcement, Some(only.announcement()));
    }
}

/// A peer ends the connection over a header that is not valid, so it must hear of none.
#[tokio::test(flavor = "multi_thread")]
async fn a_header_of_ours_that_is_not_valid_is_not_sent() {
    let mut f = Forging::new(|_| ()).await;
    let mut block = f.forge(true).await;
    assert_eq!(told(&f.net).await.len(), 1, "control");
    let made = || OwnEndorserBlock::of(&f.pooled[1..]).unwrap();
    let mut heard = Vec::new();
    for changed in [0, 1] {
        block.header.kes_signature[0] ^= changed;
        let net = of_node(&f.h);
        net.announce_own(&bytes(&block), made()).await;
        heard.push(told(&net).await.len());
    }
    assert_eq!(heard, [1, 0]);
}

/// Nor does our block wait for the work that is done for peers: their headers may take all checks
/// that run at once, and the store may be writing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn our_block_waits_for_no_work_for_peers() {
    for store in [false, true] {
        let mut f = Forging::new(|_| ()).await;
        let forging = f.h.node.forging.clone();
        let session = forging.begin().await.expect("credentials");
        f.forger.prepare(&session, f.slot, &|| false).await;
        drop(session);
        let permits = f.h.node.header_shadow.permits();
        let all = permits.available_permits() as u32;
        let taken = (!store).then(|| permits.try_acquire_many(all).expect("nobody has one"));

        let (held, is_held) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let files = Arc::clone(&f.net.store);
        let holder = std::thread::spawn(move || {
            let guard = store.then(|| files.hold());
            held.send(()).unwrap();
            let _ = released.recv();
            drop(guard);
        });
        is_held.recv().unwrap();
        let (mut forger, slot) = (f.forger, f.slot);
        let made = tokio::spawn(async move {
            let session = forging.begin().await.expect("credentials");
            forger.forge(&session, slot).await
        });
        let made = tokio::time::timeout(Duration::from_secs(20), made).await;
        drop(release);
        holder.join().unwrap();
        drop(taken);
        let what = if store { "the store" } else { "the checks" };
        let block = made.unwrap_or_else(|_| panic!("our block waited for {what}"));
        let block = block.unwrap().expect("we lead the slot");
        assert!(announced(&block).is_some(), "{what}");
        assert_eq!(told(&f.net).await.len(), 1, "{what}");
    }
}

/// The transactions are chosen on the ledger after the epoch change.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_block_of_an_epoch_announces_an_endorser_block() {
    let mut f = Forging::of(net(300).await, EPOCH_LENGTH, |_| ()).await;
    let epoch = f.h.ledger_epoch().await;
    let block = f.forge(true).await;
    let [first, ..] = f.hashes();
    assert_eq!(hashes(&block.transactions), [first]);
    let announcement = block.header.leios.as_ref().unwrap().eb_announcement;
    let rest = OwnEndorserBlock::of(&f.pooled[1..]).unwrap();
    assert_eq!(announcement, Some(rest.announcement()));
    assert_eq!(told(&f.net).await.len(), 1);
    f.h.deliver(&bytes(&block)).await;
    assert_eq!(f.h.ledger_tip_point().await.hash(), Some(block.hash()));
    assert_eq!(f.h.ledger_epoch().await, epoch + 1, "control");
}

/// A block of the same slot came first. Ours competes with it, on the predecessor that it was
/// prepared on, and is the one that was prepared.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_that_competes_in_its_slot_announces_what_was_prepared() {
    let mut f = Forging::new(|_| ()).await;
    let forging = f.h.node.forging.clone();
    let session = forging.begin().await.expect("credentials");
    f.forger.prepare(&session, f.slot, &|| false).await;
    let before = *f.h.ledger_tip_point().await.hash().unwrap();
    let theirs = f.h.dijkstra_block(f.slot.0, 2, before, PLAIN).await;
    let theirs = f.h.deliver(&theirs.expect("the pool leads the slot")).await;
    f.h.node.copy_ledger_for_forger().await;
    assert_eq!(f.h.ledger_tip_point().await.hash(), Some(theirs.hash()));
    let ours = f.forger.forge(&session, f.slot).await;
    let ours = ours.expect("we lead the slot");
    assert_eq!(ours.prev_hash(), &before);
    assert_eq!(ours.slot(), theirs.slot());
    let announcement = ours.header.leios.as_ref().unwrap().eb_announcement;
    let rest = OwnEndorserBlock::of(&f.pooled[1..]).unwrap();
    assert_eq!(announcement, Some(rest.announcement()));
    assert_eq!(told(&f.net).await.len(), 1);
}

/// Our last final block is more than 3k/f slots back, and the tip is not. Peers that have the same
/// last final block would end the connection over the announcement (`OutsideHorizon`), so they do
/// not hear of it by itself. The block is made, and announces its endorser block. cardano-node
/// judges its own header by the tip alone, and sends it.
#[tokio::test(flavor = "multi_thread")]
async fn far_from_the_last_final_block_only_the_block_itself_announces() {
    // 3k/f is 30 slots here. The pool leads every second slot, other ones in each run, so each
    // slot is counted from the block before, and has many to choose from.
    for (to_tip, to_ours, heard) in [(4, 0, 1), (17, 30, 0)] {
        let (mut h, net) = net_with(5, 100).await;
        let Point::Specific(first, hash) = h.ledger_tip_point().await else {
            panic!("a block");
        };
        let tip = h.next(first.0 + to_tip, 2, hash, PLAIN).await;
        let tip = h.deliver(&tip).await;
        let from = (first.0 + to_ours).max(tip.slot().0 + 1);
        let node = &h.node;
        node.header_shadow.publish(&*node.ledger_state.read().await);
        let mut f = Forging::of((h, net), from, |_| ()).await;
        let (last_final, tip, slot) = (first.0, tip.slot().0, f.slot.0);
        assert!(slot < tip + 30, "control: {tip}, {slot}");
        assert_eq!(slot < last_final + 30, heard == 1, "{last_final}, {slot}");
        let block = f.forge(true).await;
        assert!(announced(&block).is_some());
        assert_eq!(told(&f.net).await.len(), heard, "slot {slot}");
    }
}

/// None of them has room for a ledger by value: what a future holds is on the stack of a worker.
#[tokio::test(flavor = "multi_thread")]
async fn the_futures_that_make_an_endorser_block_are_small() {
    use std::mem::size_of_val;
    let mut f = Forging::new(|_| ()).await;
    let made = OwnEndorserBlock::of(&f.pooled).unwrap();
    let announce = size_of_val(&f.net.announce_own(&[], made));
    let forging = f.h.node.forging.clone();
    let session = forging.begin().await.expect("credentials");
    let prepare = size_of_val(&f.forger.prepare(&session, f.slot, &|| false));
    let forge = size_of_val(&f.forger.forge(&session, f.slot));
    let ledger = std::mem::size_of::<dugite_ledger::LedgerState>();
    let sizes = format!("announce {announce}, prepare {prepare}, forge {forge}");
    assert!(announce.max(prepare).max(forge) < ledger, "{sizes}");
}
