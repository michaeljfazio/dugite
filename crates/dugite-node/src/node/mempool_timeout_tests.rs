//! The mempool's validation timeouts, through the node's own validator and server loops
//! (TxSubmission2 and LocalTxSubmission) over a real mempool: Haskell's `doAddTx`,
//! ouroboros-consensus release-5.4.0.1 `Mempool/Update.hs` L240-310 and `pureTryAddTx` L426-428,
//! with cardano-node 11.2.4's defaults (soft 1 s, hard 1.5 s, capacity 5 s: `POM.hs` L943-946).
//!
//! A validation's duration is what the pool's clock says between the moment the ledger is read
//! and the verdict. The clock here is scripted: its reads are the start and the end of each
//! validation, and the duration of the n-th validation is the n-th entry of the script, so
//! nothing sleeps and nothing races a wall clock. Every tx is fully valid: whatever refuses one
//! is the timeout.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dugite_mempool::{MempoolClock, MempoolTimeoutConfig};
use dugite_network::protocol::local_tx_submission::server::LocalTxSubmissionServer;
use dugite_network::protocol::txsubmission::{
    decode_message, encode_message, TxIdAndSize, TxSubmissionMessage,
};
use dugite_network::{Direction, ProtocolError, TxAdmission, TxSubmissionServer, TxValidator};
use tokio_util::bytes::Bytes;

use super::mempool_capacity_tests::{
    fixture, ledger_with_funds, params, tx_bytes, Fixture, Shape, CONWAY,
};

const TAG_ACCEPT_TX: u64 = 1;
const TAG_REJECT_TX: u64 = 2;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// The n-th validation takes `durations[n]` (zero past the end of the script). A validation
/// reads the clock twice: the even reads are starts, at a base far from the previous
/// validation's end, the odd reads are the ends.
struct ScriptedClock {
    reads: AtomicUsize,
    durations: Vec<Duration>,
}

impl MempoolClock for ScriptedClock {
    fn now(&self) -> Duration {
        let n = self.reads.fetch_add(1, Ordering::SeqCst);
        let (i, base) = (n / 2, Duration::from_secs(1000 * (n as u64 / 2)));
        if n.is_multiple_of(2) {
            base
        } else {
            base + self.durations.get(i).copied().unwrap_or_default()
        }
    }
}

fn plain() -> Shape {
    Shape {
        fee: 3_000_000,
        ex_units: None,
        reference_inputs: 0,
        datum_len: 0,
    }
}

/// A node over a Conway ledger with funds for eight txs, the node's default timeouts and a clock
/// that makes the n-th validation take `durations[n]`.
fn timed(durations: &[Duration], timeouts: MempoolTimeoutConfig) -> Arc<Fixture> {
    let p = params();
    let f = Arc::new(fixture(ledger_with_funds(8, 0, 0, &p)));
    f.mempool.set_timeout_config(Some(timeouts));
    f.mempool.set_clock(Arc::new(ScriptedClock {
        reads: AtomicUsize::new(0),
        durations: durations.to_vec(),
    }));
    f
}

fn tx(i: u32) -> Vec<u8> {
    tx_bytes(i, plain(), &params())
}

fn id_of(bytes: &[u8]) -> dugite_primitives::hash::Hash32 {
    dugite_serialization::decode_transaction(CONWAY, bytes)
        .unwrap()
        .hash
}

// ── N2N: the verdict on the tx and on the peer ──────────────────────────────────────────────

/// `dur <= soft`: admitted, and the pool keeps how long it took.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_tx_validated_within_the_soft_timeout_is_admitted_and_charged_its_time() {
    let f = timed(&[ms(600), ms(1000)], MempoolTimeoutConfig::default());
    let (a, b) = (tx(0), tx(1));
    assert_eq!(f.submit_n2n(&a).await, TxAdmission::Accepted);
    assert_eq!(
        f.submit_n2n(&b).await,
        TxAdmission::Accepted,
        "exactly the soft timeout is within it"
    );
    assert!(f.mempool.contains(&id_of(&a)) && f.mempool.contains(&id_of(&b)));
    assert_eq!(f.mempool.total_validation_time(), ms(1600));
}

/// `soft < dur <= hard` on Conway: the tx is discarded and the peer is NOT disconnected: the
/// verdict is an ordinary rejection (`TxAdmission::Rejected`), the next tx is judged normally.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_tx_between_soft_and_hard_is_discarded_and_the_peer_stays() {
    let f = timed(
        &[ms(1200), ms(1500), ms(100)],
        MempoolTimeoutConfig::default(),
    );
    let (slow, slower, quick) = (tx(0), tx(1), tx(2));
    assert_eq!(f.submit_n2n(&slow).await, TxAdmission::Rejected);
    assert_eq!(f.submit_n2n(&slower).await, TxAdmission::Rejected);
    assert!(!f.mempool.contains(&id_of(&slow)) && !f.mempool.contains(&id_of(&slower)));
    assert_eq!(f.mempool.len(), 0);
    assert_eq!(f.mempool.total_validation_time(), Duration::ZERO);
    assert_eq!(
        f.submit_n2n(&quick).await,
        TxAdmission::Accepted,
        "the peer is still served"
    );
}

/// `dur > hard`, remote peer: `ExnMempoolTimeout`: the tx is not admitted and the verdict ends
/// the connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_tx_beyond_the_hard_timeout_ends_the_connection() {
    let f = timed(&[ms(1600)], MempoolTimeoutConfig::default());
    let slow = tx(0);
    assert_eq!(
        f.submit_n2n(&slow).await,
        TxAdmission::TimedOut { elapsed: ms(1600) }
    );
    assert!(!f.mempool.contains(&id_of(&slow)));
    assert_eq!(f.mempool.len(), 0);
}

// ── The TxSubmission2 server loop ───────────────────────────────────────────────────────────

type Egress = tokio::sync::mpsc::Receiver<(u16, Direction, Bytes)>;
type Ingress = tokio::sync::mpsc::Sender<Bytes>;

fn channel(protocol: u16) -> (dugite_network::mux::channel::MuxChannel, Egress, Ingress) {
    let (egress_tx, egress_rx) = tokio::sync::mpsc::channel(8);
    let (ingress_tx, ingress_rx) = tokio::sync::mpsc::channel(8);
    let channel = dugite_network::mux::channel::MuxChannel::new(
        protocol,
        Direction::ResponderDir,
        egress_tx,
        ingress_rx,
        1_000_000,
        Arc::new(AtomicUsize::new(0)),
    );
    (channel, egress_rx, ingress_tx)
}

async fn next_message(egress: &mut Egress) -> Option<TxSubmissionMessage> {
    tokio::time::timeout(Duration::from_secs(10), egress.recv())
        .await
        .ok()
        .flatten()
        .map(|(_, _, bytes)| decode_message(bytes.as_ref()).expect("a message"))
}

/// A peer delivers three txs in one `MsgReplyTxs`; the second takes longer than the hard
/// timeout. As in Haskell (`mapM (addTx ..)` over the reply, the exception ending the inbound
/// thread and with it the connection), the first is admitted, the second is not, the third is
/// never looked at, and the server ends with the error that drops the connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_stops_at_the_tx_that_exceeds_the_hard_timeout() {
    let f = timed(
        &[ms(100), ms(1600), ms(100)],
        MempoolTimeoutConfig::default(),
    );
    let txs = [tx(0), tx(1), tx(2)];
    let ids: Vec<_> = txs.iter().map(|t| id_of(t)).collect();

    let (mut ch, mut egress, ingress) = channel(4);
    let f2 = f.clone();
    let server = tokio::spawn(async move {
        TxSubmissionServer::run(
            &mut ch,
            |_| false,
            |era, body| {
                dugite_serialization::decode_transaction(u16::from(era), body)
                    .map(|tx| *tx.hash.as_bytes())
                    .map_err(|e| e.to_string())
            },
            move |era, hash, body| {
                let f = f2.clone();
                async move {
                    super::connection_lifecycle::admit_n2n_tx(
                        "127.0.0.1:3001".parse().unwrap(),
                        era,
                        hash,
                        &body,
                        &f.mempool,
                        &f.metrics,
                        &f.validator,
                    )
                    .await
                }
            },
        )
        .await
    });
    let send = |msg: TxSubmissionMessage| {
        let ingress = ingress.clone();
        async move {
            ingress
                .send(Bytes::from(encode_message(&msg)))
                .await
                .unwrap()
        }
    };
    send(TxSubmissionMessage::MsgInit).await;
    assert!(matches!(
        next_message(&mut egress).await,
        Some(TxSubmissionMessage::MsgRequestTxIds { .. })
    ));
    send(TxSubmissionMessage::MsgReplyTxIds(
        txs.iter()
            .zip(&ids)
            .map(|(t, id)| TxIdAndSize {
                era_id: CONWAY as u8,
                tx_id: *id.as_bytes(),
                size_in_bytes: t.len() as u32 + 8,
            })
            .collect(),
    ))
    .await;
    assert!(matches!(
        next_message(&mut egress).await,
        Some(TxSubmissionMessage::MsgRequestTxs(_))
    ));
    send(TxSubmissionMessage::MsgReplyTxs(
        txs.iter().map(|t| (CONWAY as u8, t.clone())).collect(),
    ))
    .await;

    let ended = tokio::time::timeout(Duration::from_secs(30), server)
        .await
        .expect("the server ends")
        .unwrap();
    match ended {
        Err(ProtocolError::MempoolTimeout { protocol, elapsed }) => {
            assert_eq!(protocol, "TxSubmission2");
            assert_eq!(elapsed, ms(1600));
        }
        other => panic!("expected the connection to end on the timeout, got {other:?}"),
    }
    assert!(f.mempool.contains(&ids[0]), "added before the slow one");
    assert!(!f.mempool.contains(&ids[1]), "the slow one is not admitted");
    assert!(
        !f.mempool.contains(&ids[2]),
        "the one after it is never looked at"
    );
    assert_eq!(f.mempool.len(), 1);
}

// ── LocalTxSubmission ───────────────────────────────────────────────────────────────────────

/// `MsgSubmitTx [0, [era, #6.24(tx)]]`.
fn submit_msg(era: u16, tx: &[u8]) -> Vec<u8> {
    let mut e = minicbor::Encoder::new(Vec::new());
    e.array(2).unwrap().u64(0).unwrap();
    e.array(2).unwrap().u16(era).unwrap();
    e.tag(minicbor::data::Tag::new(24))
        .unwrap()
        .bytes(tx)
        .unwrap();
    e.into_writer()
}

fn reply_tag(reply: &[u8]) -> u64 {
    let mut d = minicbor::Decoder::new(reply);
    d.array().unwrap();
    d.u64().unwrap()
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
}

async fn reply(egress: &mut Egress) -> Bytes {
    tokio::time::timeout(Duration::from_secs(30), egress.recv())
        .await
        .expect("a reply")
        .expect("open")
        .2
}

/// A local client, on Conway, is told `MsgRejectTx` with `ConwayMempoolFailure
/// "MempoolTxTooSlow (dur) txid"` both between soft and hard and beyond hard
/// (`rejectBecauseOfTimeoutSoft` for `Intervene`, L287-288), and its connection stays up for the
/// next submission.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_local_client_on_conway_is_rejected_when_validation_is_too_slow() {
    let f = timed(
        &[ms(1200), ms(1600), ms(100)],
        MempoolTimeoutConfig::default(),
    );
    let (a, b, c) = (tx(0), tx(1), tx(2));

    let (mut ch, mut egress, ingress) = channel(6);
    let f2 = f.clone();
    let server = tokio::spawn(async move {
        let on_accepted = super::serve::n2c_on_accepted(&f2.validator, &f2.mempool, &f2.metrics);
        LocalTxSubmissionServer::run(&mut ch, &f2.validator, on_accepted).await
    });

    ingress
        .send(Bytes::from(submit_msg(CONWAY, &a)))
        .await
        .unwrap();
    let r = reply(&mut egress).await;
    assert_eq!(reply_tag(&r), TAG_REJECT_TX);
    // The whole text, written out by hand from the Haskell `Show` instances (`HardForkGenTxId`
    // and `NS`, `WrapGenTxId`, `GenTxId`, `TxId`, `SafeHash`); only the duration and the hash
    // are put in.
    let expected = "MempoolTxTooSlow (<DUR>) HardForkGenTxId {getHardForkGenTxId = S (S (S (S (S (S (Z (WrapGenTxId {unwrapGenTxId = txid: TxId {unTxId = SafeHash \"<HEX>\"}})))))))}"
        .replace("<DUR>", "1.2s")
        .replace("<HEX>", &hex::encode(id_of(&a).as_bytes()));
    assert!(contains(&r, &expected), "{}", String::from_utf8_lossy(&r));
    // `[2, [[era, [failure]]]]`: wrapped in the ledger's era, Conway.
    let mut d = minicbor::Decoder::new(&r);
    d.array().unwrap();
    d.u64().unwrap();
    d.array().unwrap();
    d.array().unwrap();
    assert_eq!(d.u16().unwrap(), CONWAY);

    ingress
        .send(Bytes::from(submit_msg(CONWAY, &b)))
        .await
        .unwrap();
    let r = reply(&mut egress).await;
    assert_eq!(
        reply_tag(&r),
        TAG_REJECT_TX,
        "beyond hard is a rejection too"
    );
    assert!(contains(&r, "MempoolTxTooSlow (1.6s)"));

    ingress
        .send(Bytes::from(submit_msg(CONWAY, &c)))
        .await
        .unwrap();
    assert_eq!(
        reply_tag(&reply(&mut egress).await),
        TAG_ACCEPT_TX,
        "the connection survived"
    );
    assert!(!f.mempool.contains(&id_of(&a)) && !f.mempool.contains(&id_of(&b)));
    assert!(f.mempool.contains(&id_of(&c)));
    drop(ingress);
    server.await.unwrap().expect("the server ends cleanly");
}

/// The node's validator, answering as a ledger of another era than Conway: the mempool cannot
/// phrase its own rejection there (`mkEraMkMempoolApplyTxError` is `Nothing` before Conway).
struct AsEra {
    fixture: Arc<Fixture>,
    era: u16,
}

impl TxValidator for AsEra {
    fn validate_tx(
        &self,
        era_id: u16,
        tx_bytes: &[u8],
    ) -> Result<(), dugite_network::TxValidationError> {
        self.fixture.validator.validate_tx(era_id, tx_bytes)
    }
    fn ledger_era_id(&self) -> Option<u16> {
        Some(self.era)
    }
    fn mempool_timeouts(&self) -> Option<MempoolTimeoutConfig> {
        self.fixture.validator.mempool_timeouts()
    }
    fn judge_for_admission(&self, era_id: u16, tx_bytes: &[u8]) -> dugite_network::TimedJudgement {
        self.fixture.validator.judge_for_admission(era_id, tx_bytes)
    }
    fn admission_turn(
        &self,
        remote: bool,
    ) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionTurn> {
        self.fixture.validator.admission_turn(remote)
    }
    fn admission_state(&self) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionState> {
        self.fixture.validator.admission_state()
    }
    fn room_version(&self) -> u64 {
        self.fixture.validator.room_version()
    }
    fn room_size(&self) -> (usize, usize) {
        self.fixture.validator.room_size()
    }
    fn room_changed(&self, seen: u64) -> dugite_network::BoxFuture<'_, ()> {
        self.fixture.validator.room_changed(seen)
    }
    fn admission_stamp(&self) -> Option<u64> {
        self.fixture.validator.admission_stamp()
    }
}

/// A local client before Conway whose tx takes longer than the hard timeout gets the exception,
/// not a reply: the server ends with the error that drops the connection. Between soft and hard
/// the tx is admitted as it concluded (no soft rejection exists there).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_local_client_before_conway_gets_the_exception_beyond_the_hard_timeout() {
    let f = timed(&[ms(1200), ms(1600)], MempoolTimeoutConfig::default());
    let (a, b) = (tx(0), tx(1));
    let (mut ch, mut egress, ingress) = channel(6);
    let f2 = f.clone();
    let server = tokio::spawn(async move {
        let on_accepted = super::serve::n2c_on_accepted(&f2.validator, &f2.mempool, &f2.metrics);
        let babbage = AsEra {
            fixture: f2.clone(),
            era: 5,
        };
        LocalTxSubmissionServer::run(&mut ch, &babbage, on_accepted).await
    });

    ingress
        .send(Bytes::from(submit_msg(CONWAY, &a)))
        .await
        .unwrap();
    assert_eq!(
        reply_tag(&reply(&mut egress).await),
        TAG_ACCEPT_TX,
        "between soft and hard, before Conway: admitted"
    );
    ingress
        .send(Bytes::from(submit_msg(CONWAY, &b)))
        .await
        .unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(30), server)
        .await
        .expect("the server ends")
        .unwrap();
    match ended {
        Err(ProtocolError::MempoolTimeout { protocol, elapsed }) => {
            assert_eq!(protocol, "LocalTxSubmission");
            assert_eq!(elapsed, ms(1600));
        }
        other => panic!("expected the connection to end on the timeout, got {other:?}"),
    }
    assert!(f.mempool.contains(&id_of(&a)));
    assert!(!f.mempool.contains(&id_of(&b)));
}

// ── The cumulative validation time (mempoolTimeoutCapacity) ─────────────────────────────────

/// With the pool's txs having taken longer than `mempoolTimeoutCapacity` between them, the next
/// tx waits for room as for any other full dimension, and is admitted, judged again, once a tx
/// leaves. One tx is admitted above the limit: the check is on the sum BEFORE the insert.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pool_whose_txs_took_too_long_between_them_holds_the_next_tx_until_room_returns() {
    let timeouts = MempoolTimeoutConfig {
        soft: ms(1000).into(),
        hard: ms(2000).into(),
        capacity: ms(2500).into(),
    };
    // Each validation takes exactly 1 s, the soft timeout.
    let f = timed(&[ms(1000); 12], timeouts);
    let txs: Vec<Vec<u8>> = (0..5).map(tx).collect();
    for t in &txs[..3] {
        assert_eq!(f.submit_n2n(t).await, TxAdmission::Accepted);
    }
    // 1 + 1 + 1 = 3 s > 2.5 s: full, though the third was admitted when the sum was 2 s.
    assert_eq!(f.mempool.total_validation_time(), ms(3000));
    assert!(
        f.n2n_waits(&txs[3]).await,
        "the pool is full by validation time: the submitter waits"
    );
    assert!(!f.mempool.contains(&id_of(&txs[3])));

    let (f2, t) = (f.clone(), txs[3].clone());
    let waiting = tokio::spawn(async move { f2.submit_n2n(&t).await });
    // A tx leaves (a block took it): 2 s <= 2.5 s, room again.
    let first = f.mempool.tx_hashes_ordered()[0];
    f.mempool.remove_tx(&first).expect("pooled");
    let verdict = tokio::time::timeout(Duration::from_secs(30), waiting)
        .await
        .expect("admitted once there is room")
        .unwrap();
    assert_eq!(verdict, TxAdmission::Accepted);
    assert!(f.mempool.contains(&id_of(&txs[3])));
    assert_eq!(f.mempool.total_validation_time(), ms(3000));
}

// ── Where the timed span starts ─────────────────────────────────────────────────────────────

/// A clock that only moves when the test moves it, and counts its reads.
#[derive(Default)]
struct HandClock {
    now_ms: std::sync::atomic::AtomicU64,
    reads: AtomicUsize,
}

impl HandClock {
    fn advance(&self, by: Duration) {
        self.now_ms
            .fetch_add(by.as_millis() as u64, Ordering::SeqCst);
    }
}

impl MempoolClock for HandClock {
    fn now(&self) -> Duration {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Duration::from_millis(self.now_ms.load(Ordering::SeqCst))
    }
}

/// Whether the clock was read within a generous real-time window. Only the SEQUENCING of the
/// test depends on it: correct code leaves the clock unread for the whole window (the wait it is
/// parked in comes before the timed span), and the verdict below is judged on counted time, not
/// on how long the window was.
async fn read_within_window(clock: &HandClock) -> bool {
    for _ in 0..250 {
        if clock.reads.load(Ordering::SeqCst) > 0 {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(4)).await;
    }
    false
}

/// `before <- getMonotonicTime` is read once the state and the tx's table values are in hand
/// (`Mempool/Update.hs` L238-240), so a wait for them is not `dur`. The validation takes, in
/// order: the era history (the ledger's era), the ledger, then the era history again (the slot
/// config, after the pool snapshot, the validation context and the UTxO reads are built) and a
/// third time (the era for the capacity). Here it is parked at each of the first three in turn,
/// and the clock moves ten seconds during each wait. The validation is then timed, and took no
/// time at all: no wait, and nothing the validation did before the timed span, is charged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_waits_and_the_work_before_the_timed_span_are_not_charged() {
    let p = params();
    let f = Arc::new(fixture(ledger_with_funds(8, 0, 0, &p)));
    f.mempool
        .set_timeout_config(Some(MempoolTimeoutConfig::default()));
    let clock = Arc::new(HandClock::default());
    f.mempool.set_clock(clock.clone());

    let ledger = f.validator.ledger.clone().write_owned().await;
    let history = f.validator.era_history.clone().write_owned().await;
    let job = {
        let (f, t) = (f.clone(), tx(0));
        tokio::spawn(async move { f.validator.judge_for_admission(CONWAY, &t) })
    };

    // Parked on the era history, before the ledger.
    assert!(
        !read_within_window(&clock).await,
        "the timed span began before the validation had the era history"
    );
    clock.advance(Duration::from_secs(10));
    // The queued validation takes the history's read lock first (the lock is fair), and the
    // test's next write waits behind it: held again once the validation moves on to the ledger.
    drop(history);
    let history = f.validator.era_history.clone().write_owned().await;
    // Parked on the ledger.
    assert!(
        !read_within_window(&clock).await,
        "the timed span began before the validation had the ledger"
    );
    clock.advance(Duration::from_secs(10));
    drop(ledger);
    // Parked on the era history again, AFTER the ledger is held and the context is built.
    assert!(
        !read_within_window(&clock).await,
        "the timed span began before the validation's ledger-derived work was done"
    );
    clock.advance(Duration::from_secs(10));
    drop(history);

    let judged = tokio::time::timeout(Duration::from_secs(30), job)
        .await
        .expect("the validation finishes once it has both")
        .unwrap();
    assert!(judged.verdict.is_ok(), "a valid tx");
    let timing = judged
        .timing
        .expect("a validation that reached the ledger is timed");
    assert_eq!(
        timing.elapsed,
        Duration::ZERO,
        "the waits were charged to the tx"
    );
    assert_eq!(clock.reads.load(Ordering::SeqCst), 2, "one start, one end");
}
