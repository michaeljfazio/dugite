//! A local client's query runs on a thread of its own, not on the runtime's workers.

use super::PerQueryHandler;
use crate::node::n2c_query::types::{NodeStateSnapshot, UtxoQueryProvider, UtxoSnapshot};
use crate::node::n2c_query::QueryHandler;
use dugite_network::protocol::local_state_query::server::FAILED_QUERY;
use dugite_network::{QueryHandler as _, UtxoViewPoint};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::RwLock;

/// `BlockQuery (QueryIfCurrent (Conway, GetUTxOWhole))`, the default snapshot's era.
const WHOLE_UTXO: [u8; 8] = [0x82, 0x00, 0x82, 0x00, 0x82, 0x06, 0x81, 0x07];

/// `GetChainPoint`.
const CHAIN_POINT: [u8; 2] = [0x81, 0x03];

const LONG: Duration = Duration::from_secs(30);

/// Calls its function for each whole-set query, on the thread that runs the query.
struct OnWalk<F>(F);

impl<F: Fn() + Send + Sync> UtxoQueryProvider for OnWalk<F> {
    fn utxos_at_address_bytes(
        &self,
        _addr_bytes: &[u8],
        _at: &UtxoViewPoint,
    ) -> Option<Vec<UtxoSnapshot>> {
        Some(vec![])
    }
    fn utxos_all(&self, _at: &UtxoViewPoint) -> Option<Vec<UtxoSnapshot>> {
        (self.0)();
        Some(vec![])
    }
}

fn handler(on_walk: impl Fn() + Send + Sync + 'static, max_running: usize) -> PerQueryHandler {
    let mut handler = QueryHandler::new(11);
    handler.set_utxo_provider(Arc::new(OnWalk(on_walk)));
    handler.set_max_running_queries(max_running);
    PerQueryHandler::fixed(Arc::new(RwLock::new(handler)))
}

/// A handler whose whole-set queries each say that they have begun and then wait for one
/// release.
fn stuck_handler(max_running: usize) -> (PerQueryHandler, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (begun_tx, begun_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (begun_tx, release_rx) = (Mutex::new(begun_tx), Mutex::new(release_rx));
    let on_walk = move || {
        begun_tx.lock().unwrap().send(()).unwrap();
        let _ = release_rx.lock().unwrap().recv_timeout(LONG);
    };
    (handler(on_walk, max_running), begun_rx, release_tx)
}

/// Ask in a task, as a connection does. The answer comes through the channel.
fn ask(
    handler: &Arc<PerQueryHandler>,
) -> (
    tokio::task::JoinHandle<()>,
    mpsc::Receiver<Result<Vec<u8>, String>>,
) {
    ask_for(handler, &WHOLE_UTXO)
}

fn ask_for(
    handler: &Arc<PerQueryHandler>,
    query: &'static [u8],
) -> (
    tokio::task::JoinHandle<()>,
    mpsc::Receiver<Result<Vec<u8>, String>>,
) {
    let handler = Arc::clone(handler);
    let (answer_tx, answer_rx) = mpsc::channel();
    let task = tokio::spawn(async move {
        let acquired = Arc::new(NodeStateSnapshot::default());
        let answer = handler.run_query(&acquired, query).await;
        let _ = answer_tx.send(answer);
    });
    (task, answer_rx)
}

/// The runtime has one worker thread. While a query is stuck, another task still runs on it.
///
/// The test itself blocks on std channels: its body is not on the worker, and a tokio timer
/// would need the worker that is in question.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_running_query_leaves_the_worker_threads_to_the_node() {
    let (handler, begun, release) = stuck_handler(16);
    let (_task, answer) = ask(&Arc::new(handler));
    begun.recv_timeout(LONG).expect("the query has begun");

    let (ran_tx, ran_rx) = mpsc::channel();
    tokio::spawn(async move { ran_tx.send(()) });
    let ran = ran_rx.recv_timeout(Duration::from_secs(5));
    release.send(()).unwrap();
    assert!(ran.is_ok(), "the query held the only worker thread");
    let answer = answer.recv_timeout(LONG).unwrap();
    assert!(answer.is_ok(), "{answer:?}");
}

/// A client that asks and leaves does not free its place while its query still runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_query_whose_client_left_still_counts_as_running() {
    let (handler, begun, release) = stuck_handler(1);
    let handler = Arc::new(handler);
    let (first, _) = ask(&handler);
    begun.recv_timeout(LONG).expect("the first query has begun");
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());

    let (_second, answer) = ask(&handler);
    assert!(
        begun.recv_timeout(Duration::from_millis(500)).is_err(),
        "the second query ran beside the first with one permit"
    );
    // One for each query.
    release.send(()).unwrap();
    release.send(()).unwrap();
    begun
        .recv_timeout(LONG)
        .expect("the second query has begun");
    let answer = answer.recv_timeout(LONG).unwrap();
    assert!(answer.is_ok(), "{answer:?}");
}

/// A panic in a query is that query's error. Its permit comes back, and the next is answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_in_a_query_is_an_error_of_that_query() {
    let first = std::sync::atomic::AtomicBool::new(true);
    let on_walk = move || {
        if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
            panic!("a bug in a query handler");
        }
    };
    let handler = Arc::new(handler(on_walk, 1));
    let (_task, answer) = ask(&handler);
    let answer = answer
        .recv_timeout(LONG)
        .expect("an answer, not a dead task");
    assert!(
        answer
            .as_ref()
            .is_err_and(|e| e.starts_with(FAILED_QUERY) && e.contains("panicked")),
        "{answer:?}"
    );
    let (_task, answer) = ask(&handler);
    let answer = answer.recv_timeout(LONG).unwrap();
    assert!(answer.is_ok(), "{answer:?}");
}

/// A set whose walk does not end by itself for [`LONG`]. Says when the walk begins, and
/// at its end whether the query stopped it.
struct Endless {
    begun: Mutex<mpsc::Sender<()>>,
    stopped: Mutex<mpsc::Sender<bool>>,
}

impl UtxoQueryProvider for Endless {
    fn utxos_at_address_bytes(
        &self,
        _addr_bytes: &[u8],
        _at: &UtxoViewPoint,
    ) -> Option<Vec<UtxoSnapshot>> {
        Some(vec![])
    }
    fn utxos_all_in_order(
        &self,
        _at: &UtxoViewPoint,
        emit: &mut dyn FnMut(UtxoSnapshot) -> bool,
    ) -> Option<()> {
        self.begun.lock().unwrap().send(()).unwrap();
        let started = std::time::Instant::now();
        let mut wanted = true;
        while wanted && started.elapsed() < LONG {
            std::thread::sleep(Duration::from_millis(1));
            wanted = emit(UtxoSnapshot {
                tx_hash: vec![1; 32],
                output_index: 0,
                address_bytes: vec![0x61; 29],
                lovelace: 1_000_000,
                multi_asset: vec![],
                datum_hash: None,
                inline_datum: None,
                script_ref: None,
            });
        }
        let _ = self.stopped.lock().unwrap().send(!wanted);
        Some(())
    }
}

fn endless_handler() -> (
    Arc<PerQueryHandler>,
    mpsc::Receiver<()>,
    mpsc::Receiver<bool>,
) {
    let (begun_tx, begun_rx) = mpsc::channel();
    let (stopped_tx, stopped_rx) = mpsc::channel();
    let mut handler = QueryHandler::new(11);
    handler.set_utxo_provider(Arc::new(Endless {
        begun: Mutex::new(begun_tx),
        stopped: Mutex::new(stopped_tx),
    }));
    let handler = Arc::new(PerQueryHandler::fixed(Arc::new(RwLock::new(handler))));
    (handler, begun_rx, stopped_rx)
}

/// The walk over the whole set ends when the connection that asked for it ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_walk_over_the_whole_set_ends_with_its_connection() {
    let (handler, begun, stopped) = endless_handler();
    let (task, _answer) = ask(&handler);
    begun.recv_timeout(LONG).expect("the walk has begun");
    task.abort();
    let stopped = stopped.recv_timeout(2 * LONG).unwrap();
    assert!(stopped, "the walk went on for a client that had left");
}

/// The node's stop drops the runtime, which waits for its blocking threads. A walk over
/// the whole set does not hold it up.
#[test]
fn a_running_query_does_not_hold_up_the_end_of_the_runtime() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (handler, begun, stopped) = endless_handler();
    let _guard = runtime.enter();
    let (_task, _answer) = ask(&handler);
    begun.recv_timeout(LONG).expect("the walk has begun");
    drop(_guard);

    drop(runtime);
    let stopped = stopped.try_recv().expect("the runtime waited for the walk");
    assert!(stopped, "the walk ran to its own end");
}

/// A query of constant cost is answered while long ones hold every permit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_query_of_constant_cost_does_not_wait_for_long_ones() {
    let (handler, begun, release) = stuck_handler(1);
    let handler = Arc::new(handler);
    let (_long, long_answer) = ask(&handler);
    begun.recv_timeout(LONG).expect("the long query has begun");

    let (_short, answer) = ask_for(&handler, &CHAIN_POINT);
    let answer = answer.recv_timeout(Duration::from_secs(5));
    release.send(()).unwrap();
    assert!(
        answer.as_ref().is_ok_and(|a| a.is_ok()),
        "the tip query waited for a permit: {answer:?}"
    );
    assert!(long_answer.recv_timeout(LONG).unwrap().is_ok());
}

/// Which queries go without a permit: only those whose cost is constant.
#[test]
fn only_queries_of_constant_cost_go_without_a_permit() {
    use crate::node::n2c_query::has_constant_cost;
    /// `BlockQuery (QueryIfCurrent (Conway, query))`.
    fn conway(query: &[u8]) -> Vec<u8> {
        [&[0x82, 0x00, 0x82, 0x00, 0x82, 0x06][..], query].concat()
    }
    let constant = [
        vec![0x81, 0x01],                               // GetSystemStart
        vec![0x81, 0x02],                               // GetChainBlockNo
        CHAIN_POINT.to_vec(),                           // GetChainPoint
        vec![0x82, 0x00, 0x82, 0x02, 0x81, 0x00],       // GetInterpreter
        vec![0x82, 0x00, 0x82, 0x02, 0x81, 0x01],       // GetCurrentEra
        vec![0x82, 0x00, 0x83, 0x01, 0x81, 0x00, 0x06], // GetEraStart
        conway(&[0x81, 0x00]),                          // GetLedgerTip
        conway(&[0x81, 0x01]),                          // GetEpochNo
        conway(&[0x81, 0x03]),                          // GetCurrentPParams
    ];
    for query in constant {
        assert!(has_constant_cost(&query), "{query:02x?}");
    }
    let other = [
        WHOLE_UTXO.to_vec(),
        conway(&[0x82, 0x02, 0x80]),       // GetNonMyopicMemberRewards
        conway(&[0x82, 0x09, 0x81, 0x07]), // GetCBOR GetUTxOWhole
        conway(&[0x81, 0x10]),             // GetStakePools
        vec![],
        vec![0x82, 0x00],
        vec![0x9f, 0x03, 0xff],
    ];
    for query in other {
        assert!(!has_constant_cost(&query), "{query:02x?}");
    }
}

// ── A large reply is written as the client reads it ─────────────────────────────

/// `n` outputs of about 8 KB each. Counts those given out, and says at the end of the walk
/// whether it was stopped.
struct LargeSet {
    n: usize,
    panic_at: Option<usize>,
    given: Arc<std::sync::atomic::AtomicUsize>,
    stopped: Mutex<mpsc::Sender<bool>>,
}

const DATUM: usize = 8_000;

fn large_output(i: usize) -> UtxoSnapshot {
    let mut tx_hash = vec![0; 32];
    tx_hash[..8].copy_from_slice(&(i as u64).to_be_bytes());
    UtxoSnapshot {
        tx_hash,
        output_index: 0,
        address_bytes: vec![0x61; 29],
        lovelace: 1_000_000,
        multi_asset: vec![],
        datum_hash: None,
        inline_datum: Some(vec![i as u8; DATUM]),
        script_ref: None,
    }
}

impl UtxoQueryProvider for LargeSet {
    fn utxos_at_address_bytes(
        &self,
        _addr_bytes: &[u8],
        _at: &UtxoViewPoint,
    ) -> Option<Vec<UtxoSnapshot>> {
        Some(vec![])
    }
    fn utxos_all_in_order(
        &self,
        _at: &UtxoViewPoint,
        emit: &mut dyn FnMut(UtxoSnapshot) -> bool,
    ) -> Option<()> {
        let mut wanted = true;
        for i in 0..self.n {
            assert_ne!(Some(i), self.panic_at, "a bug in the walk");
            self.given.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            wanted = emit(large_output(i));
            if !wanted {
                break;
            }
        }
        let _ = self.stopped.lock().unwrap().send(!wanted);
        Some(())
    }
}

/// A local connection whose client has asked for the whole set and read nothing yet.
struct LargeReply {
    client: tokio::net::UnixStream,
    server: tokio::task::JoinHandle<Result<(), dugite_network::error::ProtocolError>>,
    given: Arc<std::sync::atomic::AtomicUsize>,
    stopped: mpsc::Receiver<bool>,
}

impl LargeReply {
    /// Over the node's own multiplexer, query server and handler; without a handshake.
    async fn ask(n: usize, panic_at: Option<usize>) -> Self {
        use tokio::io::AsyncWriteExt;
        let given = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (stopped_tx, stopped) = mpsc::channel();
        let mut handler = QueryHandler::new(11);
        handler.set_utxo_provider(Arc::new(LargeSet {
            n,
            panic_at,
            given: given.clone(),
            stopped: Mutex::new(stopped_tx),
        }));
        let handler = PerQueryHandler::fixed(Arc::new(RwLock::new(handler)));

        let (mut client, node) = tokio::net::UnixStream::pair().unwrap();
        let mut mux = dugite_network::Mux::new(dugite_network::UnixBearer::new(node), false);
        let mut channel = mux.subscribe(
            dugite_network::protocol::PROTOCOL_N2C_STATEQUERY,
            dugite_network::Direction::ResponderDir,
            1_048_576,
        );
        tokio::spawn(mux.run());
        let server = tokio::spawn(async move {
            dugite_network::protocol::local_state_query::server::LocalStateQueryServer::run(
                &mut channel,
                &handler,
            )
            .await
        });
        // MsgAcquire of the tip, then MsgQuery: SDUs of protocol 7 from the initiator.
        let query = [&[0x82, 0x03][..], &WHOLE_UTXO].concat();
        for message in [&[0x81, 0x08][..], &query[..]] {
            let sdu = [&[0, 0, 0, 0, 0, 7, 0, message.len() as u8][..], message].concat();
            client.write_all(&sdu).await.unwrap();
        }
        LargeReply {
            client,
            server,
            given,
            stopped,
        }
    }

    /// How many outputs were read from the set by the time that no more are.
    async fn given_until_it_waits(&self) -> usize {
        let mut last = 0;
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let now = self.given.load(std::sync::atomic::Ordering::SeqCst);
            if now > 0 && now == last {
                return now;
            }
            last = now;
        }
    }

    /// The payload of what the node sends, up to `len` bytes or the end of the connection.
    async fn read(&mut self, len: usize) -> Vec<u8> {
        use tokio::io::AsyncReadExt;
        let mut payload = Vec::new();
        let mut header = [0; 8];
        while payload.len() < len && self.client.read_exact(&mut header).await.is_ok() {
            let start = payload.len();
            let sdu = usize::from(u16::from_be_bytes([header[6], header[7]]));
            payload.resize(start + sdu, 0);
            self.client.read_exact(&mut payload[start..]).await.unwrap();
        }
        payload
    }
}

/// While the client does not read, the node holds a bounded part of the reply: 256 KiB that
/// wait for the multiplexer, 66 SDUs of 32 KiB that wait for the socket (one being written,
/// 64 queued, one before them), what the socket takes, and three pieces of about 72 KB on
/// the way there (at the server, in its channel, at the walk). That is under 3 MiB. The set
/// has 48 MB. When the client reads, it gets the bytes of the reply made whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_does_not_read_holds_a_bounded_part_of_the_whole_set() {
    const N: usize = 6_000;
    let mut reply = LargeReply::ask(N, None).await;
    let held = reply.given_until_it_waits().await * DATUM;
    assert!(
        held < 3 * 1024 * 1024,
        "{held} bytes of the reply were made"
    );

    let era = crate::node::n2c_query::types::ShelleyBasedEra::from_hfc_index(6).unwrap();
    let outputs = (0..N).map(large_output).collect();
    let mut expected = vec![0x81, 0x01, 0x82, 0x04];
    expected.extend(
        crate::node::n2c_query::encoding::encode_query_result_payload(
            &crate::node::n2c_query::types::QueryResult::UtxoByAddress(outputs, era),
        ),
    );
    let sent = reply.read(expected.len()).await;
    assert!(
        sent == expected,
        "{} of {} bytes",
        sent.len(),
        expected.len()
    );
    assert!(!reply.stopped.recv_timeout(LONG).unwrap());
}

/// A client that leaves without reading ends the walk that waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_walk_that_waits_for_its_client_ends_when_that_leaves() {
    let reply = LargeReply::ask(6_000, None).await;
    let given = reply.given_until_it_waits().await;
    drop(reply.client);
    let end = tokio::time::timeout(LONG, reply.server).await;
    assert!(end.expect("the server ends").unwrap().is_err());
    assert!(reply.stopped.recv_timeout(LONG).unwrap(), "{given} given");
}

/// A walk that fails after its first pieces were sent is an error of the connection, never
/// a finished reply with a part of the set.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_walk_that_fails_midway_does_not_finish_the_reply() {
    let reply = LargeReply::ask(100, Some(50)).await;
    let end = tokio::time::timeout(LONG, reply.server).await;
    let error = end.expect("the server ends").unwrap().unwrap_err();
    assert!(
        matches!(
            error,
            dugite_network::error::ProtocolError::QueryFailed { .. }
        ),
        "{error}"
    );
    assert_eq!(reply.given.load(std::sync::atomic::Ordering::SeqCst), 50);
}
