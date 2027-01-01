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
    fixture, ledger_with_funds, params, tx_bytes, tx_bytes_with_script, Fixture, Shape, CONWAY,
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
    // The three txs are asked for in two requests, each with one for more ids behind it.
    let mut replies = Vec::new();
    for _ in 0..2 {
        let Some(TxSubmissionMessage::MsgRequestTxs(asked)) = next_message(&mut egress).await
        else {
            panic!("expected MsgRequestTxs");
        };
        assert!(matches!(
            next_message(&mut egress).await,
            Some(TxSubmissionMessage::MsgRequestTxIds {
                blocking: false,
                ..
            })
        ));
        let named = |id: &dugite_primitives::hash::Hash32| {
            asked.iter().any(|(_, asked)| asked == id.as_bytes())
        };
        let bodies = txs.iter().zip(&ids).filter(|(_, id)| named(id));
        replies.push(TxSubmissionMessage::MsgReplyTxs(
            bodies.map(|(t, _)| (CONWAY as u8, t.clone())).collect(),
        ));
        replies.push(TxSubmissionMessage::MsgReplyTxIds(vec![]));
    }
    for reply in replies {
        // The connection may end before the last one.
        let _ = ingress.send(Bytes::from(encode_message(&reply))).await;
    }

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

/// The same in Dijkstra, whose ledger has a failure for it as well: `MempoolFailure text`
/// (`mkEraMkMempoolApplyTxError`, ouroboros-consensus-cardano 12.0.1 `Shelley/Eras.hs` L323-324),
/// `Sum MempoolFailure 2 !> To text` (cardano-ledger 12.0.1 `Dijkstra/Rules/Mempool.hs`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_local_client_on_dijkstra_is_rejected_when_validation_is_too_slow() {
    use dugite_primitives::era::Era;
    const DIJKSTRA: u16 = 7;
    let mut p = params();
    p.protocol_version_major = 12;
    let genesis = dugite_primitives::genesis::DijkstraGenesis::shipped_for_tests();
    p.dijkstra = Some(genesis.pparams);
    let mut ledger = ledger_with_funds(8, 0, 0, &p);
    ledger.era = Era::Dijkstra;
    let f = Arc::new(fixture(ledger));
    let history = &f.validator.era_history;
    let started = history
        .write()
        .await
        .record_era_transition(Era::Dijkstra, 2);
    started.expect("valid transition");
    f.mempool
        .set_timeout_config(Some(MempoolTimeoutConfig::default()));
    f.mempool.set_clock(Arc::new(ScriptedClock {
        reads: AtomicUsize::new(0),
        durations: vec![ms(1200), ms(1600), ms(100)],
    }));
    // Its transactions are without the flag.
    let tx = |i| {
        let bytes = tx_bytes(i, plain(), &p);
        let end = bytes.len() - 2;
        assert_eq!((bytes[0], &bytes[end..]), (0x84, &[0xf5, 0xf6][..]));
        [&[0x83], &bytes[1..end], &[0xf6]].concat()
    };

    let (mut ch, mut egress, ingress) = channel(6);
    let f2 = f.clone();
    let server = tokio::spawn(async move {
        let on_accepted = super::serve::n2c_on_accepted(&f2.validator, &f2.mempool, &f2.metrics);
        LocalTxSubmissionServer::run(&mut ch, &f2.validator, on_accepted).await
    });
    for (i, took) in [(0, "1.2s"), (1, "1.6s")] {
        let bytes = tx(i);
        let id = dugite_serialization::decode_transaction(DIJKSTRA, &bytes)
            .expect("decodes")
            .hash;
        ingress
            .send(Bytes::from(submit_msg(DIJKSTRA, &bytes)))
            .await
            .unwrap();
        let text = format!(
            "MempoolTxTooSlow ({took}) HardForkGenTxId {{getHardForkGenTxId = \
             S (S (S (S (S (S (S (Z (WrapGenTxId {{unwrapGenTxId = txid: TxId \
             {{unTxId = SafeHash \"{id}\"}}}}))))))))}}"
        );
        assert_eq!(text.len(), 0xde);
        let expected = format!("820281820781820278de{}", hex::encode(text));
        assert_eq!(hex::encode(reply(&mut egress).await), expected, "{took}");
    }
    ingress
        .send(Bytes::from(submit_msg(DIJKSTRA, &tx(2))))
        .await
        .unwrap();
    assert_eq!(reply_tag(&reply(&mut egress).await), TAG_ACCEPT_TX);
    assert_eq!(f.mempool.len(), 1);
    drop(ingress);
    server.await.unwrap().expect("the server ends cleanly");
}

/// The node's validator, answering as a ledger before Conway: the mempool cannot phrase its own
/// rejection there (`mkEraMkMempoolApplyTxError` is `Nothing`).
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

/// A clock that reads as zero and logs each read into the validation's event log.
struct LoggingClock;

impl MempoolClock for LoggingClock {
    fn now(&self) -> Duration {
        super::serve::trace::note("clock_read");
        Duration::ZERO
    }
}

/// `before <- getMonotonicTime` is read once the state and the tx's table values are in hand,
/// and the phase-1 measure and its capacity check are done (`Mempool/Update.hs` L209-240), so
/// none of those, and no wait for them, is `dur`. The validation logs each of its steps and the
/// clock logs its reads into one list; the ORDER of that list is the assertion, so nothing here
/// waits on a wall clock and the result is the same however loaded the machine is. A timer
/// started before the ledger lock, after it, or anywhere before the phase-1 checks reads the
/// clock earlier in the list, one started after the rules ran later. The second read comes
/// straight after the rules, before the validation gives back the ledger and its other values.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_waits_and_the_work_before_the_timed_span_are_not_charged() {
    let p = params();
    let f = Arc::new(fixture(ledger_with_funds(8, 0, 0, &p)));
    f.mempool
        .set_timeout_config(Some(MempoolTimeoutConfig::default()));
    f.mempool.set_clock(Arc::new(LoggingClock));

    let events: super::serve::trace::Sink = Arc::default();
    let job = {
        let (f, t, sink) = (f.clone(), tx(0), events.clone());
        tokio::spawn(async move {
            super::serve::trace::begin(sink);
            let judged = f.validator.judge_for_admission(CONWAY, &t);
            super::serve::trace::end();
            judged
        })
    };
    // A hang guard only: it never decides anything but a hang.
    let judged = tokio::time::timeout(Duration::from_secs(60), job)
        .await
        .expect("the validation finishes")
        .unwrap();
    assert!(judged.verdict.is_ok(), "a valid tx");
    assert_eq!(
        judged.timing.expect("timed").elapsed,
        Duration::ZERO,
        "a clock that never moves"
    );
    assert_eq!(
        *events.lock().unwrap(),
        [
            "era_history_read",
            "ledger_acquired",
            "utxo_read",
            "slot_config_read",
            "context_built",
            "phase1_checked",
            "clock_read",
            "ledger_rules_run",
            "clock_read",
            "validation_returned",
        ]
    );
}

/// A tx is matched to, and answered under, the era of the ledger it is judged on, as consensus
/// matches it against the very state it applies it to (`applyHelper`, ouroboros-consensus
/// 5.5.0.0 `HardFork/Combinator/Mempool.hs` L493-497). The validator reads the era and then
/// waits for the ledger, and the ledger it gets may be in another era: after the block that
/// crosses a hard fork (the history follows), or after a rollback over one (the history stays
/// where it was, it is never taken back). The ledger's own era decides in both, and the rules
/// run once at most.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tx_is_judged_in_the_era_of_the_ledger_it_waited_for() {
    use dugite_primitives::era::Era;
    use dugite_primitives::hash::Hash32;

    // (the history when the tx comes, the ledger's era and the history when it is judged)
    for (before, ledger_era, history_moves) in [
        // A block crosses the fork while the tx waits.
        (Era::Conway, Era::Dijkstra, true),
        // A rollback over the fork while the tx waits: the history still says Dijkstra.
        (Era::Dijkstra, Era::Conway, false),
        // The ledger is in the new era and the history has not followed yet.
        (Era::Conway, Era::Dijkstra, false),
    ] {
        let case = format!("{before} then a ledger in {ledger_era}");
        let p = params();
        let f = Arc::new(fixture(ledger_with_funds(8, 0, 0, &p)));
        if before == Era::Dijkstra {
            let mut history = f.validator.era_history.write().await;
            history
                .record_era_transition(Era::Dijkstra, 2)
                .expect("valid transition");
        }
        let events: super::serve::trace::Sink = Arc::default();

        // The ledger is being changed.
        let mut changing = f.validator.ledger.write().await;
        let job = {
            let (f, t, sink) = (f.clone(), tx(0), events.clone());
            tokio::spawn(async move {
                super::serve::trace::begin(sink);
                let judged = f.validator.judge_for_admission(CONWAY, &t);
                super::serve::trace::end();
                judged
            })
        };
        // The validator has read the era and waits for the ledger. A hang guard only.
        tokio::time::timeout(Duration::from_secs(60), async {
            while !events.lock().unwrap().contains(&"era_history_read") {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the validator reads the era");
        // A ledger with a tip has an era of its own.
        changing.tip.point = super::body_binding_tests::point((1, Hash32::from_bytes([1; 32])));
        changing.era = ledger_era;
        if history_moves {
            // Lock order as in block application: the ledger, then the era history.
            let mut history = f.validator.era_history.write().await;
            history
                .record_era_transition(ledger_era, 2)
                .expect("valid transition");
        }
        drop(changing);

        let judged = tokio::time::timeout(Duration::from_secs(60), job)
            .await
            .expect("the validation finishes")
            .unwrap();
        assert_eq!(
            judged.judged_era,
            u16::try_from(ledger_era.to_era_index()).ok(),
            "{case}: the era of the ledger the tx was judged on"
        );
        let events = events.lock().unwrap();
        let count = |event| events.iter().filter(|e| **e == event).count();
        assert_eq!(
            count("era_history_read"),
            2,
            "{case}: matched again in the ledger's era: {events:?}"
        );
        assert!(
            count("ledger_rules_run") <= 1,
            "{case}: one judgement: {events:?}"
        );
    }
}

/// The insert puts into the pool the tx as it was judged: decoded in the era of the judgement,
/// which the charge carries, also when the era history has moved on in between (a block that
/// crosses a hard fork can be applied between the judgement and the insert).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_insert_decodes_in_the_era_of_the_judgement_across_a_fork() {
    use dugite_network::TxValidator;
    use dugite_primitives::era::Era;

    /// A validator whose era has moved to one in which no tx of this test decodes. The insert
    /// asks a validator for nothing else.
    struct Moved;
    impl TxValidator for Moved {
        fn validate_tx(
            &self,
            _era_id: u16,
            _tx_bytes: &[u8],
        ) -> Result<(), dugite_network::TxValidationError> {
            Ok(())
        }
        fn ledger_era_id(&self) -> Option<u16> {
            Some(u16::MAX)
        }
        // Not over the pool: the insert below is given the pool itself.
        fn admission_turn(
            &self,
            _: bool,
        ) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionTurn> {
            Box::pin(std::future::ready(Default::default()))
        }
        fn admission_state(&self) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionState> {
            Box::pin(std::future::ready(Default::default()))
        }
        fn room_version(&self) -> u64 {
            0
        }
        fn room_size(&self) -> (usize, usize) {
            (0, 0)
        }
        fn room_changed(&self, _: u64) -> dugite_network::BoxFuture<'_, ()> {
            Box::pin(std::future::pending())
        }
    }

    let p = params();
    let f = fixture(ledger_with_funds(8, 0, 0, &p));
    let conway = u16::try_from(Era::Conway.to_era_index()).unwrap();
    let bytes = tx(0);
    let judged = f.validator.judge_for_admission(CONWAY, &bytes);
    assert_eq!(judged.judged_era, Some(conway));
    let mut charge = judged.verdict.expect("a valid tx");

    // Without the era of the judgement the insert reads the era anew and cannot decode.
    assert!(
        super::serve::admit_n2c_tx_stamped(&Moved, &f.mempool, CONWAY, &bytes, charge, None)
            .is_err(),
        "the fixture's moved era decodes nothing"
    );
    // With it the insert does not look at the era now.
    charge.judged_era = judged.judged_era;
    let id = super::serve::admit_n2c_tx_stamped(&Moved, &f.mempool, CONWAY, &bytes, charge, None)
        .unwrap_or_else(|_| panic!("inserted in the era of the judgement"));
    assert_eq!(id, id_of(&bytes));
    assert!(f.mempool.contains(&id));
}

/// A judgement never waits for the large-decode permit under the ledger's read guard: when
/// another thread has the permit, it gives the guard back, so that a block can be applied, and
/// hands its caller the wait. The next judgement comes once the permit is free, and the wait is
/// not part of the tx's time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_validation_gives_the_ledger_back_while_another_thread_has_the_large_decode_permit() {
    let p = params();
    let f = Arc::new(fixture(ledger_with_funds(8, 0, 0, &p)));
    f.mempool
        .set_timeout_config(Some(MempoolTimeoutConfig::default()));
    f.mempool.set_clock(Arc::new(LoggingClock));

    // Another thread has the permit, as a phase-2 worker with a large program has.
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (taken, is_taken) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        // Other tests of this process reserve it for a moment each.
        let _permit = loop {
            if let Some(permit) = dugite_uplc::big_decode::try_reserve() {
                break permit;
            }
            dugite_uplc::big_decode::wait_until_free();
        };
        taken.send(()).unwrap();
        let _ = released.recv();
    });
    is_taken
        .recv_timeout(Duration::from_secs(60))
        .expect("the permit is taken");

    let events: super::serve::trace::Sink = Arc::default();
    let job = {
        // A tx with a script: only such a tx takes part.
        let script_tx = tx_bytes_with_script(
            0,
            Shape {
                fee: 3_000_000,
                ex_units: Some(dugite_primitives::transaction::ExUnits {
                    mem: 1_000_000,
                    steps: 1_000_000_000,
                }),
                reference_inputs: 0,
                datum_len: 0,
            },
            &p,
            super::large_decode_tests::large_script(),
        );
        let (f, t, sink) = (f.clone(), script_tx, events.clone());
        tokio::spawn(async move {
            super::serve::trace::begin(sink);
            // As the admission loop does it, without a pool's state.
            let judged = loop {
                let judged = f.validator.judge_for_admission(CONWAY, &t);
                match judged.verdict {
                    Err(dugite_network::AdmissionBlock::Busy(wait)) => {
                        assert!(judged.timing.is_none(), "nothing was judged or timed");
                        while !wait.up_to(Duration::MAX) {}
                    }
                    _ => break judged,
                }
            };
            super::serve::trace::end();
            judged
        })
    };
    // A hang guard only.
    tokio::time::timeout(Duration::from_secs(60), async {
        while !events.lock().unwrap().contains(&"large_decode_awaited") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the validation finds the permit taken");
    // The guard is given back: a writer gets the ledger while the validation waits.
    let writer = tokio::time::timeout(Duration::from_secs(60), f.validator.ledger.write()).await;
    drop(writer.expect("the ledger is free for a block"));
    assert!(
        !events.lock().unwrap().contains(&"ledger_rules_run") && !job.is_finished(),
        "no verdict while the permit is taken"
    );

    release.send(()).unwrap();
    holder.join().unwrap();
    let judged = tokio::time::timeout(Duration::from_secs(60), job)
        .await
        .expect("the validation finishes once the permit is free")
        .unwrap();
    assert!(
        judged.verdict.is_ok(),
        "a valid tx: {:?}",
        judged.verdict.err()
    );
    assert_eq!(
        judged.timing.expect("timed").elapsed,
        Duration::ZERO,
        "the wait is before the timed span"
    );
    let events = events.lock().unwrap();
    let count = |event| events.iter().filter(|e| **e == event).count();
    assert_eq!(count("ledger_rules_run"), 1, "judged once: {events:?}");
    // The clock here never moves, so the order is the assertion, as in the test above: the timed
    // span is that of the pass after the wait.
    let last = |event| events.iter().rposition(|e| *e == event);
    let waited = last("large_decode_awaited").expect("it waited");
    let read = events[waited..].iter().filter(|e| **e == "clock_read");
    assert_eq!(read.count(), 2, "both ends of the span: {events:?}");
}

/// A ledger sync never waits for the large-decode permit behind a submitter: a submitter that
/// finds the permit taken gives the POOL's state back before it waits, so the run loop can open
/// its sync window and apply blocks however long other threads (evaluations for RPC clients, one
/// after another) keep the permit. The tx is judged once, after the wait, and admitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sync_begins_while_a_submitter_waits_for_the_large_decode_permit() {
    let p = params();
    let f = Arc::new(fixture(ledger_with_funds(8, 0, 0, &p)));
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (taken, is_taken) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        // Other tests of this process reserve it for a moment each.
        let _permit = loop {
            if let Some(permit) = dugite_uplc::big_decode::try_reserve() {
                break permit;
            }
            dugite_uplc::big_decode::wait_until_free();
        };
        taken.send(()).unwrap();
        let _ = released.recv();
    });
    is_taken
        .recv_timeout(Duration::from_secs(60))
        .expect("the permit is taken");

    let script_tx = tx_bytes_with_script(
        0,
        Shape {
            fee: 3_000_000,
            ex_units: Some(dugite_primitives::transaction::ExUnits {
                mem: 1_000_000,
                steps: 1_000_000_000,
            }),
            reference_inputs: 0,
            datum_len: 0,
        },
        &p,
        super::large_decode_tests::large_script(),
    );
    let id = id_of(&script_tx);
    let events: super::serve::trace::Sink = Arc::default();
    let job = {
        let (f, sink) = (f.clone(), events.clone());
        tokio::spawn(async move {
            // The queue, the pool's state and the ledger are free, so the first judgement is
            // reached without a pause, on this thread.
            super::serve::trace::begin(sink);
            f.submit_n2n(&script_tx).await
        })
    };
    tokio::time::timeout(Duration::from_secs(60), async {
        while !events.lock().unwrap().contains(&"large_decode_awaited") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the submitter finds the permit taken");

    // The permit stays taken until this test gives it back, so a submitter that kept the state
    // would keep the sync out for ever: the limit only ends that hang.
    let window = tokio::time::timeout(Duration::from_secs(20), f.mempool.begin_sync())
        .await
        .expect("a sync begins while the submitter waits for the permit");
    let ledger = tokio::time::timeout(Duration::from_secs(20), f.validator.ledger.write())
        .await
        .expect("and the ledger is free for the block");
    assert!(!job.is_finished(), "the submitter still waits");
    assert!(!f.mempool.contains(&id), "nothing was admitted unjudged");
    drop(ledger);
    drop(window);

    release.send(()).unwrap();
    holder.join().unwrap();
    let verdict = tokio::time::timeout(Duration::from_secs(60), job)
        .await
        .expect("the submission ends once the permit is free")
        .unwrap();
    assert_eq!(verdict, TxAdmission::Accepted);
    assert!(f.mempool.contains(&id));
}

/// A tx that cannot make the validation decode a Plutus script takes no part in the permit: it
/// is judged while another thread has it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tx_without_scripts_is_judged_while_another_thread_has_the_large_decode_permit() {
    let p = params();
    let f = Arc::new(fixture(ledger_with_funds(8, 0, 0, &p)));
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (taken, is_taken) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        // Other tests of this process reserve it for a moment each.
        let _permit = loop {
            if let Some(permit) = dugite_uplc::big_decode::try_reserve() {
                break permit;
            }
            dugite_uplc::big_decode::wait_until_free();
        };
        taken.send(()).unwrap();
        let _ = released.recv();
    });
    is_taken
        .recv_timeout(Duration::from_secs(60))
        .expect("the permit is taken");
    let job = {
        let (f, t) = (f.clone(), tx(0));
        tokio::spawn(async move { f.validator.judge_for_admission(CONWAY, &t) })
    };
    let judged = tokio::time::timeout(Duration::from_secs(60), job)
        .await
        .expect("no wait for the permit")
        .unwrap();
    assert!(
        judged.verdict.is_ok(),
        "a valid tx: {:?}",
        judged.verdict.err()
    );
    release.send(()).unwrap();
    holder.join().unwrap();
}

thread_local! {
    /// What [`Rounds::wait`] answers, and the limits it was given.
    static WAITS: std::cell::RefCell<(std::collections::VecDeque<bool>, Vec<Duration>)> =
        const { std::cell::RefCell::new((std::collections::VecDeque::new(), Vec::new())) };
}

/// Judges in turn as `judgements` says: whether the judgement could be made.
struct Rounds {
    judgements: std::sync::Mutex<std::collections::VecDeque<bool>>,
}

impl Rounds {
    /// `false` is a wait that lasted its whole limit. No time passes in it.
    fn wait(limit: Duration) -> bool {
        WAITS.with_borrow_mut(|(answers, limits)| {
            limits.push(limit);
            answers.pop_front().expect("no more waits")
        })
    }
}

impl TxValidator for Rounds {
    fn validate_tx(&self, _: u16, _: &[u8]) -> Result<(), dugite_network::TxValidationError> {
        unreachable!("the admission loop judges through judge_for_admission")
    }
    fn judge_for_admission(&self, _: u16, _: &[u8]) -> dugite_network::TimedJudgement {
        let judged = self.judgements.lock().unwrap().pop_front();
        dugite_network::TimedJudgement {
            verdict: if judged.expect("no more judgements") {
                Ok(dugite_network::MempoolCharge::default())
            } else {
                Err(dugite_network::AdmissionBlock::Busy(
                    dugite_network::Wait::new(Self::wait),
                ))
            },
            timing: None,
            judged_era: None,
        }
    }
    fn admission_turn(
        &self,
        _: bool,
    ) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionTurn> {
        Box::pin(async { dugite_network::AdmissionTurn::default() })
    }
    fn admission_state(&self) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionState> {
        Box::pin(async { dugite_network::AdmissionState::default() })
    }
    fn room_version(&self) -> u64 {
        0
    }
    fn room_size(&self) -> (usize, usize) {
        (0, 0)
    }
    fn room_changed(&self, _: u64) -> dugite_network::BoxFuture<'_, ()> {
        unreachable!("no judgement here finds the pool full")
    }
}

/// The lines logged for a submission, and the limits of its waits. The pool refuses the first
/// `stale` judgements as out of date.
async fn lines_of_a_wait(
    judgements: &[bool],
    waits: &[bool],
    mut stale: usize,
) -> (Vec<String>, Vec<Duration>) {
    WAITS.set((waits.iter().copied().collect(), Vec::new()));
    let validator = Rounds {
        judgements: std::sync::Mutex::new(judgements.iter().copied().collect()),
    };
    let (logs, _guard) = super::forge_clock_tests::capture_logs();
    let admitted =
        dugite_network::admit_when_room("test", &validator, true, CONWAY, b"tx", |_, _| {
            if stale > 0 {
                stale -= 1;
                return Err(dugite_network::AdmitError::StaleBasis);
            }
            Ok(())
        })
        .await;
    assert!(matches!(admitted, Ok(Ok(()))), "admitted in the end");
    assert!(validator.judgements.lock().unwrap().is_empty());
    let (left, limits) = WAITS.take();
    assert!(left.is_empty(), "every wait was made");
    (
        logs.lines_with("a submitter has been waiting for a long time"),
        limits,
    )
}

/// A submitter that waits for the large-decode permit keeps every submission behind it out. A
/// wait is logged after every [`dugite_network::PARKED_LONG`] of it, with the time waited so
/// far, and not for every judgement it spans.
#[tokio::test]
async fn a_long_wait_for_the_large_decode_permit_is_logged_at_intervals() {
    let _one = super::forge_clock_tests::one_log_test_at_a_time().await;
    let long = dugite_network::PARKED_LONG;
    let assert_line = |line: &str, intervals: u64| {
        assert!(line.contains("INFO"), "{line}");
        let secs = format!("waited_secs={}", intervals * long.as_secs());
        assert!(line.contains(&secs), "{secs}: {line}");
    };

    // Three intervals over two judgements: one wait, whose time goes on.
    let (lines, limits) =
        lines_of_a_wait(&[false, false, true], &[false, false, true, false, true], 0).await;
    assert_eq!(lines.len(), 3, "{lines:?}");
    for (line, intervals) in lines.iter().zip(1..) {
        assert_line(line, intervals);
    }
    assert_eq!(limits[..3], [long; 3]);
    assert!(limits[3] <= long, "what is left of it: {limits:?}");

    // The tx was judged in between: two waits, each with its own time.
    let (lines, _) =
        lines_of_a_wait(&[false, true, false, true], &[false, true, false, true], 1).await;
    assert_eq!(lines.len(), 2, "{lines:?}");
    for line in &lines {
        assert_line(line, 1);
    }

    // Short waits say nothing.
    let (lines, limits) = lines_of_a_wait(&[false, false, true], &[true, true], 0).await;
    assert_eq!(lines, [""; 0]);
    assert!(limits[1] <= long, "what is left of it: {limits:?}");
}
