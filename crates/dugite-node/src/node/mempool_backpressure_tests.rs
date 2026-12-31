//! A tx the mempool has no room for is HELD, not dropped: its submitter waits until there is room
//! and the tx is then judged again, as Haskell's `addTx` does (ouroboros-consensus
//! release-5.4.0.1 `Mempool/Update.hs` L60-66, L196-205, L317-318).
//!
//! Every test drives the node's real validator and its real server loop (TxSubmission2 and
//! LocalTxSubmission) over a real mempool filled to the capacity Haskell computes: four txs that
//! each declare `maxTxExUnits` fill it. Every tx is fully valid, so a refusal is the mempool's.

use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::Duration;

use dugite_network::protocol::local_tx_submission::server::LocalTxSubmissionServer;
use dugite_network::protocol::txsubmission::{
    decode_message, encode_message, TxIdAndSize, TxSubmissionMessage,
};
use dugite_network::{Direction, TxAdmission, TxSubmissionServer, TxValidator};
use tokio_util::bytes::Bytes;

use super::mempool_capacity_tests::{
    fixture, ledger_with_funds, params, tx_bytes, txin, Fixture, Shape, CONWAY, MAX_TX_UNITS,
};

pub(super) const TAG_ACCEPT_TX: u64 = 1;
const TAG_REJECT_TX: u64 = 2;

fn cheap() -> Shape {
    Shape {
        fee: 3_000_000,
        ex_units: Some(MAX_TX_UNITS),
        reference_inputs: 0,
        datum_len: 0,
    }
}

fn dear() -> Shape {
    Shape {
        fee: 10_000_000,
        ..cheap()
    }
}

/// A pool filled to capacity by four txs, with funds for more.
fn full_pool() -> Arc<Fixture> {
    let p = params();
    let f = Arc::new(fixture(ledger_with_funds(8, 0, 0, &p)));
    for i in 0..4 {
        f.submit_n2c(&tx_bytes(i, cheap(), &p))
            .expect("fills the pool");
    }
    assert_eq!(f.mempool.len(), 4);
    f
}

/// What a block does: the oldest tx leaves the pool, so there is room for one more.
fn a_block_takes_the_oldest(f: &Fixture) {
    let first = f.mempool.tx_hashes_ordered()[0];
    f.mempool.remove_tx(&first).expect("pooled");
}

fn tx_id(bytes: &[u8]) -> dugite_primitives::hash::Hash32 {
    dugite_serialization::decode_transaction(CONWAY, bytes)
        .unwrap()
        .hash
}

/// `MsgSubmitTx [0, [era, #6.24(tx)]]`.
pub(super) fn submit_msg(era: u16, tx: &[u8]) -> Vec<u8> {
    let mut e = minicbor::Encoder::new(Vec::new());
    e.array(2).unwrap().u64(0).unwrap();
    e.array(2).unwrap().u16(era).unwrap();
    e.tag(minicbor::data::Tag::new(24))
        .unwrap()
        .bytes(tx)
        .unwrap();
    e.into_writer()
}

pub(super) fn reply_tag(reply: &[u8]) -> u64 {
    let mut d = minicbor::Decoder::new(reply);
    d.array().unwrap();
    d.u64().unwrap()
}

pub(super) type Egress = tokio::sync::mpsc::Receiver<(u16, Direction, Bytes)>;
pub(super) type Ingress = tokio::sync::mpsc::Sender<Bytes>;

pub(super) fn channel(
    protocol: u16,
) -> (dugite_network::mux::channel::MuxChannel, Egress, Ingress) {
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

/// N2N: a peer's tx offered to a full pool is held, and admitted once room appears, with no
/// resubmission. Before, the pool refused it and the peer, which had already handed it over,
/// never offered it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_tx_for_a_full_pool_is_held_then_admitted_without_resubmission() {
    let p = params();
    let f = full_pool();
    let peer_tx = tx_bytes(4, dear(), &p);
    let id = tx_id(&peer_tx);

    let (f2, bytes) = (f.clone(), peer_tx.clone());
    let submission = tokio::spawn(async move { f2.submit_n2n(&bytes).await });
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert!(
        !submission.is_finished(),
        "the submission waits for room instead of being decided"
    );
    assert!(!f.mempool.contains(&id));
    assert_eq!(f.mempool.len(), 4, "waiting evicts nothing");

    a_block_takes_the_oldest(&f);
    let verdict = tokio::time::timeout(Duration::from_secs(30), submission)
        .await
        .expect("admitted once there is room")
        .unwrap();
    assert_eq!(verdict, TxAdmission::Accepted);
    assert!(f.mempool.contains(&id), "held, then admitted");
    assert_eq!(f.mempool.len(), 4);
    assert_eq!(
        f.metrics
            .transactions_received
            .load(std::sync::atomic::Ordering::Relaxed),
        1,
        "offered once"
    );
}

/// N2C: a client that submits to a full pool waits, as it does with cardano-node, and is told
/// the tx was accepted once it is admitted. Before, it was sent an error at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_local_submission_to_a_full_pool_waits_and_is_then_accepted() {
    let p = params();
    let f = full_pool();
    let local_tx = tx_bytes(4, dear(), &p);
    let id = tx_id(&local_tx);

    let (mut ch, mut egress, ingress) = channel(6);
    let f2 = f.clone();
    let server = tokio::spawn(async move {
        let on_accepted = super::serve::n2c_on_accepted(&f2.validator, &f2.mempool, &f2.metrics);
        LocalTxSubmissionServer::run(&mut ch, &f2.validator, on_accepted).await
    });
    ingress
        .send(Bytes::from(submit_msg(CONWAY, &local_tx)))
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(1500), egress.recv())
            .await
            .is_err(),
        "the client is told nothing while the tx waits for room: no error, no acceptance"
    );
    assert!(!f.mempool.contains(&id));

    a_block_takes_the_oldest(&f);
    let (_, _, reply) = tokio::time::timeout(Duration::from_secs(30), egress.recv())
        .await
        .expect("a reply once there is room")
        .expect("open");
    assert_eq!(reply_tag(&reply), TAG_ACCEPT_TX);
    assert!(f.mempool.contains(&id));
    drop(ingress);
    server.await.unwrap().expect("server ends cleanly");
}

/// The next message the server sends, if one arrives within `wait`.
async fn next_message(egress: &mut Egress, wait: Duration) -> Option<TxSubmissionMessage> {
    tokio::time::timeout(wait, egress.recv())
        .await
        .ok()
        .flatten()
        .map(|(_, _, bytes)| decode_message(bytes.as_ref()).expect("a message"))
}

/// The N2N exchange while a tx waits for room stays legal for a Haskell peer: the server sends
/// nothing (no request, and so no acknowledgement) until the tx has been handled, then
/// acknowledges exactly the ids the peer offered. The peer is idle meanwhile, which has no
/// time limit (`timeLimitsTxSubmission2`, ouroboros-network-2.0.0.0
/// `TxSubmission2/Codec.hs` L83-87).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_n2n_exchange_stays_legal_while_a_tx_waits_for_room() {
    let p = params();
    let f = full_pool();
    let peer_tx = tx_bytes(4, dear(), &p);
    let id = tx_id(&peer_tx);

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
    // Nothing is unacknowledged yet: a blocking request that acknowledges nothing.
    match next_message(&mut egress, Duration::from_secs(10)).await {
        Some(TxSubmissionMessage::MsgRequestTxIds {
            blocking: true,
            ack_count: 0,
            ..
        }) => {}
        other => panic!("first request: {other:?}"),
    }
    send(TxSubmissionMessage::MsgReplyTxIds(vec![TxIdAndSize {
        era_id: CONWAY as u8,
        tx_id: *id.as_bytes(),
        size_in_bytes: peer_tx.len() as u32 + 8,
    }]))
    .await;
    match next_message(&mut egress, Duration::from_secs(10)).await {
        Some(TxSubmissionMessage::MsgRequestTxs(ids)) => {
            assert_eq!(ids, vec![(CONWAY as u8, *id.as_bytes())]);
        }
        other => panic!("tx request: {other:?}"),
    }
    // Sent ahead of the tx, so it acknowledges nothing.
    match next_message(&mut egress, Duration::from_secs(10)).await {
        Some(TxSubmissionMessage::MsgRequestTxIds {
            blocking: false,
            ack_count: 0,
            ..
        }) => {}
        other => panic!("request behind the tx request: {other:?}"),
    }
    send(TxSubmissionMessage::MsgReplyTxs(vec![(
        CONWAY as u8,
        peer_tx.clone(),
    )]))
    .await;
    send(TxSubmissionMessage::MsgReplyTxIds(vec![])).await;

    // The pool has no room: the server holds the tx and asks for nothing, in particular it does
    // not acknowledge the id of a tx it has not handled.
    assert!(
        next_message(&mut egress, Duration::from_millis(2000))
            .await
            .is_none(),
        "no request, and so no early acknowledgement, while the tx waits"
    );
    assert!(!f.mempool.contains(&id));

    a_block_takes_the_oldest(&f);
    match next_message(&mut egress, Duration::from_secs(30)).await {
        Some(TxSubmissionMessage::MsgRequestTxIds {
            blocking,
            ack_count,
            ..
        }) => {
            assert_eq!(ack_count, 1, "exactly the one id the peer offered");
            assert!(
                blocking,
                "nothing is left unacknowledged: a blocking request"
            );
        }
        other => panic!("request after the wait: {other:?}"),
    }
    assert!(
        f.mempool.contains(&id),
        "admitted before it was acknowledged"
    );

    send(TxSubmissionMessage::MsgDone).await;
    let stats = server.await.unwrap().expect("the peer ended the protocol");
    assert_eq!((stats.txs_accepted, stats.txs_rejected), (1, 0));
}

/// A tx that becomes invalid while it waits is judged against the ledger as it is when room
/// appears, and rejected with the ledger's own typed error: not admitted, not stranded, and
/// not reported as a full pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tx_that_becomes_invalid_while_waiting_is_rejected_with_its_ledger_error() {
    let p = params();
    for n2c in [true, false] {
        let f = full_pool();
        let waiting_tx = tx_bytes(4, dear(), &p);
        let id = tx_id(&waiting_tx);

        let (mut ch, mut egress, ingress) = channel(6);
        let server = {
            let f2 = f.clone();
            tokio::spawn(async move {
                let on_accepted =
                    super::serve::n2c_on_accepted(&f2.validator, &f2.mempool, &f2.metrics);
                LocalTxSubmissionServer::run(&mut ch, &f2.validator, on_accepted).await
            })
        };
        let n2n = {
            let (f2, bytes) = (f.clone(), waiting_tx.clone());
            (!n2c).then(|| tokio::spawn(async move { f2.submit_n2n(&bytes).await }))
        };
        if n2c {
            ingress
                .send(Bytes::from(submit_msg(CONWAY, &waiting_tx)))
                .await
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(1000)).await;
        assert!(egress.try_recv().is_err(), "waiting: nothing sent");

        // A block spends the funding input of the waiting tx and takes the oldest pooled tx.
        f.validator
            .ledger
            .write()
            .await
            .utxo
            .utxo_set
            .remove(&txin(4, 0x10))
            .expect("funded");
        a_block_takes_the_oldest(&f);

        if let Some(submission) = n2n {
            let verdict = tokio::time::timeout(Duration::from_secs(30), submission)
                .await
                .expect("decided once there is room")
                .unwrap();
            assert_eq!(
                verdict,
                TxAdmission::Rejected,
                "N2N: rejected by the ledger, the peer is not convicted"
            );
            // And the ledger's reason is the same typed error, not a full pool.
            match f.validator.validate_tx_for_admission(CONWAY, &waiting_tx) {
                Err(dugite_network::AdmissionBlock::Rejected(
                    dugite_network::TxValidationError::ConwayMempoolFailure { text },
                )) => assert_eq!(text, dugite_tx_admission::ALL_INPUTS_SPENT_TEXT),
                other => panic!("N2N: expected all inputs spent, got {other:?}"),
            }
        } else {
            let (_, _, reply) = tokio::time::timeout(Duration::from_secs(30), egress.recv())
                .await
                .expect("a reply once there is room")
                .expect("open");
            assert_eq!(reply_tag(&reply), TAG_REJECT_TX, "N2C: MsgRejectTx");
            // The exact rejection: `[2, ApplyTxErr]` carrying the MEMPOOL rule's one failure, as
            // the block spent the tx's only input.
            let expected_error = dugite_network::TxValidationError::ConwayMempoolFailure {
                text: dugite_tx_admission::ALL_INPUTS_SPENT_TEXT.to_string(),
            };
            let mut expected = Vec::new();
            let mut enc = minicbor::Encoder::new(&mut expected);
            enc.array(2).unwrap().u64(TAG_REJECT_TX).unwrap();
            expected.extend_from_slice(
                &dugite_network::protocol::local_tx_submission::encode::encode_apply_tx_err(
                    &expected_error,
                    CONWAY,
                ),
            );
            assert_eq!(
                hex::encode(&reply),
                hex::encode(&expected),
                "N2C: all inputs spent, byte for byte"
            );
        }
        assert!(!f.mempool.contains(&id), "never admitted");
        assert_eq!(
            f.mempool.len(),
            3,
            "only the tx the block took left the pool"
        );
        drop(ingress);
        server.await.unwrap().expect("server ends cleanly");
    }
}

/// Submitters wait their turn, in Haskell's two queues (`Mempool/Update.hs` L82-110): a peer's
/// submitter queues behind the peers ahead of it, and a local client skips the queue of peers.
/// With peer A waiting for room, peer B behind it and a local client behind them both, the room
/// that opens goes to A, then to the local client, then to B, though every tx fits the room.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn submitters_wait_in_haskells_two_queues() {
    let p = params();
    let f = full_pool();
    let (a_bytes, b_bytes, local_bytes) = (
        tx_bytes(4, dear(), &p),
        tx_bytes(5, dear(), &p),
        tx_bytes(6, dear(), &p),
    );

    let (fa, ab) = (f.clone(), a_bytes.clone());
    let peer_a = tokio::spawn(async move { fa.submit_n2n(&ab).await });
    tokio::time::sleep(Duration::from_millis(400)).await;
    let (fb, bb) = (f.clone(), b_bytes.clone());
    let peer_b = tokio::spawn(async move { fb.submit_n2n(&bb).await });
    tokio::time::sleep(Duration::from_millis(400)).await;
    let (fl, lb) = (f.clone(), local_bytes.clone());
    let local = tokio::spawn(async move {
        let tx = dugite_serialization::decode_transaction(CONWAY, &lb).unwrap();
        let size = lb.len();
        super::serve::validate_then_admit(
            &fl.validator,
            &fl.mempool,
            CONWAY,
            &lb,
            tx,
            size,
            dugite_mempool::TxOrigin::Local,
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(400)).await;

    // Room for exactly one: the first in line takes it.
    a_block_takes_the_oldest(&f);
    let a = tokio::time::timeout(Duration::from_secs(30), peer_a)
        .await
        .expect("A is served first")
        .unwrap();
    assert_eq!(a, TxAdmission::Accepted);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !peer_b.is_finished() && !local.is_finished(),
        "the pool is full again"
    );

    // Room for one more: the local client, which skipped the queue of peers, is served before B.
    a_block_takes_the_oldest(&f);
    let l = tokio::time::timeout(Duration::from_secs(30), local)
        .await
        .expect("the local client is served next")
        .unwrap();
    assert!(matches!(l, Ok(Ok(_))), "{l:?}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!peer_b.is_finished(), "B waits for the next room");
    assert!(f.mempool.contains(&tx_id(&a_bytes)));
    assert!(f.mempool.contains(&tx_id(&local_bytes)));
    assert!(!f.mempool.contains(&tx_id(&b_bytes)));

    a_block_takes_the_oldest(&f);
    let b = tokio::time::timeout(Duration::from_secs(30), peer_b)
        .await
        .expect("B is served last")
        .unwrap();
    assert_eq!(b, TxAdmission::Accepted);
}

/// A responder that answers every message with `PONG`: ChainSync's and BlockFetch's place in
/// the connection test below. Each runs on its own task, as the real ones do.
fn echo_responder() -> super::peer_connection::ServerProtocolTaskFn {
    use super::peer_connection::ServerProtocolOutcome;
    Arc::new(
        move |mut channel, cancel: tokio_util::sync::CancellationToken| {
            Box::pin(async move {
                loop {
                    tokio::select! {
                        msg = channel.recv() => {
                            if msg.is_err() {
                                return ServerProtocolOutcome::Failed("bearer closed".into());
                            }
                            if channel.send(b"\x44PONG".to_vec()).await.is_err() {
                                return ServerProtocolOutcome::Failed("send failed".into());
                            }
                        }
                        _ = cancel.cancelled() => return ServerProtocolOutcome::Cancelled,
                    }
                }
            })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = ServerProtocolOutcome> + Send>,
                >
        },
    )
}

fn idle_responder() -> super::peer_connection::ServerProtocolTaskFn {
    use super::peer_connection::ServerProtocolOutcome;
    Arc::new(move |_ch, cancel: tokio_util::sync::CancellationToken| {
        Box::pin(async move {
            cancel.cancelled().await;
            ServerProtocolOutcome::Cancelled
        })
            as std::pin::Pin<Box<dyn std::future::Future<Output = ServerProtocolOutcome> + Send>>
    })
}

/// `MsgKeepAlive cookie`.
fn keep_alive(cookie: u16) -> Vec<u8> {
    let mut e = minicbor::Encoder::new(Vec::new());
    e.array(2).unwrap().u64(0).unwrap().u16(cookie).unwrap();
    e.into_writer()
}

/// A request and its answer on a channel, within `wait`.
async fn ask(
    ch: &mut dugite_network::mux::channel::MuxChannel,
    request: Vec<u8>,
    wait: Duration,
) -> Vec<u8> {
    ch.send(request).await.expect("sent");
    tokio::time::timeout(wait, ch.recv())
        .await
        .expect("the protocol answers while a tx-submission handler waits for room")
        .expect("an answer")
        .to_vec()
}

/// The next TxSubmission2 message on a peer-side channel.
async fn next_on(ch: &mut dugite_network::mux::channel::MuxChannel) -> TxSubmissionMessage {
    let bytes = tokio::time::timeout(Duration::from_secs(30), ch.recv())
        .await
        .expect("a message")
        .expect("the connection is alive");
    decode_message(bytes.as_ref()).expect("a message")
}

/// One real connection (a mux over TCP, with the node's own responder tasks, one per protocol):
/// the TxSubmission2 handler is parked on a tx the full pool has no room for, and over the SAME
/// connection ChainSync and BlockFetch keep being answered and KeepAlive keeps ponging. Haskell
/// can park the handler for as long as it takes because each mini-protocol is its own thread
/// behind its own ingress queue; so here: the ingress loop delivers with `try_send` and never
/// awaits a handler, and nothing the parked handler holds is shared with another protocol.
/// When room appears the tx is admitted and acknowledged, and the connection is still alive.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_parked_tx_handler_leaves_the_rest_of_the_connection_running() {
    use dugite_network::mux::Mux;
    use dugite_network::protocol::{
        PROTOCOL_N2N_BLOCKFETCH, PROTOCOL_N2N_CHAINSYNC, PROTOCOL_N2N_KEEPALIVE,
        PROTOCOL_N2N_PEERSHARING, PROTOCOL_N2N_TXSUBMISSION,
    };
    use dugite_network::TcpBearer;

    let p = params();
    let f = full_pool();
    let peer_tx = tx_bytes(4, dear(), &p);
    let id = tx_id(&peer_tx);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listen_addr = listener.local_addr().unwrap();
    let accept = tokio::spawn(async move { listener.accept().await });
    let client_stream = tokio::net::TcpStream::connect(listen_addr).await.unwrap();
    let (server_stream, _) = accept.await.unwrap().unwrap();

    // The node's end: the five responder channels of an accepted connection.
    let mut srv_mux = Mux::new(TcpBearer::new(server_stream).unwrap(), false);
    let cs = srv_mux.subscribe(PROTOCOL_N2N_CHAINSYNC, Direction::ResponderDir, 512 * 1024);
    let bf = srv_mux.subscribe(
        PROTOCOL_N2N_BLOCKFETCH,
        Direction::ResponderDir,
        24 * 1024 * 1024,
    );
    let tx = srv_mux.subscribe(
        PROTOCOL_N2N_TXSUBMISSION,
        Direction::ResponderDir,
        8 * 1024 * 1024,
    );
    let ka = srv_mux.subscribe(PROTOCOL_N2N_KEEPALIVE, Direction::ResponderDir, 65536);
    let ps = srv_mux.subscribe(PROTOCOL_N2N_PEERSHARING, Direction::ResponderDir, 65536);
    let srv_handle = srv_mux.take_handle();
    let srv_task = tokio::spawn(async move { srv_mux.run().await });
    let mut conn = super::peer_connection::PeerConnection::fake_with_server_channels(
        listen_addr,
        "127.0.0.1:1".parse().unwrap(),
        cs,
        bf,
        tx,
        ka,
        ps,
        srv_task,
        srv_handle,
    );

    // The same validator over the same ledger and pool, as the node's connection manager holds it.
    let validator: Arc<dyn dugite_network::TxValidator> =
        Arc::new(super::serve::LedgerTxValidator {
            ledger: f.validator.ledger.clone(),
            slot_config: f.validator.slot_config,
            metrics: f.metrics.clone(),
            mempool: Some(f.mempool.clone()),
            network: f.validator.network,
            era_history: f.validator.era_history.clone(),
        });
    conn.start_server_protocols(
        echo_responder(),
        echo_responder(),
        super::connection_lifecycle::txsubmission_server_task(
            listen_addr,
            f.mempool.clone(),
            f.metrics.clone(),
            validator,
            // `NoTxSubmissionInitDelay`: these tests are not about the wait.
            std::time::Duration::ZERO,
        ),
        super::connection_lifecycle::keepalive_server_task(listen_addr),
        idle_responder(),
        None,
    )
    .expect("start server protocols");

    // The peer's end.
    let mut cli_mux = Mux::new(TcpBearer::new(client_stream).unwrap(), true);
    let mut cli_cs = cli_mux.subscribe(PROTOCOL_N2N_CHAINSYNC, Direction::InitiatorDir, 512 * 1024);
    let mut cli_bf = cli_mux.subscribe(
        PROTOCOL_N2N_BLOCKFETCH,
        Direction::InitiatorDir,
        24 * 1024 * 1024,
    );
    let mut cli_tx = cli_mux.subscribe(
        PROTOCOL_N2N_TXSUBMISSION,
        Direction::InitiatorDir,
        8 * 1024 * 1024,
    );
    let mut cli_ka = cli_mux.subscribe(PROTOCOL_N2N_KEEPALIVE, Direction::InitiatorDir, 65536);
    let cli_task = tokio::spawn(async move { cli_mux.run().await });

    let wait = Duration::from_secs(10);

    // Offer the peer's tx, as a Haskell peer does, and hand it over when asked.
    cli_tx
        .send(encode_message(&TxSubmissionMessage::MsgInit))
        .await
        .unwrap();
    match next_on(&mut cli_tx).await {
        TxSubmissionMessage::MsgRequestTxIds {
            blocking: true,
            ack_count: 0,
            ..
        } => {}
        other => panic!("first request: {other:?}"),
    }
    cli_tx
        .send(encode_message(&TxSubmissionMessage::MsgReplyTxIds(vec![
            TxIdAndSize {
                era_id: CONWAY as u8,
                tx_id: *id.as_bytes(),
                size_in_bytes: peer_tx.len() as u32 + 8,
            },
        ])))
        .await
        .unwrap();
    match next_on(&mut cli_tx).await {
        TxSubmissionMessage::MsgRequestTxs(ids) => {
            assert_eq!(ids, vec![(CONWAY as u8, *id.as_bytes())]);
        }
        other => panic!("tx request: {other:?}"),
    }
    match next_on(&mut cli_tx).await {
        TxSubmissionMessage::MsgRequestTxIds {
            blocking: false,
            ack_count: 0,
            ..
        } => {}
        other => panic!("request behind the tx request: {other:?}"),
    }
    cli_tx
        .send(encode_message(&TxSubmissionMessage::MsgReplyTxs(vec![(
            CONWAY as u8,
            peer_tx.clone(),
        )])))
        .await
        .unwrap();
    cli_tx
        .send(encode_message(&TxSubmissionMessage::MsgReplyTxIds(vec![])))
        .await
        .unwrap();

    // The handler is now parked: the pool is full, so it sends nothing on TxSubmission2.
    assert!(
        tokio::time::timeout(Duration::from_secs(1), cli_tx.recv())
            .await
            .is_err(),
        "the tx-submission handler is parked: no request and no acknowledgement"
    );
    assert!(!f.mempool.contains(&id));

    // Meanwhile the rest of the connection runs: many rounds on every other protocol.
    for round in 0..20u16 {
        assert_eq!(
            &ask(&mut cli_cs, b"\x44PING".to_vec(), wait).await[..],
            b"\x44PONG",
            "ChainSync round {round}"
        );
        assert_eq!(
            &ask(&mut cli_bf, b"\x44PING".to_vec(), wait).await[..],
            b"\x44PONG",
            "BlockFetch round {round}"
        );
        let pong = ask(&mut cli_ka, keep_alive(round), wait).await;
        assert_eq!(reply_tag(&pong), 1, "KeepAlive round {round} is a response");
        assert!(!f.mempool.contains(&id), "still parked after round {round}");
    }
    assert!(
        !conn.cancel_token_for_test().is_cancelled(),
        "a parked tx-submission handler does not tear the connection down"
    );

    // Room appears: the tx is admitted and its id acknowledged, with the connection still serving.
    a_block_takes_the_oldest(&f);
    match next_on(&mut cli_tx).await {
        TxSubmissionMessage::MsgRequestTxIds { ack_count, .. } => {
            assert_eq!(ack_count, 1, "exactly the id the peer offered");
        }
        other => panic!("request after the wait: {other:?}"),
    }
    assert!(f.mempool.contains(&id), "admitted with no resubmission");
    assert_eq!(
        &ask(&mut cli_cs, b"\x44PING".to_vec(), wait).await[..],
        b"\x44PONG"
    );
    let pong = ask(&mut cli_ka, keep_alive(99), wait).await;
    assert_eq!(reply_tag(&pong), 1);

    conn.shutdown().await;
    cli_task.abort();
}

// -----------------------------------------------------------------------------
// The measure and the capacity come from one snapshot of the ledger's parameters
// -----------------------------------------------------------------------------

use dugite_primitives::transaction::ExUnits;

/// Haskell writes the ledger state and the capacity together when the mempool syncs and judges a
/// tx against both from one snapshot (`Impl/Common.hs` L512, `Update.hs` L209, L423-425), so a
/// tx within the per-tx limits never meets a capacity from other parameters. The node refreshes
/// its copy of the capacity only after the block apply that changed the parameters has released
/// the ledger lock: a tx judged in between, legal under the new per-tx limit but over the old
/// capacity, was refused for room on an EMPTY pool, and (nothing leaving the pool ever waking
/// it) parked for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tx_judged_between_a_parameter_change_and_the_capacity_refresh_is_not_parked_forever() {
    let p_old = params();
    let mut p_new = params();
    // The per-tx limit rises above twice the OLD block capacity (2 x 62M = 124M).
    p_new.max_tx_ex_units = ExUnits {
        mem: 140_000_000,
        steps: 10_000_000_000,
    };
    p_new.max_block_ex_units = ExUnits {
        mem: 150_000_000,
        steps: 20_000_000_000,
    };
    let f = Arc::new(fixture(ledger_with_funds(4, 0, 0, &p_old)));
    assert_eq!(f.mempool.capacity_measure().ex_mem, 124_000_000);

    // The block apply wrote the new parameters; the capacity refresh has not run yet.
    f.validator.ledger.write().await.epochs.protocol_params = p_new.clone();
    let tx = tx_bytes(
        0,
        Shape {
            fee: 12_000_000,
            ex_units: Some(ExUnits {
                mem: 140_000_000,
                steps: 10_000_000_000,
            }),
            reference_inputs: 0,
            datum_len: 0,
        },
        &p_new,
    );
    let id = tx_id(&tx);
    let f2 = f.clone();
    let submission = tokio::spawn(async move { f2.submit_n2n(&tx).await });
    let verdict = tokio::time::timeout(Duration::from_secs(5), submission)
        .await
        .expect("judged against the new parameters' capacity, not parked for the late refresh")
        .unwrap();
    assert_eq!(verdict, TxAdmission::Accepted);
    assert!(f.mempool.contains(&id));
}

/// A tx judged under the old parameters is admitted or refused against the capacity it was
/// judged under, never against the shared copy the node task has since moved to other
/// parameters. Here the parameters change between the judgement and the insert and LOWER the
/// capacity below the tx's measure (and its per-tx limit): Haskell's `tryAddTx` ran on the old
/// snapshot and admits it (the sync that follows revalidates it), and so must dugite. Before,
/// the insert read the lowered shared copy, refused the tx for room, and the submitter parked
/// holding both turns (on an empty pool, for good).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tx_judged_before_a_parameter_change_is_inserted_against_its_own_capacity() {
    let p_old = params();
    let mut p_new = params();
    p_new.max_tx_ex_units = ExUnits {
        mem: 1_000_000,
        steps: 1_000_000_000,
    };
    p_new.max_block_ex_units = ExUnits {
        mem: 2_000_000,
        steps: 2_000_000_000,
    };
    let f = fixture(ledger_with_funds(4, 0, 0, &p_old));
    let tx = tx_bytes(0, cheap(), &p_old);
    let id = tx_id(&tx);

    let stamp = f.validator.admission_stamp();
    let charge = f
        .validator
        .validate_tx_for_admission(CONWAY, &tx)
        .expect("judged under the old parameters");

    // The block apply installs the new parameters and the node task refreshes the shared copy.
    f.validator.ledger.write().await.epochs.protocol_params = p_new.clone();
    f.mempool.update_capacity_from_params(
        &p_new,
        dugite_primitives::era::Era::Conway,
        dugite_mempool::TxMeasure::default(),
    );
    assert!(
        f.mempool.capacity_measure().ex_mem < 16_500_000,
        "the shared capacity is now below the tx's measure"
    );

    let admitted =
        super::serve::admit_n2c_tx_stamped(&f.validator, &f.mempool, CONWAY, &tx, charge, stamp);
    assert_eq!(admitted.expect("admitted against its own snapshot"), id);
    assert!(f.mempool.contains(&id));
}

/// Judging is a pure read: it moves neither the shared capacity nor the admission generation,
/// whichever parameters the ledger holds. (The rollback's accounting of the generation relies
/// on only the pass and the apply path advancing it, `handle_ledger_rollback_boxed`.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn judging_a_tx_writes_neither_the_shared_capacity_nor_the_generation() {
    let p_old = params();
    let mut p_new = params();
    p_new.max_block_ex_units = ExUnits {
        mem: 150_000_000,
        steps: 30_000_000_000,
    };
    let f = fixture(ledger_with_funds(4, 0, 0, &p_old));
    f.validator.ledger.write().await.epochs.protocol_params = p_new;
    let generation = f.mempool.phase2_generation();
    let capacity = f.mempool.capacity_measure();
    let tx = tx_bytes(0, cheap(), &p_old);
    let charge = f
        .validator
        .validate_tx_for_admission(CONWAY, &tx)
        .expect("judged");
    assert_eq!(f.mempool.phase2_generation(), generation);
    assert_eq!(f.mempool.capacity_measure(), capacity);
    let judged = charge
        .capacity
        .expect("the judged capacity travels with the charge");
    assert_eq!(
        judged.ex_steps, 60_000_000_000,
        "computed from the parameters it read"
    );
}

/// A tx over the capacity but within the per-tx limits, reached through a CONSISTENT snapshot
/// (the real validator and measure: the per-tx limit is above twice the block capacity at park
/// time), parks on an empty pool. A later epoch's parameters raise the block limit, so the
/// capacity grows; Haskell's adder stays parked, because the pool's (count, bytes) has not
/// changed (`Update.hs` L202-205). A stray room notification does not move it either.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_never_fitting_tx_on_an_empty_pool_stays_parked_after_capacity_grows() {
    let mut p_a = params();
    // Twice the block's steps is 4B, the per-tx limit 10B: the tx is legal but never fits.
    p_a.max_block_ex_units = ExUnits {
        mem: 62_000_000,
        steps: 2_000_000_000,
    };
    let p_b = params();
    let f = Arc::new(fixture(ledger_with_funds(4, 0, 0, &p_a)));
    assert_eq!(f.mempool.capacity_measure().ex_steps, 4_000_000_000);
    let tx = tx_bytes(0, cheap(), &p_a);
    let id = tx_id(&tx);

    let f2 = f.clone();
    let submission = tokio::spawn(async move { f2.submit_n2n(&tx).await });
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert!(!submission.is_finished(), "it does not fit: parked");
    assert_eq!(f.mempool.room_size(), (0, 0), "on an empty pool");

    // The next epoch's parameters, and the sync that recomputes the capacity.
    f.validator.ledger.write().await.epochs.protocol_params = p_b.clone();
    f.mempool.update_capacity_from_params(
        &p_b,
        dugite_primitives::era::Era::Conway,
        dugite_mempool::TxMeasure::default(),
    );
    assert_eq!(f.mempool.capacity_measure().ex_steps, 40_000_000_000);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!submission.is_finished(), "the larger capacity woke nobody");

    // Nor does a stray notification with the pool's size unchanged.
    f.mempool.signal_room_for_test();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !submission.is_finished(),
        "a spurious wake re-judges nothing"
    );
    assert!(!f.mempool.contains(&id));
    assert_eq!(f.mempool.room_size(), (0, 0));

    // It is alive, not hung: once the pool's size changes, the next wake judges it again,
    // against the capacity now in force, and it is admitted.
    let mut other = dugite_primitives::transaction::Transaction::empty_with_hash(
        dugite_primitives::hash::Hash32::from_bytes([0xEE; 32]),
    );
    other.era = dugite_primitives::era::Era::Conway;
    other.body.inputs = vec![txin(3, 0x77)];
    f.mempool.add_tx(other.hash, other, 100).expect("pooled");
    assert_ne!(f.mempool.room_size(), (0, 0));
    f.mempool.signal_room_for_test();
    let verdict = tokio::time::timeout(Duration::from_secs(10), submission)
        .await
        .expect("re-judged once the pool's size changed")
        .unwrap();
    assert_eq!(verdict, TxAdmission::Accepted);
    assert!(f.mempool.contains(&id));
}

// -----------------------------------------------------------------------------
// A submitter whose connection goes away gives up both of its places in the queues
// -----------------------------------------------------------------------------
//
// Haskell cancels the mini-protocol thread when the mux ends or the connection is torn down,
// and the `withMVar` turns release on that exception. The submitter parked on a full pool must
// release its places the same way, at once, not when something else eventually sweeps.

/// The node's validator, plus a signal for the moment a submitter parks for room. The submitter
/// raises the parked gauge and then asks the validator `room_changed`, so that call is the park
/// event itself: a test that waits on it synchronises with the park instead of sampling for it.
struct ParkSignalling {
    inner: super::serve::LedgerTxValidator,
    parked: Arc<tokio::sync::Notify>,
}

impl TxValidator for ParkSignalling {
    fn validate_tx(
        &self,
        era_id: u16,
        tx_bytes: &[u8],
    ) -> Result<(), dugite_network::TxValidationError> {
        self.inner.validate_tx(era_id, tx_bytes)
    }
    fn ledger_era_id(&self) -> Option<u16> {
        self.inner.ledger_era_id()
    }
    fn validate_tx_for_admission(
        &self,
        era_id: u16,
        tx_bytes: &[u8],
    ) -> Result<dugite_network::MempoolCharge, dugite_network::AdmissionBlock> {
        self.inner.validate_tx_for_admission(era_id, tx_bytes)
    }
    fn admission_turn(
        &self,
        remote: bool,
    ) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionTurn> {
        self.inner.admission_turn(remote)
    }
    fn admission_state(&self) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionState> {
        self.inner.admission_state()
    }
    fn room_version(&self) -> u64 {
        self.inner.room_version()
    }
    fn room_size(&self) -> (usize, usize) {
        self.inner.room_size()
    }
    fn room_changed(&self, seen: u64) -> dugite_network::BoxFuture<'_, ()> {
        self.parked.notify_one();
        self.inner.room_changed(seen)
    }
    fn admission_stamp(&self) -> Option<u64> {
        self.inner.admission_stamp()
    }
}

/// What a test needs of an accepted N2N connection with one tx parked on a full pool.
struct ParkedPeer {
    conn: super::peer_connection::PeerConnection,
    /// The peer's end of the bearer: aborting it closes the socket.
    peer_mux: tokio::task::JoinHandle<Result<(), dugite_network::MuxError>>,
    _peer_tx: dugite_network::mux::channel::MuxChannel,
    id: dugite_primitives::hash::Hash32,
}

/// Accept a connection over a real socket whose peer delivers `tx` to the full pool in `f`.
async fn peer_with_a_parked_tx(f: &Arc<Fixture>, tx: &[u8]) -> ParkedPeer {
    parked_peer(f, tx, false).await
}

/// [`peer_with_a_parked_tx`] over a connection WE opened (`outbound`: the production
/// `PeerConnection::connect`) or one we accepted (`PeerConnection::accept`). Either way the mux
/// task, the handshake and the release of the responders when the mux ends are the production
/// ones; the peer is a mux of its own that handshakes and sends the tx.
async fn parked_peer(f: &Arc<Fixture>, tx: &[u8], outbound: bool) -> ParkedPeer {
    use dugite_network::handshake::n2n::N2NVersionData;
    use dugite_network::handshake::{run_n2n_handshake_client, run_n2n_handshake_server};
    use dugite_network::mux::Mux;
    use dugite_network::protocol::{PROTOCOL_HANDSHAKE, PROTOCOL_N2N_TXSUBMISSION};
    use dugite_network::TcpBearer;

    const MAGIC: u64 = 42;
    let id = tx_id(tx);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listen_addr = listener.local_addr().unwrap();
    let mut conn;
    let mut cli_tx;
    let peer_mux;
    if outbound {
        // We dial; the peer is the listener's side of the socket and answers the handshake.
        let dial = tokio::spawn(super::peer_connection::PeerConnection::connect(
            listen_addr,
            MAGIC,
            false,
            false,
            None,
            None,
        ));
        let (stream, _) = listener.accept().await.unwrap();
        let mut peer = Mux::new(TcpBearer::new(stream).unwrap(), false);
        let mut hs_ch = peer.subscribe(PROTOCOL_HANDSHAKE, Direction::ResponderDir, 64 * 1024);
        cli_tx = peer.subscribe(
            PROTOCOL_N2N_TXSUBMISSION,
            Direction::InitiatorDir,
            8 * 1024 * 1024,
        );
        peer_mux = tokio::spawn(async move { peer.run().await });
        run_n2n_handshake_server(&mut hs_ch, &N2NVersionData::new(MAGIC, false, false))
            .await
            .expect("the peer's handshake");
        conn = dial
            .await
            .unwrap()
            .expect("the dialled connection completed its handshake");
    } else {
        // The connection is the PRODUCTION one: `PeerConnection::accept` builds the mux,
        // spawns the task that cancels the responders when the mux ends, and runs the
        // handshake. Nothing of that wiring is a test copy.
        let accept = tokio::spawn(async move {
            let (stream, peer) = listener.accept().await.unwrap();
            super::peer_connection::PeerConnection::accept(stream, peer, MAGIC, false, false).await
        });
        let client_stream = tokio::net::TcpStream::connect(listen_addr).await.unwrap();

        // The peer: a mux with the handshake and the TxSubmission2 initiator channels.
        let mut cli_mux = Mux::new(TcpBearer::new(client_stream).unwrap(), true);
        let mut hs_ch = cli_mux.subscribe(PROTOCOL_HANDSHAKE, Direction::InitiatorDir, 64 * 1024);
        cli_tx = cli_mux.subscribe(
            PROTOCOL_N2N_TXSUBMISSION,
            Direction::InitiatorDir,
            8 * 1024 * 1024,
        );
        peer_mux = tokio::spawn(async move { cli_mux.run().await });
        run_n2n_handshake_client(&mut hs_ch, &N2NVersionData::new(MAGIC, false, false))
            .await
            .expect("the peer's handshake");
        conn = accept
            .await
            .unwrap()
            .expect("the accepted connection completed its handshake");
    }
    let parked = Arc::new(tokio::sync::Notify::new());
    let validator: Arc<dyn dugite_network::TxValidator> = Arc::new(ParkSignalling {
        inner: super::serve::LedgerTxValidator {
            ledger: f.validator.ledger.clone(),
            slot_config: f.validator.slot_config,
            metrics: f.metrics.clone(),
            mempool: Some(f.mempool.clone()),
            network: f.validator.network,
            era_history: f.validator.era_history.clone(),
        },
        parked: parked.clone(),
    });
    conn.start_server_protocols(
        echo_responder(),
        echo_responder(),
        super::connection_lifecycle::txsubmission_server_task(
            listen_addr,
            f.mempool.clone(),
            f.metrics.clone(),
            validator,
            // `NoTxSubmissionInitDelay`: these tests are not about the wait.
            std::time::Duration::ZERO,
        ),
        super::connection_lifecycle::keepalive_server_task(listen_addr),
        idle_responder(),
        None,
    )
    .expect("start server protocols");

    cli_tx
        .send(encode_message(&TxSubmissionMessage::MsgInit))
        .await
        .unwrap();
    assert!(matches!(
        next_on(&mut cli_tx).await,
        TxSubmissionMessage::MsgRequestTxIds { .. }
    ));
    cli_tx
        .send(encode_message(&TxSubmissionMessage::MsgReplyTxIds(vec![
            TxIdAndSize {
                era_id: CONWAY as u8,
                tx_id: *id.as_bytes(),
                size_in_bytes: tx.len() as u32 + 8,
            },
        ])))
        .await
        .unwrap();
    assert!(matches!(
        next_on(&mut cli_tx).await,
        TxSubmissionMessage::MsgRequestTxs(_)
    ));
    cli_tx
        .send(encode_message(&TxSubmissionMessage::MsgReplyTxs(vec![(
            CONWAY as u8,
            tx.to_vec(),
        )])))
        .await
        .unwrap();
    // Return only once the submitter has parked: its tx crosses the mux and the validation
    // before it reaches the wait, and a caller that looks at the parked state sooner races it.
    tokio::time::timeout(Duration::from_secs(60), parked.notified())
        .await
        .expect("the peer's tx was never parked on the full pool");
    ParkedPeer {
        conn,
        peer_mux,
        _peer_tx: cli_tx,
        id,
    }
}

/// The submitter holds its turn: it is parked, not decided. Each queue is probed on its own
/// (`turns_held_for_test`): a local client holds the global turn only, a peer's submitter both.
async fn assert_turn_is_held(f: &Fixture, id: &dugite_primitives::hash::Hash32, remote: bool) {
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!f.mempool.contains(id), "the tx is parked, not admitted");
    assert_eq!(
        f.mempool.turns_held_for_test(),
        (remote, true),
        "(remote turn, global turn) held by the parked submitter"
    );
}

/// Both queues are free: the remote turn and then the global one are taken within `within`.
/// Returns how long that took.
async fn assert_both_queues_free(f: &Fixture, within: Duration) -> Duration {
    let start = std::time::Instant::now();
    for origin in [
        dugite_mempool::TxOrigin::Remote,
        dugite_mempool::TxOrigin::Local,
    ] {
        let turn = tokio::time::timeout(within, f.mempool.enter_admission_queue(origin))
            .await
            .unwrap_or_else(|_| panic!("a queue is still held ({within:?})"));
        drop(turn);
    }
    assert_eq!(f.mempool.turns_held_for_test(), (false, false));
    start.elapsed()
}

/// After the release, a new peer tx is admitted by one removal, and the dropped tx never is.
async fn a_new_peer_tx_is_admitted_and_the_old_one_never_was(
    f: &Arc<Fixture>,
    dropped: &dugite_primitives::hash::Hash32,
) {
    let p = params();
    let b = tx_bytes(5, dear(), &p);
    let b_id = tx_id(&b);
    let (f2, bb) = (f.clone(), b.clone());
    let submission = tokio::spawn(async move { f2.submit_n2n(&bb).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!submission.is_finished(), "B waits for room");
    a_block_takes_the_oldest(f);
    let verdict = tokio::time::timeout(Duration::from_secs(30), submission)
        .await
        .expect("B is admitted by one removal")
        .unwrap();
    assert_eq!(verdict, TxAdmission::Accepted);
    assert!(f.mempool.contains(&b_id));
    assert!(
        !f.mempool.contains(dropped),
        "the dropped tx was never admitted"
    );
}

/// The peer's socket closes while its tx is parked. The mux ends and the connection's tasks are
/// cancelled at once, with no sweep and no `shutdown()`: the release is prompt, as it is in
/// Haskell where the mux job pool cancels the mini-protocol threads.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_socket_closed_while_its_tx_is_parked_frees_both_queues_at_once() {
    let p = params();
    let f = full_pool();
    let a = tx_bytes(4, dear(), &p);
    let peer = peer_with_a_parked_tx(&f, &a).await;
    assert_turn_is_held(&f, &peer.id, true).await;

    peer.peer_mux.abort();
    let _ = peer.peer_mux.await;
    let took = assert_both_queues_free(&f, Duration::from_secs(5)).await;
    eprintln!("MEASURED socket close -> both queues free: {took:?}");
    // Only the responders are cancelled. The connection's own token, which the CLIENT tasks
    // hang off, is not: their teardown is what it was before (the dead-connection sweep).
    assert!(
        !peer.conn.cancel_token_for_test().is_cancelled(),
        "a bearer death does not cancel the client tasks' token"
    );
    a_new_peer_tx_is_admitted_and_the_old_one_never_was(&f, &peer.id).await;
    drop(peer.conn);
}

/// The same, over a connection WE opened (`PeerConnection::connect`): its mux task is
/// supervised by the same helper, and the release at socket death must hold there too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_outbound_peer_socket_closed_while_its_tx_is_parked_frees_both_queues_at_once() {
    let p = params();
    let f = full_pool();
    let a = tx_bytes(4, dear(), &p);
    let peer = parked_peer(&f, &a, true).await;
    assert_turn_is_held(&f, &peer.id, true).await;

    peer.peer_mux.abort();
    let _ = peer.peer_mux.await;
    let took = assert_both_queues_free(&f, Duration::from_secs(5)).await;
    eprintln!("MEASURED outbound socket close -> both queues free: {took:?}");
    assert!(
        !peer.conn.cancel_token_for_test().is_cancelled(),
        "a bearer death does not cancel the client tasks' token"
    );
    a_new_peer_tx_is_admitted_and_the_old_one_never_was(&f, &peer.id).await;
    drop(peer.conn);
}

/// The submitter gauges count a parked tx, and both are documented where operators look.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_submitter_gauges_count_a_parked_tx_and_are_documented() {
    fn gauge(text: &str, name: &str) -> u64 {
        assert!(
            text.contains(&format!("# TYPE {name} gauge")),
            "{name} is exposed as a gauge"
        );
        text.lines()
            .find_map(|l| l.strip_prefix(&format!("{name} ")))
            .unwrap_or_else(|| panic!("{name} has a sample"))
            .trim()
            .parse()
            .expect("the sample is an integer")
    }
    let p = params();
    let f = full_pool();
    let a = tx_bytes(4, dear(), &p);
    let peer = peer_with_a_parked_tx(&f, &a).await;
    // The statics are process-wide (other tests in this process may add to them): at least the
    // one parked here. `peer_with_a_parked_tx` returned only once the submitter had parked, so
    // one read is enough.
    let text = crate::metrics::NodeMetrics::new().to_prometheus();
    assert!(gauge(&text, "dugite_mempool_submitters_parked") >= 1);
    assert!(gauge(&text, "dugite_mempool_submitters_queued") >= 1);

    let docs = include_str!("../../../../docs/src/running/monitoring.md");
    for name in [
        "dugite_mempool_submitters_queued",
        "dugite_mempool_submitters_parked",
    ] {
        assert!(
            docs.contains(&format!("| `{name}` |")),
            "{name} is in docs/src/running/monitoring.md"
        );
    }
    drop(peer.conn);
}

/// The connection is shut down (the dead-connection sweep's path) while its tx is parked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_connection_shut_down_while_its_tx_is_parked_frees_both_queues() {
    let p = params();
    let f = full_pool();
    let a = tx_bytes(4, dear(), &p);
    let mut peer = peer_with_a_parked_tx(&f, &a).await;
    assert_turn_is_held(&f, &peer.id, true).await;

    peer.conn.shutdown().await;
    assert_both_queues_free(&f, Duration::from_secs(5)).await;
    a_new_peer_tx_is_admitted_and_the_old_one_never_was(&f, &peer.id).await;
    peer.peer_mux.abort();
}

/// A connection dropped WITHOUT `shutdown()` does not leave a parked submitter holding both
/// turns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_connection_dropped_without_shutdown_frees_both_queues() {
    let p = params();
    let f = full_pool();
    let a = tx_bytes(4, dear(), &p);
    let peer = peer_with_a_parked_tx(&f, &a).await;
    assert_turn_is_held(&f, &peer.id, true).await;

    let ParkedPeer {
        conn,
        peer_mux,
        _peer_tx,
        id,
    } = peer;
    drop(conn);
    assert_both_queues_free(&f, Duration::from_secs(5)).await;
    a_new_peer_tx_is_admitted_and_the_old_one_never_was(&f, &id).await;
    peer_mux.abort();
}

/// A local client that goes away (its task aborted) while its tx is parked frees both queues.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_local_client_aborted_while_parked_frees_the_queue() {
    let p = params();
    let f = full_pool();
    let local_tx = tx_bytes(4, dear(), &p);
    let id = tx_id(&local_tx);

    let (mut ch, mut egress, ingress) = channel(6);
    let f2 = f.clone();
    let task = tokio::spawn(async move {
        let on_accepted = super::serve::n2c_on_accepted(&f2.validator, &f2.mempool, &f2.metrics);
        LocalTxSubmissionServer::run(&mut ch, &f2.validator, on_accepted).await
    });
    ingress
        .send(Bytes::from(submit_msg(CONWAY, &local_tx)))
        .await
        .unwrap();
    assert_turn_is_held(&f, &id, false).await;
    assert!(egress.try_recv().is_err(), "the client was told nothing");

    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_both_queues_free(&f, Duration::from_secs(5)).await;
    a_new_peer_tx_is_admitted_and_the_old_one_never_was(&f, &id).await;
}

// -----------------------------------------------------------------------------
// A submitter parked on a full pool is woken by every path that frees room
// -----------------------------------------------------------------------------
//
// The room signal lives in the mempool's mutation chokepoints; these tests drive the paths of a
// running Node that free room (block inclusion, the forward revalidation, a rollback's
// revalidation, a capacity change) and assert that a submitter parked on a full pool, holding
// its place in the queues, is admitted by each.

mod wake {
    use super::*;
    use crate::node::era_tag_tests::Harness;
    use crate::node::rollback_window_tests::block_on;
    use crate::node::startup_replay_tests::{
        extend, lsm_storage, output_to, signed_spend, spender,
    };
    use dugite_mempool::Mempool;
    use dugite_primitives::block::Point;
    use dugite_primitives::era::Era;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::time::SlotNo;
    use dugite_primitives::transaction::{Transaction, TransactionInput};

    const PV: u64 = 10;

    /// What a submission path needs of the node's validator for the wait: the pool's queues
    /// and its room (the ledger judgement is not under test here).
    struct PoolOnly(Arc<Mempool>);

    impl dugite_network::TxValidator for PoolOnly {
        fn validate_tx(
            &self,
            _era_id: u16,
            _tx_bytes: &[u8],
        ) -> Result<(), dugite_network::TxValidationError> {
            Ok(())
        }
        fn admission_stamp(&self) -> Option<u64> {
            Some(self.0.phase2_generation())
        }
        fn admission_turn(
            &self,
            remote: bool,
        ) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionTurn> {
            Box::pin(async move {
                let origin = if remote {
                    dugite_mempool::TxOrigin::Remote
                } else {
                    dugite_mempool::TxOrigin::Local
                };
                dugite_network::AdmissionTurn::holding(self.0.enter_admission_queue(origin).await)
            })
        }
        fn admission_state(&self) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionState> {
            Box::pin(
                async move { dugite_network::AdmissionState::holding(self.0.lock_state().await) },
            )
        }
        fn room_version(&self) -> u64 {
            self.0.room_version()
        }
        fn room_size(&self) -> (usize, usize) {
            self.0.room_size()
        }
        fn room_changed(&self, seen: u64) -> dugite_network::BoxFuture<'_, ()> {
            Box::pin(async move { self.0.room_changed(seen).await })
        }
    }

    fn filler(n: u8) -> Transaction {
        let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([0xE0 + n; 32]));
        tx.era = Era::Conway;
        tx.body.inputs = vec![TransactionInput {
            transaction_id: Hash32::from_bytes([0xD0 + n; 32]),
            index: 0,
        }];
        tx
    }

    /// Half the pool's byte capacity: two txs of this size fill it, one more does not fit.
    fn half(pool: &Mempool) -> usize {
        usize::try_from(pool.capacity_measure().bytes / 2).unwrap() - 1000
    }

    /// A peer-style submitter (the remote queue, then the global one) of a tx of `half` bytes
    /// that waits for room; the tx is the one it ends up admitting.
    fn park(pool: &Arc<Mempool>, half: usize) -> (Hash32, tokio::task::JoinHandle<bool>) {
        let tx = filler(9);
        let id = tx.hash;
        let (pool, validator) = (pool.clone(), PoolOnly(pool.clone()));
        let handle = tokio::spawn(async move {
            dugite_network::admit_when_room(
                "test",
                &validator,
                true,
                Era::Conway.to_era_index() as u16,
                b"",
                |_charge, stamp| {
                    pool.add_tx_at_generation(tx.hash, tx.clone(), half, stamp.expect("a stamp"))
                        .map(|_| ())
                        .map_err(|e| crate::node::serve::admit_error_of(&e))
                },
            )
            .await
            .map(|admitted| admitted.is_ok())
            .unwrap_or(false)
        });
        (id, handle)
    }

    async fn still_parked(handle: &tokio::task::JoinHandle<bool>) {
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !handle.is_finished(),
            "the submitter waits: the pool is full"
        );
    }

    async fn admitted(_pool: &Mempool, _id: Hash32, handle: tokio::task::JoinHandle<bool>) {
        let admitted = tokio::time::timeout(Duration::from_secs(20), handle)
            .await
            .expect("the path that freed room woke the parked submitter")
            .unwrap();
        // (The parked tx is a stand-in the ledger knows nothing of, so a revalidation that runs
        // after its admission may drop it again: the admission is what is asserted.)
        assert!(admitted, "and it was admitted");
    }

    /// Block inclusion, through the node's real block-apply path: the block carries a pooled
    /// tx, `sync_mempool_with_ledger` removes it as `Mined` (the removal that skips the
    /// cascade), and nothing else frees room: the other pooled tx is still valid.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_block_that_includes_a_pooled_tx_wakes_the_parked_submitter() {
        let mut h = Harness::new_with(PV, 40, lsm_storage()).await;
        let mut tip = h.bootstrap(Era::Conway, PV).await;
        let mut block_no = 1;
        for _ in 0..2 {
            block_no += 1;
            tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
        }
        let sk = spender();
        let (a, b) = (
            TransactionInput {
                transaction_id: Hash32::from_bytes([0x51; 32]),
                index: 0,
            },
            TransactionInput {
                transaction_id: Hash32::from_bytes([0x52; 32]),
                index: 0,
            },
        );
        {
            let mut ls = h.node.ledger_state.write().await;
            ls.utxo
                .utxo_set
                .insert(a.clone(), output_to(&sk, 10_000_000));
            ls.utxo
                .utxo_set
                .insert(b.clone(), output_to(&sk, 10_000_000));
        }
        let (tx_a, tx_b) = (
            signed_spend(&sk, a, 10_000_000),
            signed_spend(&sk, b, 10_000_000),
        );
        let pool = h.node.mempool.clone();
        let half = half(&pool);
        pool.add_tx(tx_a.hash, tx_a.clone(), half).expect("pooled");
        pool.add_tx(tx_b.hash, tx_b.clone(), half).expect("pooled");

        let (id, parked) = park(&pool, half);
        still_parked(&parked).await;

        block_no += 1;
        let (_, cbor) = block_on(&mut h, tip.0 + 1, block_no, tip.1, vec![tx_a.clone()]).await;
        h.deliver(&cbor).await;
        assert!(!pool.contains(&tx_a.hash), "the block swept its tx");
        assert!(
            pool.contains(&tx_b.hash),
            "the other pooled tx is still valid: only the inclusion freed room"
        );
        admitted(&pool, id, parked).await;
    }

    /// The forward revalidation after a block drops pooled txs that are no longer valid.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_block_that_invalidates_pooled_txs_wakes_the_parked_submitter() {
        let mut h = Harness::new_with(PV, 40, lsm_storage()).await;
        let mut tip = h.bootstrap(Era::Conway, PV).await;
        let pool = h.node.mempool.clone();
        let half = half(&pool);
        for n in 0..2 {
            let tx = filler(n);
            pool.add_tx(tx.hash, tx, half).expect("pooled");
        }
        let (id, parked) = park(&pool, half);
        still_parked(&parked).await;

        // Their inputs are not in the ledger: the next block's revalidation drops both.
        tip = extend(&mut h, tip.0 + 1, 2, tip.1).await;
        let _ = tip;
        admitted(&pool, id, parked).await;
    }

    // ---- the sync is one step: a parked submitter judges the pool before it or after it ----

    /// A pooled tx the next block's sweep evicts: its input is not in the ledger. `tag` and
    /// `n` make the hash and the input distinct.
    fn h32(tag: u8, n: u16) -> Hash32 {
        let mut id = [tag; 32];
        id[..2].copy_from_slice(&n.to_be_bytes());
        Hash32::from_bytes(id)
    }

    fn doomed(tag: u8, n: u16, input: TransactionInput) -> Transaction {
        let mut tx = Transaction::empty_with_hash(h32(tag, n));
        tx.era = Era::Conway;
        tx.body.inputs = vec![input];
        tx
    }

    #[derive(Debug)]
    enum Verdict {
        Admitted,
        /// Judged and fit, but the insert refused it (a claimed input, a duplicate).
        NotInserted(String),
        /// The validator's rejection: what the client is told.
        Rejected(String),
    }

    fn park_tx<V: dugite_network::TxValidator>(
        pool: &Arc<Mempool>,
        validator: V,
        tx: Transaction,
        half: usize,
    ) -> tokio::task::JoinHandle<Verdict> {
        let pool = pool.clone();
        tokio::spawn(async move {
            let verdict = dugite_network::admit_when_room(
                "test",
                &validator,
                true,
                Era::Conway.to_era_index() as u16,
                b"",
                |_charge, stamp| {
                    pool.add_tx_at_generation(tx.hash, tx.clone(), half, stamp.expect("a stamp"))
                        .map(|_| ())
                        .map_err(|e| crate::node::serve::admit_error_of(&e))
                },
            )
            .await;
            match verdict {
                Ok(Ok(())) => Verdict::Admitted,
                Ok(Err(e)) => Verdict::NotInserted(e.to_string()),
                Err(e) => Verdict::Rejected(e.to_string()),
            }
        })
    }

    /// The judgement of a submitted tx of `size` bytes, in Haskell's order (`pureTryAddTx`): the
    /// capacity first (no room: the submitter waits), then the ledger, where a tx that spends
    /// an output of a pooled `parent` is valid only while that parent is pooled
    /// (`BadInputsUTxO` otherwise), and one that `spends` an input only while no pooled tx has
    /// spent it.
    struct Judge {
        pool: Arc<Mempool>,
        size: usize,
        parent: Option<Hash32>,
        spends: TransactionInput,
    }

    impl dugite_network::TxValidator for Judge {
        fn validate_tx(
            &self,
            _era_id: u16,
            _tx_bytes: &[u8],
        ) -> Result<(), dugite_network::TxValidationError> {
            Ok(())
        }
        fn validate_tx_for_admission(
            &self,
            _era_id: u16,
            _tx_bytes: &[u8],
        ) -> Result<dugite_network::MempoolCharge, dugite_network::AdmissionBlock> {
            if self.pool.room_size().1 as u64 + self.size as u64
                > self.pool.capacity_measure().bytes
            {
                return Err(dugite_network::AdmissionBlock::NoRoom);
            }
            if self.pool.is_spent_by_a_pooled_tx(&self.spends) {
                return Err(dugite_network::AdmissionBlock::Rejected(
                    dugite_network::TxValidationError::Other(
                        "BadInputsUTxO: a pooled tx has spent the input".into(),
                    ),
                ));
            }
            if self.parent.is_none_or(|p| self.pool.contains(&p)) {
                Ok(dugite_network::MempoolCharge::default())
            } else {
                Err(dugite_network::AdmissionBlock::Rejected(
                    dugite_network::TxValidationError::Other(
                        "BadInputsUTxO: the parent is not in the pool".into(),
                    ),
                ))
            }
        }
        fn admission_stamp(&self) -> Option<u64> {
            PoolOnly(self.pool.clone()).admission_stamp()
        }
        fn admission_turn(
            &self,
            remote: bool,
        ) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionTurn> {
            Box::pin(async move {
                let origin = if remote {
                    dugite_mempool::TxOrigin::Remote
                } else {
                    dugite_mempool::TxOrigin::Local
                };
                dugite_network::AdmissionTurn::holding(
                    self.pool.enter_admission_queue(origin).await,
                )
            })
        }
        fn admission_state(&self) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionState> {
            Box::pin(async move {
                dugite_network::AdmissionState::holding(self.pool.lock_state().await)
            })
        }
        fn room_version(&self) -> u64 {
            self.pool.room_version()
        }
        fn room_size(&self) -> (usize, usize) {
            self.pool.room_size()
        }
        fn room_changed(&self, seen: u64) -> dugite_network::BoxFuture<'_, ()> {
            Box::pin(async move { self.pool.room_changed(seen).await })
        }
    }

    /// A node at the tip, a full pool and the block that is about to sweep it. The pool is, in
    /// order: `mined` (which the block includes), `pad` small txs the sweep evicts, and `last`
    /// (the one a submitter's tx will conflict with or depend on, which the sweep evicts
    /// LAST). Two `half`-sized txs and the pad fill it, so a third `half`-sized one waits.
    struct Scene {
        h: Harness,
        pool: Arc<Mempool>,
        half: usize,
        block: Vec<u8>,
    }

    async fn scene(pad: u16, last: Transaction) -> Scene {
        let mut h = Harness::new_with(PV, 40, lsm_storage()).await;
        let mut tip = h.bootstrap(Era::Conway, PV).await;
        let mut block_no = 1;
        for _ in 0..2 {
            block_no += 1;
            tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
        }
        let sk = spender();
        let a = TransactionInput {
            transaction_id: Hash32::from_bytes([0x51; 32]),
            index: 0,
        };
        {
            let mut ls = h.node.ledger_state.write().await;
            ls.utxo
                .utxo_set
                .insert(a.clone(), output_to(&sk, 10_000_000));
        }
        let mined = signed_spend(&sk, a, 10_000_000);
        let pool = h.node.mempool.clone();
        let half = half(&pool);
        pool.add_tx(mined.hash, mined.clone(), half)
            .expect("pooled");
        for n in 0..pad {
            let input = TransactionInput {
                transaction_id: h32(0x91, n),
                index: 0,
            };
            let tx = doomed(0x90, n, input);
            pool.add_tx(tx.hash, tx, 5).expect("pooled");
        }
        pool.add_tx(last.hash, last, half).expect("pooled");
        block_no += 1;
        let (_, block) = block_on(&mut h, tip.0 + 1, block_no, tip.1, vec![mined]).await;
        Scene {
            h,
            pool,
            half,
            block,
        }
    }

    async fn settle(handle: tokio::task::JoinHandle<Verdict>) -> Verdict {
        tokio::time::timeout(Duration::from_secs(30), handle)
            .await
            .expect("the sync's end woke the parked submitter")
            .unwrap()
    }

    /// The slot and the capacity follow a block in the same sync as the tx set. Between the
    /// block's adoption and that sync (held up here by a submitter that is being judged) a
    /// client that acquires a snapshot sees the old ones with the old txs, and after it the new
    /// ones without the txs the sync removed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_snapshot_never_pairs_a_blocks_capacity_with_the_txs_from_before_it() {
        let input = TransactionInput {
            transaction_id: h32(0xA1, 0),
            index: 0,
        };
        let mut s = scene(0, doomed(0xA0, 0, input)).await;
        let ledger = s.h.node.ledger_state.clone();
        let old = s.pool.snapshot();
        assert_eq!(old.tx_count, 2);
        let (old_tip, old_size) = {
            let mut ls = ledger.write().await;
            let size = ls.epochs.protocol_params.max_block_body_size;
            ls.epochs.protocol_params.max_block_body_size = size + 4096;
            (ls.tip.point.clone(), size)
        };
        assert_eq!(old.capacity_bytes as u64, 2 * (old_size - 1024));

        let pool = s.pool.clone();
        let judging = pool.lock_state().await;
        let client = async {
            tokio::time::timeout(Duration::from_secs(30), async {
                while ledger.read().await.tip.point == old_tip {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the block is adopted while the submitter is judged");
            tokio::time::sleep(Duration::from_millis(500)).await;
            let seen = pool.snapshot();
            drop(judging);
            seen
        };
        let (_, seen) = tokio::join!(s.h.deliver(&s.block), client);
        assert_eq!(
            (seen.slot, seen.tx_hashes, seen.capacity_bytes),
            (old.slot, old.tx_hashes, old.capacity_bytes),
            "adopted, not yet synced"
        );
        let new = s.pool.snapshot();
        let slot_after = |tip: &Point| crate::node::forge_snapshot::mempool_slot(tip).0;
        assert_eq!(old.slot, slot_after(&old_tip));
        assert_eq!(new.slot, slot_after(&ledger.read().await.tip.point));
        assert_ne!(new.slot, old.slot);
        assert_eq!(
            (new.tx_count, new.capacity_bytes as u64),
            (0, 2 * (old_size + 4096 - 1024)),
            "synced"
        );
    }

    /// A parked submitter spends an input that a pooled tx claims, and the block that frees its
    /// room also invalidates that tx. Haskell commits the whole sync at once: both txs leave in
    /// one step, the adder wakes to a pool without the claim, and is admitted. Waking it at the
    /// first removal (the mined tx) judged it against the half-cleaned pool, where the doomed
    /// tx still claimed the input: a refusal that the sync undid a moment later. Through the
    /// node's real block-apply path.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_parked_tx_is_not_refused_for_a_conflict_with_a_tx_the_same_sweep_evicts() {
        let claimed = TransactionInput {
            transaction_id: h32(0xC1, 0),
            index: 0,
        };
        let doomed_claimer = doomed(0xC0, 0, claimed.clone());
        let mut s = scene(90, doomed_claimer.clone()).await;
        let submitter = doomed(0xF0, 0, claimed.clone());
        let judge = Judge {
            pool: s.pool.clone(),
            size: s.half,
            parent: None,
            spends: claimed,
        };
        let parked = park_tx(&s.pool, judge, submitter.clone(), s.half);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !parked.is_finished(),
            "the pool is full: the submitter waits"
        );

        s.h.deliver(&s.block).await;
        assert!(
            !s.pool.contains(&doomed_claimer.hash),
            "the sweep evicted the tx the submitter conflicts with"
        );
        let verdict = settle(parked).await;
        if let Verdict::NotInserted(why) | Verdict::Rejected(why) = &verdict {
            panic!("judged against the pool after the sweep it is admitted, not refused: {why}");
        }
        assert!(matches!(verdict, Verdict::Admitted));
        assert!(s.pool.contains(&submitter.hash));
    }

    /// A parked submitter spends an output of a pooled tx, and the block that frees its room
    /// also invalidates that parent. After the sweep the parent is gone and the ledger refuses
    /// the tx (`BadInputsUTxO`). Judged at the first removal, while the parent was still pooled,
    /// it was told it was accepted, and relayed, with a parent that was about to leave.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_parked_tx_is_not_accepted_on_a_parent_the_same_sweep_evicts() {
        let sk = spender();
        let input = TransactionInput {
            transaction_id: h32(0xB1, 0),
            index: 0,
        };
        let mut parent = doomed(0xB0, 0, input);
        parent.body.outputs = vec![output_to(&sk, 1_000_000)];
        let mut s = scene(90, parent.clone()).await;
        let submitter = doomed(
            0xF0,
            0,
            TransactionInput {
                transaction_id: parent.hash,
                index: 0,
            },
        );
        let parked = park_tx(
            &s.pool,
            Judge {
                pool: s.pool.clone(),
                size: s.half,
                parent: Some(parent.hash),
                spends: submitter.body.inputs[0].clone(),
            },
            submitter.clone(),
            s.half,
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !parked.is_finished(),
            "the pool is full: the submitter waits"
        );

        s.h.deliver(&s.block).await;
        assert!(
            !s.pool.contains(&parent.hash),
            "the sweep evicted the parent"
        );
        let verdict = settle(parked).await;
        match &verdict {
            Verdict::Rejected(why) => assert!(why.contains("BadInputsUTxO"), "{why}"),
            Verdict::Admitted => panic!(
                "judged against the pool after the sweep, its parent is gone and it is refused, \
                 not admitted"
            ),
            Verdict::NotInserted(why) => panic!("not inserted: {why}"),
        }
        assert!(!s.pool.contains(&submitter.hash));
    }

    /// A larger capacity from the new parameters is NOT a wake: Haskell's parked adder
    /// re-checks only when the pool's (count, bytes) changes (`Update.hs` L202-205), and the sync
    /// that recomputes `isCapacity` removes nothing. The submitter stays parked, with the pool
    /// as it was, and is admitted by the next single removal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_capacity_increase_from_the_new_parameters_leaves_the_parked_submitter_parked() {
        let h = Harness::new_with(PV, 40, lsm_storage()).await;
        let pool = h.node.mempool.clone();
        let half = half(&pool);
        for n in 0..2 {
            let tx = filler(n);
            pool.add_tx(tx.hash, tx, half).expect("pooled");
        }
        let (id, parked) = park(&pool, half);
        still_parked(&parked).await;

        let one_block = u32::try_from(half + 1000).unwrap() * 2 / 2;
        pool.set_capacity_override(Some(one_block * 3));
        h.node.mempool_follows_the_ledger().await;
        assert!(
            pool.capacity_measure().bytes > 3 * half as u64,
            "the capacity grew: the tx would now fit"
        );
        assert_eq!(pool.len(), 2, "no tx left");
        still_parked(&parked).await;
        assert!(!pool.contains(&id), "and it was not admitted");
        assert_eq!(pool.len(), 2, "the pool is unchanged");

        let first = pool.tx_hashes_ordered()[0];
        pool.remove_tx(&first).expect("pooled");
        admitted(&pool, id, parked).await;
    }

    /// A rollback's revalidation (the slow path rebuilds the ledger and re-checks the pool)
    /// drops pooled txs that are not valid on the rolled-back ledger.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_rollbacks_revalidation_wakes_the_parked_submitter() {
        crate::node::era_tag_tests::retain_volatile_blocks(2);
        let storage = lsm_storage();
        let mut h = Harness::new_with(PV, 2, storage.clone()).await;
        let mut tip = h.bootstrap(Era::Conway, PV).await;
        let mut block_no = 1;
        while h
            .node
            .chain_db
            .read()
            .await
            .get_immutable_tip_point()
            .is_none()
        {
            block_no += 1;
            tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
            h.node.run_background_maintenance().await;
        }
        h.node.save_ledger_snapshot().await;
        let saved = Point::Specific(SlotNo(tip.0), tip.1);
        for _ in 0..4 {
            block_no += 1;
            tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
        }
        let (h, _) = crate::node::rollback_window_tests::restart(h, &storage).await;

        // Two pooled txs whose inputs the rolled-back ledger does not have, filling the pool.
        let pool = h.node.mempool.clone();
        let half = half(&pool);
        for n in 0..2 {
            let tx = filler(n);
            pool.add_tx(tx.hash, tx, half).expect("pooled");
        }
        let (id, parked) = park(&pool, half);
        still_parked(&parked).await;

        assert!(h.node.handle_ledger_rollback(&saved).await);
        assert!(
            !pool.contains(&filler(0).hash) && !pool.contains(&filler(1).hash),
            "the revalidation pass evicted both"
        );
        admitted(&pool, id, parked).await;
    }
}

// -----------------------------------------------------------------------------
// The sync window and the submitters never deadlock, whatever order they meet in
// -----------------------------------------------------------------------------
//
// Lock order, everywhere (the proof the `state` field of `Mempool` states):
//
//   turns (a submitter's place)  ->  state (a submitter judging, a sync running)
//     ->  ledger / era-history / basis locks  ->  `remote_fifo`, `all_fifo` (the insert)
//
// * A submitter takes its turns first, then the state for ONE judgement-and-insert (the ledger
//   read of its judgement and the insert inside), and gives the state up BEFORE it waits for
//   room. It never waits for room holding the state, so a sync that needs the room freed
//   never waits for a submitter that waits for it.
// * A sync takes the state first, then the ledger / era-history locks it reads (the same order
//   as the submitter's judgement), then the insert locks inside the mempool's own operations. It
//   takes no turn: a parked submitter holds the turns, and a sync that took them would wait for
//   the room it is about to free.
// * Nothing that holds the ledger lock (the writer of a block) waits for the state or a turn,
//   and the era-history writers take the ledger first (`sync.rs`'s "ledger -> era_history"),
//   as the submitter's judgement and the sync do.
//
// So every wait is for a lock later in the order than every lock its waiter holds. The test
// runs the real pieces (real turns, real state, the node's validator over a real ledger, the real
// revalidation pass, a writer that takes the ledger and era-history locks as a block apply
// does) through many syncs of both shapes, with submitters that arrive and park throughout, and
// fails on a deadlock.

mod sync_stress {
    use super::*;
    use dugite_mempool::MempoolRemoveReason;
    use std::sync::atomic::Ordering::SeqCst;

    const SYNCS: usize = 1200;
    use std::collections::BTreeMap;

    tokio::task_local! {
        /// The label of the task, for the stage registry.
        static LABEL: String;
    }

    /// Where each task of the test is, by name: the last step it entered and since when. Written
    /// by the syncer (around every lock it takes) and by [`Traced`] (around every call the
    /// admission makes of its validator, which is where it takes the turns and the state, and
    /// where it parks). Read when the budget runs out and every 10 s while the test runs.
    #[derive(Default)]
    struct Stages(std::sync::Mutex<BTreeMap<String, (String, std::time::Instant)>>);

    impl Stages {
        fn set(&self, label: &str, stage: &str) {
            self.0.lock().unwrap().insert(
                label.to_string(),
                (stage.to_string(), std::time::Instant::now()),
            );
        }
        fn set_here(&self, stage: &str) {
            let label = LABEL.try_with(|l| l.clone()).unwrap_or_else(|_| "?".into());
            self.set(&label, stage);
        }
        fn render(&self) -> String {
            self.0
                .lock()
                .unwrap()
                .iter()
                .map(|(l, (s, at))| format!("  {l}: {s} (for {:?})", at.elapsed()))
                .collect::<Vec<_>>()
                .join("\n")
        }
    }

    /// The node's validator that records, for the calling task, each step the admission takes.
    struct Traced {
        inner: super::super::serve::LedgerTxValidator,
        stages: Arc<Stages>,
        /// The refusals a submitter earned: its tx was in the pool when it was judged.
        repeats: Arc<AtomicUsize>,
    }

    impl Traced {
        /// Called with the state held, so the pool is the one the tx was judged on.
        fn is_the_refusal_of_a_repeat(
            &self,
            verdict: &Result<dugite_network::MempoolCharge, dugite_network::AdmissionBlock>,
            tx_bytes: &[u8],
        ) -> bool {
            use dugite_network::{AdmissionBlock, TxValidationError};
            let Err(AdmissionBlock::Rejected(TxValidationError::ConwayMempoolFailure { text })) =
                verdict
            else {
                return false;
            };
            text == dugite_tx_admission::ALL_INPUTS_SPENT_TEXT
                && self
                    .inner
                    .mempool
                    .as_ref()
                    .is_some_and(|pool| pool.contains(&super::tx_id(tx_bytes)))
        }
    }

    impl TxValidator for Traced {
        fn validate_tx(
            &self,
            era_id: u16,
            tx_bytes: &[u8],
        ) -> Result<(), dugite_network::TxValidationError> {
            self.inner.validate_tx(era_id, tx_bytes)
        }
        fn ledger_era_id(&self) -> Option<u16> {
            self.inner.ledger_era_id()
        }
        fn validate_tx_for_admission(
            &self,
            era_id: u16,
            tx_bytes: &[u8],
        ) -> Result<dugite_network::MempoolCharge, dugite_network::AdmissionBlock> {
            self.stages
                .set_here("judging (state held; may wait on the ledger / era-history lock)");
            let r = self.inner.validate_tx_for_admission(era_id, tx_bytes);
            if self.is_the_refusal_of_a_repeat(&r, tx_bytes) {
                self.repeats.fetch_add(1, SeqCst);
            }
            self.stages
                .set_here("judged (state held), inserting or giving the state up");
            r
        }
        fn admission_turn(
            &self,
            remote: bool,
        ) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionTurn> {
            Box::pin(async move {
                self.stages.set_here("waiting for its turn(s)");
                let turn = self.inner.admission_turn(remote).await;
                self.stages.set_here("holds its turn(s); next the state");
                turn
            })
        }
        fn admission_state(&self) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionState> {
            Box::pin(async move {
                self.stages
                    .set_here("waiting for the state lock (turn held)");
                let state = self.inner.admission_state().await;
                self.stages.set_here("holds the state lock");
                state
            })
        }
        fn room_version(&self) -> u64 {
            self.inner.room_version()
        }
        fn room_size(&self) -> (usize, usize) {
            self.inner.room_size()
        }
        fn room_changed(&self, seen: u64) -> dugite_network::BoxFuture<'_, ()> {
            Box::pin(async move {
                self.stages
                    .set_here("PARKED: waiting for the room signal (turn held, state given up)");
                self.inner.room_changed(seen).await;
                self.stages
                    .set_here("woken by the room signal; next the state");
            })
        }
        fn admission_stamp(&self) -> Option<u64> {
            self.inner.admission_stamp()
        }
    }

    /// The runtime's own counts: tasks alive, the queues, the blocking pool.
    fn runtime_counts() -> String {
        let m = tokio::runtime::Handle::current().metrics();
        format!(
            "runtime: workers {}, alive tasks {}, global queue {}",
            m.num_workers(),
            m.num_alive_tasks(),
            m.global_queue_depth(),
        )
    }

    /// What holds what at the moment of a stall: the stages of every task, the runtime's counts,
    /// and each lock probed with a bounded wait, so the report names the one that cannot be
    /// taken.
    async fn deadlock_report(f: &Arc<Fixture>, stages: &Stages, syncs_done: usize) -> String {
        let probe = Duration::from_millis(500);
        let state = tokio::time::timeout(probe, f.mempool.lock_state())
            .await
            .is_ok();
        let ledger_read = tokio::time::timeout(probe, f.validator.ledger.read())
            .await
            .is_ok();
        let ledger_write = tokio::time::timeout(probe, f.validator.ledger.write())
            .await
            .is_ok();
        let era_write = tokio::time::timeout(probe, f.validator.era_history.write())
            .await
            .is_ok();
        let remote_turn = tokio::time::timeout(
            probe,
            f.mempool
                .enter_admission_queue(dugite_mempool::TxOrigin::Remote),
        )
        .await
        .is_ok();
        let global_turn = tokio::time::timeout(
            probe,
            f.mempool
                .enter_admission_queue(dugite_mempool::TxOrigin::Local),
        )
        .await
        .is_ok();
        format!(
            "syncs done {syncs_done}/{SYNCS}; pool {:?} (count, bytes); turns held (remote, global) {:?}; \
             submitters queued {} parked {}; takeable within {probe:?}: state {state}, ledger read \
             {ledger_read}, ledger write {ledger_write}, era-history write {era_write}, remote turn \
             {remote_turn}, global turn {global_turn}\n{}\ntasks:\n{}",
            f.mempool.room_size(),
            f.mempool.turns_held_for_test(),
            dugite_network::submitters_queued(),
            dugite_network::submitters_parked(),
            runtime_counts(),
            stages.render(),
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_thousand_syncs_run_with_parked_and_arriving_submitters_and_nothing_deadlocks() {
        let p = params();
        let f = full_pool();
        let txs: Arc<Vec<Vec<u8>>> = Arc::new((0..8).map(|i| tx_bytes(i, cheap(), &p)).collect());
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let admitted = Arc::new(AtomicUsize::new(0));
        let refused = Arc::new(AtomicUsize::new(0));
        let repeats = Arc::new(AtomicUsize::new(0));
        // Syncs finished so far: the test judges liveness by THIS moving, not by wall clock.
        let done = Arc::new(AtomicUsize::new(0));
        let stages = Arc::new(Stages::default());
        // The node's validator, tracing the steps each admission takes (the same code paths).
        let traced = Arc::new(Traced {
            inner: super::super::serve::LedgerTxValidator {
                ledger: f.validator.ledger.clone(),
                slot_config: f.validator.slot_config,
                metrics: f.metrics.clone(),
                mempool: Some(f.mempool.clone()),
                network: f.validator.network,
                era_history: f.validator.era_history.clone(),
            },
            stages: stages.clone(),
            repeats: repeats.clone(),
        });

        // Peers' submitters (both turns) and local clients' (the global turn), looping over the
        // funded txs: with four in the pool the next one waits for a sync to free room. One
        // that is in the pool itself when it is judged is refused.
        let mut submitters = Vec::new();
        for k in 0..6usize {
            let (f, txs, stop, admitted, refused, traced) = (
                f.clone(),
                txs.clone(),
                stop.clone(),
                admitted.clone(),
                refused.clone(),
                traced.clone(),
            );
            let label = format!("submitter-{k}-{}", if k % 3 == 0 { "local" } else { "n2n" });
            submitters.push(tokio::spawn(LABEL.scope(label, async move {
                let mut n = k;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let bytes = &txs[n % txs.len()];
                    n += 1;
                    let verdict = if k % 3 == 0 {
                        let tx = dugite_serialization::decode_transaction(CONWAY, bytes).unwrap();
                        let size = bytes.len();
                        match crate::node::serve::validate_then_admit(
                            &*traced,
                            &f.mempool,
                            CONWAY,
                            bytes,
                            tx,
                            size,
                            dugite_mempool::TxOrigin::Local,
                        )
                        .await
                        {
                            Ok(Ok(_)) => TxAdmission::Accepted,
                            _ => TxAdmission::Rejected,
                        }
                    } else {
                        let id = dugite_serialization::decode_transaction(CONWAY, bytes)
                            .unwrap()
                            .hash;
                        super::super::connection_lifecycle::admit_n2n_tx(
                            "127.0.0.1:3001".parse().unwrap(),
                            CONWAY as u8,
                            *id.as_bytes(),
                            bytes,
                            &f.mempool,
                            &f.metrics,
                            &*traced,
                        )
                        .await
                    };
                    match verdict {
                        TxAdmission::Accepted => admitted.fetch_add(1, SeqCst),
                        _ => refused.fetch_add(1, SeqCst),
                    };
                }
            })));
        }

        let syncer = {
            let f = f.clone();
            let done = done.clone();
            let stages = stages.clone();
            tokio::spawn(async move {
                let st = |stage: &str| stages.set("syncer", stage);
                let mut walks = Vec::with_capacity(SYNCS);
                for i in 0..SYNCS {
                    walks.push(f.mempool.tx_hashes_ordered().len());
                    if i % 2 == 0 {
                        // The post-block shape: the window, the mined tx's removal, the ledger
                        // and era-history reads with awaits between, the revalidation.
                        st("post-block shape: waiting for the state (begin_sync)");
                        let window = f.mempool.begin_sync().await;
                        st("post-block shape: holds the window; removing the mined tx");
                        if let Some(first) = f.mempool.tx_hashes_ordered().first().copied() {
                            f.mempool
                                .remove_txs_with_reason(&[first], MempoolRemoveReason::Mined);
                        }
                        {
                            st("post-block shape: holds the window; waiting for ledger read");
                            let _ledger = f.validator.ledger.read().await;
                            tokio::task::yield_now().await;
                            st("post-block shape: window + ledger read; waiting for era-history read");
                            let _era = f.validator.era_history.read().await;
                            tokio::task::yield_now().await;
                            st("post-block shape: window + both reads; revalidating");
                            f.mempool.revalidate_all(|_| true);
                        }
                        drop(window);
                    } else {
                        // The rollback shape: the window, then the owned ledger read, the pass
                        // on the blocking pool with the window moved into it.
                        st("rollback shape: waiting for the state (begin_sync)");
                        let window = f.mempool.begin_sync().await;
                        st("rollback shape: holds the window; waiting for ledger read_owned");
                        let ledger = f.validator.ledger.clone().read_owned().await;
                        st("rollback shape: window + ledger read; waiting for era-history read");
                        let era = f.validator.era_history.read().await.current_era();
                        st("rollback shape: spawn_blocking pass (window moved into it)");
                        let pool = f.mempool.clone();
                        let slot_config = f.validator.slot_config;
                        tokio::task::spawn_blocking(move || {
                            crate::node::forge_snapshot::revalidate_pool_after_rollback(
                                &pool,
                                &window,
                                &ledger,
                                era,
                                1_000,
                                &slot_config,
                                false,
                            );
                            drop(window);
                        })
                        .await
                        .unwrap();
                    }
                    if i % 5 == 0 {
                        // A block's apply: the ledger write, the era-history write under it.
                        st("block apply: waiting for ledger write");
                        let _ledger = f.validator.ledger.write().await;
                        tokio::task::yield_now().await;
                        st("block apply: holds ledger write; waiting for era-history write");
                        let _era = f.validator.era_history.write().await;
                    }
                    st("between syncs");

                    if i % 3 == 0 {
                        tokio::task::yield_now().await;
                    }
                    done.fetch_add(1, SeqCst);
                }
                walks
            })
        };

        // The budget is the original one. The progress counter and the lock probes are
        // diagnostics only: they fire when the budget runs out and say whether anything is
        // blocked on a lock (a deadlock) or the work was merely not done yet.
        let started = std::time::Instant::now();
        let monitor = {
            let (done, stages) = (done.clone(), stages.clone());
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    eprintln!(
                        "STRESS PROGRESS: {}/{SYNCS} syncs done; {}\n{}",
                        done.load(SeqCst),
                        runtime_counts(),
                        stages.render()
                    );
                }
            })
        };
        let mut syncer = syncer;
        let outcome = tokio::time::timeout(Duration::from_secs(240), &mut syncer).await;
        monitor.abort();
        match outcome {
            Ok(joined) => {
                let walks = joined.unwrap();
                // The work of a sync is flat: the pool holds four txs of eight throughout, so
                // the order the revalidation walks never lists more than eight hashes. It
                // grew by one entry per admission (a re-added tx kept its old slot), so the
                // pass cost more the longer the test ran. Counted, not timed: a count does not
                // depend on the machine.
                let widest = *walks.iter().max().unwrap();
                eprintln!(
                    "STRESS WALK: the order listed at most {widest} hashes over {SYNCS} syncs"
                );
                assert!(
                    widest <= 8,
                    "the order a sync walks grew with the number of syncs: {widest} hashes"
                );
            }
            Err(_) => {
                let report = deadlock_report(&f, &stages, done.load(SeqCst)).await;
                panic!("DEADLOCK: the syncs did not finish: Elapsed(())\n{report}");
            }
        }
        eprintln!(
            "STRESS TIMING: {SYNCS} syncs in {:?} ({:?} per sync)",
            started.elapsed(),
            started.elapsed() / SYNCS as u32
        );
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        // Syncs that empty the pool keep going until every submitter has seen `stop`: each is
        // woken by one, finishes its last submission and exits.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while !submitters.iter().all(|s| s.is_finished()) {
            assert!(
                std::time::Instant::now() < deadline,
                "DEADLOCK: a submitter never finished"
            );
            let window = f.mempool.begin_sync().await;
            f.mempool.drain_all();
            drop(window);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        for s in submitters {
            s.await.unwrap();
        }
        assert!(
            admitted.load(SeqCst) > 0,
            "submitters were admitted throughout"
        );
        assert_eq!(
            refused.load(SeqCst),
            repeats.load(SeqCst),
            "every tx is valid unless the pool holds it: another refusal is a defect of the wait \
             or the sync"
        );
        eprintln!(
            "STRESS: {SYNCS} syncs, {} admissions, {} refusals, all of pooled txs, no deadlock",
            admitted.load(SeqCst),
            refused.load(SeqCst)
        );
    }
}
