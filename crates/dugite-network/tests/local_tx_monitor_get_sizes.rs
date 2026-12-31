//! LocalTxMonitor `MsgReplyGetSizes` against the real mempool, over a real N2C socket.
//!
//! cardano-node answers `MsgGetSizes` from the pair read at `MsgAcquire`
//! (ouroboros-consensus `LocalTxMonitor/Server.hs` L37-43, L66-74):
//!
//! - `capacityInBytes`: the mempool's byte capacity, `2 * (maxBlockBodySize - 1024)` under the
//!   ledger's protocol parameters (`Mempool/Capacity.hs` L64-90, `Shelley/Ledger/Mempool.hs`
//!   L414-424);
//! - `sizeInBytes`: the summed charge of the pooled transactions, `sizeTxF + 4` each
//!   (`Shelley/Ledger/Mempool.hs` L426-436);
//! - `numberOfTxs`: the snapshot's transaction count.
//!
//! Neither of the first two is the wire length of the transactions, nor a transaction count.

use std::sync::Arc;
use std::time::Duration;

use dugite_mempool::{Mempool, MempoolConfig, TxOrigin};
use dugite_network::protocol::local_tx_monitor::server::LocalTxMonitorServer;
use dugite_network::protocol::{
    PROTOCOL_HANDSHAKE, PROTOCOL_N2C_STATEQUERY, PROTOCOL_N2C_TXMONITOR,
};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::Transaction;

const MAGIC: u64 = 1;

/// A Conway tx whose ledger size (`sizeTxF`: `array(3)` head, body, witnesses, `null` for no
/// auxiliary data) is `1 + body + wits + 1`, whatever `wire` says its wire length is.
fn tx(id: u8, body: usize, wits: usize) -> (Hash32, Transaction) {
    let hash = Hash32::from_bytes([id; 32]);
    let mut tx = Transaction::empty_with_hash(hash);
    tx.era = Era::Conway;
    tx.raw_body_cbor = Some(vec![0; body]);
    tx.raw_witness_cbor = Some(vec![0; wits]);
    (hash, tx)
}

fn params(max_block_body_size: u64) -> ProtocolParameters {
    let mut pp = ProtocolParameters::mainnet_defaults();
    pp.max_block_body_size = max_block_body_size;
    pp
}

/// A Babbage or Conway transaction without inputs and outputs, as it is submitted:
/// `[{0: [], 1: [], 2: fee, 3: 0}, {}, true, null]`.
fn tx_bytes(fee: u8) -> Vec<u8> {
    assert!(fee < 24, "one byte");
    vec![
        0x84, 0xa4, 0x00, 0x80, 0x01, 0x80, 0x02, fee, 0x03, 0x00, 0xa0, 0xf5, 0xf6,
    ]
}

/// The LocalStateQuery server the monitor client needs: it asks for the node's era before
/// `MsgHasTx`, whose id carries it. Answers `MsgAcquire` (`[8]`) with `MsgAcquired` (`[1]`) and
/// every `MsgQuery` (`[3, ..]`) with `MsgResult` (`[4, 6]`, Conway, the answer to
/// `GetCurrentEra`); takes `MsgRelease` (`[5]`) and ends at `MsgDone` or with the connection.
async fn answer_the_era(mut state_query: dugite_network::MuxChannel) {
    while let Ok(message) = state_query.recv().await {
        let reply: &[u8] = match message.get(1).copied() {
            Some(8) => &[0x81, 0x01],
            Some(3) => &[0x82, 0x04, 0x06],
            Some(5) => continue,
            _ => return,
        };
        if state_query.send(reply.to_vec()).await.is_err() {
            return;
        }
    }
}

/// Serve LocalTxMonitor on `listener` from `mempool` until the client says done.
async fn serve(listener: tokio::net::UnixListener, mempool: Arc<Mempool>) {
    let (stream, _) = listener.accept().await.unwrap();
    let mut mux = dugite_network::Mux::new(dugite_network::UnixBearer::new(stream), false);
    let mut hs = mux.subscribe(
        PROTOCOL_HANDSHAKE,
        dugite_network::Direction::ResponderDir,
        65536,
    );
    let mut monitor = mux.subscribe(
        PROTOCOL_N2C_TXMONITOR,
        dugite_network::Direction::ResponderDir,
        1_048_576,
    );
    let state_query = mux.subscribe(
        PROTOCOL_N2C_STATEQUERY,
        dugite_network::Direction::ResponderDir,
        1_048_576,
    );
    let mux_task = tokio::spawn(async move { mux.run().await });
    let era_task = tokio::spawn(answer_the_era(state_query));
    dugite_network::handshake::run_n2c_handshake_server(
        &mut hs,
        &dugite_network::N2CVersionData::new(MAGIC),
    )
    .await
    .unwrap();
    LocalTxMonitorServer::run(&mut monitor, &*mempool)
        .await
        .unwrap();
    era_task.abort();
    mux_task.abort();
}

async fn start(mempool: Arc<Mempool>) -> (dugite_network::N2CClient, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("node.socket");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    tokio::spawn(serve(listener, mempool));
    let client = dugite_network::N2CClient::connect(&socket, MAGIC)
        .await
        .unwrap();
    (client, dir)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_sizes_reports_the_byte_capacity_the_charged_bytes_and_the_tx_count() {
    let mempool = Arc::new(Mempool::new(MempoolConfig::default()));
    // maxBlockBodySize 65 536: capacity 2 * (65 536 - 1024) = 129 024 bytes. The pool's
    // transaction-COUNT limit is its default, 16 384, which must not be what is reported.
    mempool.update_capacity_from_params(
        &params(65_536),
        Era::Conway,
        dugite_mempool::TxMeasure::default(),
    );

    // sizeTxF 42 and 62 on wire lengths 200 and 300: charges 46 and 66, wire sum 500.
    let (h1, t1) = tx(1, 30, 10);
    let (h2, t2) = tx(2, 50, 10);
    mempool
        .add_tx_measured(h1, t1, 200, 0, TxOrigin::Local)
        .unwrap();
    mempool
        .add_tx_measured(h2, t2, 300, 0, TxOrigin::Local)
        .unwrap();

    let (mut client, _dir) = start(Arc::clone(&mempool)).await;
    client.monitor_acquire().await.unwrap();
    let (capacity, size, count) = client.monitor_get_sizes().await.unwrap();

    assert_eq!(capacity, 129_024, "capacityInBytes: 2 * (maxBBSize - 1024)");
    assert_eq!(size, 46 + 66, "sizeInBytes: sizeTxF + 4 per tx");
    assert_eq!(count, 2, "numberOfTxs");

    client.monitor_done().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_three_values_describe_the_acquired_snapshot_not_later_changes() {
    let mempool = Arc::new(Mempool::new(MempoolConfig::default()));
    mempool.update_capacity_from_params(
        &params(65_536),
        Era::Conway,
        dugite_mempool::TxMeasure::default(),
    );
    let (h1, t1) = tx(1, 30, 10);
    mempool
        .add_tx_measured(h1, t1, 200, 0, TxOrigin::Local)
        .unwrap();

    let (mut client, _dir) = start(Arc::clone(&mempool)).await;
    client.monitor_acquire().await.unwrap();
    assert_eq!(
        client.monitor_get_sizes().await.unwrap(),
        (129_024, 46, 1),
        "at acquire"
    );

    // After the acquire a tx is admitted AND the protocol parameters grow the capacity.
    let (h2, t2) = tx(2, 50, 10);
    mempool
        .add_tx_measured(h2, t2, 300, 0, TxOrigin::Local)
        .unwrap();
    mempool.update_capacity_from_params(
        &params(90_112),
        Era::Conway,
        dugite_mempool::TxMeasure::default(),
    );
    assert_eq!(mempool.len(), 2);

    assert_eq!(
        client.monitor_get_sizes().await.unwrap(),
        (129_024, 46, 1),
        "the held snapshot does not move"
    );

    // A new acquire reads all three again, together.
    client.monitor_release().await.unwrap();
    client.monitor_acquire().await.unwrap();
    assert_eq!(
        client.monitor_get_sizes().await.unwrap(),
        (2 * (90_112 - 1024), 46 + 66, 2),
        "after re-acquire"
    );

    client.monitor_done().await.unwrap();
}

/// A client that waits for a change (`MsgAwaitAcquire`) is answered once per ledger sync, when
/// the sync ends, with its slot, tx set and capacity together. That also holds for an empty
/// pool, where the slot is the only change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_client_gets_one_answer_per_sync_when_the_sync_ends() {
    const WHILE: Duration = Duration::from_millis(400);
    let mempool = Arc::new(Mempool::new(MempoolConfig::default()));
    mempool.follow_ledger(
        10,
        &params(65_536),
        Era::Conway,
        dugite_mempool::TxMeasure::default(),
    );
    let (h1, t1) = tx(1, 30, 10);
    mempool
        .add_tx_measured(h1, t1, 200, 0, TxOrigin::Local)
        .unwrap();
    let (mut client, _dir) = start(Arc::clone(&mempool)).await;
    assert_eq!(client.monitor_acquire().await.unwrap(), 10);

    for (slot, sizes) in [(11, (178_176, 0, 0)), (12, (178_176, 0, 0))] {
        let mut answer = tokio::spawn(async move {
            let slot = client.monitor_acquire().await.unwrap();
            (client, slot)
        });
        let early = tokio::time::timeout(WHILE, &mut answer).await;
        assert!(
            early.is_err(),
            "nothing has changed since slot {}",
            slot - 1
        );

        let sync = mempool.begin_sync().await;
        mempool.follow_ledger(
            slot,
            &params(90_112),
            Era::Conway,
            dugite_mempool::TxMeasure::default(),
        );
        let early = tokio::time::timeout(WHILE, &mut answer).await;
        assert!(
            early.is_err(),
            "the sync to slot {slot} has the new slot only"
        );
        mempool.remove_tx(&h1);
        let early = tokio::time::timeout(WHILE, &mut answer).await;
        assert!(early.is_err(), "the sync to slot {slot} is still open");
        drop(sync);

        let answered = tokio::time::timeout(Duration::from_secs(10), answer).await;
        let acquired;
        (client, acquired) = answered.expect("the sync has ended").unwrap();
        assert_eq!(acquired, slot);
        assert_eq!(client.monitor_get_sizes().await.unwrap(), sizes);
    }
    client.monitor_done().await.unwrap();
}

/// `MsgNextTx` walks the acquired snapshot: a tx that has been mined, dropped with its parent or
/// decoded again for a new era since is served as it was, in order, and the client's snapshot is
/// all that keeps it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn next_tx_serves_the_txs_that_left_the_pool_after_the_acquire() {
    let mempool = Arc::new(Mempool::new(MempoolConfig::default()));
    let mut sent = Vec::new();
    for id in 1..=3 {
        let (hash, mut tx) = tx(id, 30, 10);
        tx.era = Era::Babbage;
        // The client reads each served tx with the decoder of its era, so these are txs.
        tx.raw_cbor = Some(tx_bytes(id));
        sent.push((hash, tx.raw_cbor.clone().unwrap()));
        mempool
            .add_tx_measured(hash, tx, 200, 0, TxOrigin::Local)
            .unwrap();
    }
    let (mut client, _dir) = start(Arc::clone(&mempool)).await;
    client.monitor_acquire().await.unwrap();

    let gone = mempool.remove_tx(&sent[0].0).expect("pooled");
    mempool.remove_tx(&sent[1].0).expect("pooled");
    let mut decoded_again = mempool.get_tx(&sent[2].0).expect("pooled");
    decoded_again.era = Era::Conway;
    decoded_again.raw_cbor = Some(tx_bytes(9));
    assert!(mempool.replace_tx_object(decoded_again));
    assert_eq!(mempool.len(), 1);
    assert_eq!(Arc::strong_count(&gone), 2, "this test and the snapshot");

    for (hash, cbor) in &sent {
        assert!(client.monitor_has_tx(hash.as_bytes()).await.unwrap());
        let (_, served) = client.monitor_next_tx().await.unwrap().expect("a tx");
        assert_eq!(&served, cbor);
    }
    assert!(client.monitor_next_tx().await.unwrap().is_none());
    assert!(
        client.monitor_next_tx().await.unwrap().is_none(),
        "stays at the end"
    );

    client.monitor_release().await.unwrap();
    client.monitor_acquire().await.unwrap();
    assert_eq!(Arc::strong_count(&gone), 1, "nobody keeps the old snapshot");
    let (_, served) = client.monitor_next_tx().await.unwrap().expect("a tx");
    assert_eq!(served, tx_bytes(9), "the pool's present object");
    assert!(client.monitor_next_tx().await.unwrap().is_none());
    client.monitor_done().await.unwrap();
}
