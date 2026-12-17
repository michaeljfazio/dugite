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

use dugite_mempool::{Mempool, MempoolConfig, TxOrigin};
use dugite_network::protocol::local_tx_monitor::server::LocalTxMonitorServer;
use dugite_network::protocol::{PROTOCOL_HANDSHAKE, PROTOCOL_N2C_TXMONITOR};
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
    let mux_task = tokio::spawn(async move { mux.run().await });
    dugite_network::handshake::run_n2c_handshake_server(
        &mut hs,
        &dugite_network::N2CVersionData::new(MAGIC),
    )
    .await
    .unwrap();
    LocalTxMonitorServer::run(&mut monitor, &*mempool, || 10)
        .await
        .unwrap();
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
    mempool.update_capacity_from_params(&params(65_536), Era::Conway);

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
    mempool.update_capacity_from_params(&params(65_536), Era::Conway);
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
    mempool.update_capacity_from_params(&params(90_112), Era::Conway);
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
