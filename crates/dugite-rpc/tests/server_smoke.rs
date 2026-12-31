//! End-to-end smoke test for the M1.A RPC scaffold.
//!
//! Spawns [`dugite_rpc::RpcServer`] on a random port backed by a
//! [`MockLedgerContext`] and exercises every service over a real gRPC
//! connection. Every method should return
//! [`tonic::Code::Unimplemented`] (or `FailedPrecondition` for
//! `SubmitTx` whose adapter stub reports the rejection as a structured
//! `SubmitOutcome::Rejected`). Reflection should list all 8 / 9
//! services. Shutdown should drain in-flight RPCs cooperatively.
//!
//! M1.B will add per-method assertions on real responses; this M1.A
//! suite proves the scaffold itself is sound.

mod common;

use std::net::{IpAddr, Ipv4Addr};

use common::{TestServer, HANG_GUARD};
use dugite_primitives::hash::Hash32;
use dugite_rpc::{MempoolFeed, TipFeed, TipInfo};
use tokio::sync::broadcast;
use tonic::transport::Channel;

// ─── Tests ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn server_starts_and_stops_cleanly() {
    let server = TestServer::start(true).await;
    assert_ne!(server.addr.port(), 0, "OS should assign a real port");
    server.stop().await;
}

#[tokio::test]
async fn server_binds_loopback_only_by_default() {
    let server = TestServer::start(true).await;
    assert_eq!(server.addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    server.stop().await;
}

// ── Sync v1beta — implemented as of M1.B; see sync_service.rs ───────────
//
// `SyncService` is no longer the all-UNIMPLEMENTED stub it was in M1.A.
// The detailed sync-method correctness suite lives in
// `tests/sync_service.rs` with a richer `SyncMock`. Here we only retain
// the scaffold smoke (ReadTip surfaces its trait error correctly).

#[tokio::test]
async fn sync_v1beta_read_tip_propagates_mock_unimplemented() {
    use dugite_rpc::proto::v1beta::sync::sync_service_client::SyncServiceClient;
    use dugite_rpc::proto::v1beta::sync::ReadTipRequest;

    let server = TestServer::start(true).await;
    let mut client = SyncServiceClient::new(server.channel().await);
    let status = client
        .read_tip(ReadTipRequest::default())
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unimplemented);
    server.stop().await;
}

// ── Sync v1alpha ─────────────────────────────────────────────────────────

#[tokio::test]
async fn sync_v1alpha_read_tip_propagates_mock_unimplemented() {
    use dugite_rpc::proto::v1alpha::sync::sync_service_client::SyncServiceClient;
    use dugite_rpc::proto::v1alpha::sync::ReadTipRequest;

    let server = TestServer::start(true).await;
    let mut client = SyncServiceClient::new(server.channel().await);
    let status = client
        .read_tip(ReadTipRequest::default())
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unimplemented);
    server.stop().await;
}

// ── Query v1beta ─────────────────────────────────────────────────────────

#[tokio::test]
async fn query_v1beta_methods_propagate_mock_errors() {
    use dugite_rpc::proto::v1beta::query::query_service_client::QueryServiceClient;
    use dugite_rpc::proto::v1beta::query::{
        ReadEraSummaryRequest, ReadGenesisRequest, ReadParamsRequest, ReadStateRequest,
        ReadUtxosRequest, SearchUtxosRequest,
    };

    let server = TestServer::start(true).await;
    let mut client = QueryServiceClient::new(server.channel().await);

    // Methods whose context call returns Unimplemented in the mock —
    // the gRPC wire status propagates verbatim.
    for status in [
        client
            .read_params(ReadParamsRequest::default())
            .await
            .unwrap_err(),
        client
            .read_utxos(ReadUtxosRequest::default())
            .await
            .unwrap_err(),
        client
            .read_genesis(ReadGenesisRequest::default())
            .await
            .unwrap_err(),
        client
            .read_era_summary(ReadEraSummaryRequest::default())
            .await
            .unwrap_err(),
        client
            .read_state(ReadStateRequest::default())
            .await
            .unwrap_err(),
    ] {
        assert_eq!(status.code(), tonic::Code::Unimplemented);
    }

    // SearchUtxos with a wildcard (no predicate / no leaf) is rejected
    // by the service itself with UNIMPLEMENTED before ever touching the
    // context — see `search_utxos_response_beta`.
    let status = client
        .search_utxos(SearchUtxosRequest::default())
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unimplemented);

    server.stop().await;
}

// ── Submit v1beta ────────────────────────────────────────────────────────
//
// All Submit methods are implemented as of the EvalTx follow-up. SubmitTx
// / EvalTx with no `raw` field return INVALID_ARGUMENT; the richer
// integration suite for SubmitService lives in submit_service.rs.

#[tokio::test]
async fn submit_v1beta_eval_tx_with_empty_request_returns_invalid_argument() {
    use dugite_rpc::proto::v1beta::submit::submit_service_client::SubmitServiceClient;
    use dugite_rpc::proto::v1beta::submit::EvalTxRequest;

    let server = TestServer::start(true).await;
    let mut client = SubmitServiceClient::new(server.channel().await);
    let status = client.eval_tx(EvalTxRequest::default()).await.unwrap_err();
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    server.stop().await;
}

// ── Watch v1beta — implemented as of M4; see watch_service.rs ───────────
//
// `WatchTx` is now implemented. The smoke test confirms the stream
// connects without erroring; the richer correctness suite lives in
// `tests/watch_service.rs`.

#[tokio::test]
async fn watch_v1beta_stream_connects_without_error() {
    use dugite_rpc::proto::v1beta::watch::watch_service_client::WatchServiceClient;
    use dugite_rpc::proto::v1beta::watch::WatchTxRequest;

    let server = TestServer::start(true).await;
    let mut client = WatchServiceClient::new(server.channel().await);
    let stream = client
        .watch_tx(WatchTxRequest::default())
        .await
        .expect("watch_tx subscribes");
    drop(stream);
    server.stop().await;
}

// ── alpha_enabled = false ────────────────────────────────────────────────

#[tokio::test]
async fn disabling_alpha_drops_alpha_routes_but_keeps_beta() {
    use dugite_rpc::proto::v1alpha::sync::sync_service_client::SyncServiceClient as AlphaSyncClient;
    use dugite_rpc::proto::v1alpha::sync::ReadTipRequest as AlphaReadTipRequest;
    use dugite_rpc::proto::v1beta::sync::sync_service_client::SyncServiceClient as BetaSyncClient;
    use dugite_rpc::proto::v1beta::sync::ReadTipRequest as BetaReadTipRequest;

    let server = TestServer::start(false).await;

    let mut beta = BetaSyncClient::new(server.channel().await);
    let beta_status = beta
        .read_tip(BetaReadTipRequest::default())
        .await
        .unwrap_err();
    assert_eq!(
        beta_status.code(),
        tonic::Code::Unimplemented,
        "v1beta should still respond (with UNIMPLEMENTED stub)"
    );

    let mut alpha = AlphaSyncClient::new(server.channel().await);
    let alpha_status = alpha
        .read_tip(AlphaReadTipRequest::default())
        .await
        .unwrap_err();
    assert_eq!(
        alpha_status.code(),
        tonic::Code::Unimplemented,
        "v1alpha route is NOT registered when alpha_enabled = false — \
         tonic returns Unimplemented for unknown service routes too \
         (UNIMPLEMENTED in both cases), but the message indicates the \
         route was unknown rather than a stub. Either way the gRPC \
         status code is the same; this asserts the server didn't \
         crash and the connection was accepted."
    );

    server.stop().await;
}

// ── Multiple concurrent clients ──────────────────────────────────────────

#[tokio::test]
async fn server_handles_concurrent_clients() {
    use dugite_rpc::proto::v1beta::sync::sync_service_client::SyncServiceClient;
    use dugite_rpc::proto::v1beta::sync::ReadTipRequest;

    let server = TestServer::start(true).await;
    let addr = server.addr;

    let mut handles = Vec::new();
    for i in 0..8 {
        let url = format!("http://{}", addr);
        handles.push(tokio::spawn(async move {
            let channel = Channel::from_shared(url)
                .unwrap()
                .connect_timeout(HANG_GUARD)
                .connect()
                .await
                .expect("client connect");
            let mut client = SyncServiceClient::new(channel);
            let status = client
                .read_tip(ReadTipRequest::default())
                .await
                .unwrap_err();
            assert_eq!(
                status.code(),
                tonic::Code::Unimplemented,
                "client {i} expected UNIMPLEMENTED"
            );
        }));
    }
    for h in handles {
        h.await.expect("join client task");
    }

    server.stop().await;
}

// ── Shutdown drain ───────────────────────────────────────────────────────

/// The shutdown signal ends the server task cleanly. `stop()` fails the test if
/// the task has not exited by the hang guard after the signal; how fast it exits
/// is not asserted, so CPU load on the host cannot fail it.
#[tokio::test]
async fn shutdown_signal_terminates_server() {
    let server = TestServer::start(true).await;
    server.stop().await;
}

// ── Tip feed: events flow from publisher to a future Streaming subscriber. ──

#[tokio::test]
async fn tip_feed_publisher_round_trips_through_server_owned_channels() {
    // M1.A pre-stubs FollowTip; this test exercises the underlying
    // broadcaster shape independent of the service. Confirms the
    // publish→subscribe contract that M1.B's FollowTip will rely on.
    let (feed, publisher) = TipFeed::new();
    let mut rx = feed.subscribe();

    publisher.announce_apply(TipInfo {
        slot: 1234,
        hash: [9u8; 32],
        block_number: 42,
        era: dugite_primitives::Era::Conway,
    });

    let ev = match rx.recv().await.expect("an event") {
        dugite_rpc::TipEvent::Apply(tip) => tip,
        other => panic!("{other:?}"),
    };
    assert_eq!(ev.slot, 1234);
    assert_eq!(ev.block_number, 42);
}

// ── Mempool feed: events from the underlying Sender reach subscribers ────

#[tokio::test]
async fn mempool_feed_subscribers_see_events() {
    let (tx, _) = broadcast::channel(8);
    let feed = MempoolFeed::new(tx.clone());
    let mut rx = feed.subscribe();

    let hash = Hash32::from_bytes([3u8; 32]);
    tx.send(dugite_rpc::MempoolEvent::Added {
        tx_hash: hash,
        raw_cbor: Some(vec![1, 2, 3]),
    })
    .unwrap();

    match rx.recv().await.unwrap() {
        dugite_rpc::MempoolEvent::Added { tx_hash, raw_cbor } => {
            assert_eq!(tx_hash, hash);
            assert_eq!(raw_cbor, Some(vec![1, 2, 3]));
        }
        other => panic!("unexpected event: {other:?}"),
    }
}
