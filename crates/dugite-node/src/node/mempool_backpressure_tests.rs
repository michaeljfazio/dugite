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
use dugite_network::{Direction, TxAdmission, TxSubmissionServer};
use tokio_util::bytes::Bytes;

use super::mempool_capacity_tests::{
    fixture, ledger_with_funds, params, tx_bytes, txin, Fixture, Shape, CONWAY, MAX_TX_UNITS,
};

const TAG_ACCEPT_TX: u64 = 1;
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
        TxSubmissionServer::run(&mut ch, move |era, hash, body| {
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
        })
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
    send(TxSubmissionMessage::MsgReplyTxs(vec![(
        CONWAY as u8,
        peer_tx.clone(),
    )]))
    .await;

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
        } else {
            let (_, _, reply) = tokio::time::timeout(Duration::from_secs(30), egress.recv())
                .await
                .expect("a reply once there is room")
                .expect("open");
            assert_eq!(reply_tag(&reply), TAG_REJECT_TX, "N2C: MsgRejectTx");
            let mentions = |needle: &str| {
                reply
                    .windows(needle.len())
                    .any(|window| window == needle.as_bytes())
            };
            assert!(
                !mentions("MempoolFull"),
                "the rejection is the ledger's typed error, not a full pool"
            );
            assert_ne!(reply_tag(&reply), TAG_ACCEPT_TX);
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
        ),
        super::connection_lifecycle::keepalive_server_task(listen_addr),
        idle_responder(),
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
    cli_tx
        .send(encode_message(&TxSubmissionMessage::MsgReplyTxs(vec![(
            CONWAY as u8,
            peer_tx.clone(),
        )])))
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
