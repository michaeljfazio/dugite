//! A server over a context that answers nothing, for tests of the server itself.

// Not every test file uses all of it.
#![allow(dead_code)]

pub mod certificate;

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

/// Waits on the local test server (connect, shutdown, a stream message) are hang
/// guards: far above what a stub server needs, so CPU load on the host cannot
/// fail them, while a server that never answers still fails the test.
pub const HANG_GUARD: Duration = Duration::from_secs(30);

use async_trait::async_trait;
use dugite_mempool::{Mempool, MempoolConfig};
use dugite_primitives::address::Address;
use dugite_primitives::block::Point;
use dugite_primitives::hash::{Hash32, TransactionHash};
use dugite_primitives::transaction::TransactionInput;
use dugite_rpc::context::{EraHistoryView, GenesisView, ParamsView};
use dugite_rpc::{
    noop_metrics, LedgerContext, MempoolFeed, RawBlock, RawTx, RpcConfig, RpcError, RpcServer,
    SubmitOutcome, TipFeed, TipInfo, TipPublisher, UtxoSnapshot,
};
use tokio::sync::watch;
use tonic::transport::Channel;

// ─── MockLedgerContext ────────────────────────────────────────────────────

/// In-test [`LedgerContext`] impl. Every method returns
/// `RpcError::Unimplemented` so service stubs propagate
/// `Status::Unimplemented`. `mempool_contains` always returns `false`.
pub struct MockLedgerContext;

#[async_trait]
impl LedgerContext for MockLedgerContext {
    async fn tip(&self) -> Result<TipInfo, RpcError> {
        Err(RpcError::Unimplemented("mock::tip"))
    }
    async fn block_by_hash(&self, _: &Hash32) -> Result<Option<RawBlock>, RpcError> {
        Err(RpcError::Unimplemented("mock::block_by_hash"))
    }
    async fn block_at_slot(&self, _: u64) -> Result<Option<RawBlock>, RpcError> {
        Err(RpcError::Unimplemented("mock::block_at_slot"))
    }
    async fn block_after(&self, _: u64) -> Result<Option<RawBlock>, RpcError> {
        Err(RpcError::Unimplemented("mock::block_after"))
    }
    async fn intersect(&self, _: &[Point]) -> Result<Option<Point>, RpcError> {
        Err(RpcError::Unimplemented("mock::intersect"))
    }
    async fn blocks_range(&self, _: u64, _: u64, _: usize) -> Result<Vec<RawBlock>, RpcError> {
        Err(RpcError::Unimplemented("mock::blocks_range"))
    }
    async fn utxo_by_ref(&self, _: &[TransactionInput]) -> Result<Vec<UtxoSnapshot>, RpcError> {
        Err(RpcError::Unimplemented("mock::utxo_by_ref"))
    }
    async fn utxos_by_address(&self, _: &Address) -> Result<Vec<UtxoSnapshot>, RpcError> {
        Err(RpcError::Unimplemented("mock::utxos_by_address"))
    }
    async fn utxos_by_payment_credential(&self, _: &Hash32) -> Result<Vec<UtxoSnapshot>, RpcError> {
        Err(RpcError::Unimplemented("mock::utxos_by_payment_credential"))
    }
    async fn utxos_by_asset(
        &self,
        _: &Hash32,
        _: Option<&[u8]>,
    ) -> Result<Vec<UtxoSnapshot>, RpcError> {
        Err(RpcError::Unimplemented("mock::utxos_by_asset"))
    }
    async fn current_era(&self) -> Result<dugite_primitives::Era, RpcError> {
        Ok(dugite_primitives::Era::Conway)
    }
    async fn params_at_tip(&self) -> Result<ParamsView, RpcError> {
        Err(RpcError::Unimplemented("mock::params_at_tip"))
    }
    async fn era_history(&self) -> Result<EraHistoryView, RpcError> {
        Err(RpcError::Unimplemented("mock::era_history"))
    }
    async fn genesis(&self) -> Result<GenesisView, RpcError> {
        Err(RpcError::Unimplemented("mock::genesis"))
    }
    async fn submit_tx(&self, _: u16, _: &[u8]) -> SubmitOutcome {
        SubmitOutcome::Rejected {
            reason: "mock::submit_tx not implemented".into(),
        }
    }
    async fn eval_tx(&self, _: u16, _: &[u8]) -> Result<dugite_rpc::EvalOutcome, RpcError> {
        Ok(dugite_rpc::EvalOutcome {
            fee: 0,
            error: Some("mock::eval_tx not implemented".into()),
            redeemers: Vec::new(),
        })
    }
    async fn utxos_filter(
        &self,
        _: &(dyn for<'a> Fn(&'a UtxoSnapshot) -> bool + Send + Sync),
        _: usize,
    ) -> Result<Vec<UtxoSnapshot>, RpcError> {
        Err(RpcError::Unimplemented("mock::utxos_filter"))
    }
    async fn datum_by_hash(&self, _: &Hash32) -> Result<Option<Vec<u8>>, RpcError> {
        Ok(None)
    }
    async fn tx_by_hash(&self, _: &TransactionHash) -> Result<Option<RawTx>, RpcError> {
        Ok(None)
    }
    async fn ledger_state(&self) -> Result<dugite_rpc::LedgerStateView, RpcError> {
        Err(RpcError::Unimplemented("mock::ledger_state"))
    }
    async fn mempool_snapshot(&self) -> Result<Vec<RawTx>, RpcError> {
        Err(RpcError::Unimplemented("mock::mempool_snapshot"))
    }
    async fn mempool_contains(&self, _: &TransactionHash) -> bool {
        false
    }
}

// ─── Test scaffolding ─────────────────────────────────────────────────────

pub struct TestServer {
    pub addr: std::net::SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    pub join: tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
    /// As in a node: without it every stream ends.
    _publisher: TipPublisher,
}

impl TestServer {
    pub async fn start(alpha_enabled: bool) -> Self {
        Self::start_with(RpcConfig {
            alpha_enabled,
            ..Default::default()
        })
        .await
    }

    /// `config` with a free port of the loopback address.
    pub async fn start_with(config: RpcConfig) -> Self {
        Self::try_start(config).await.expect("start RPC server")
    }

    pub async fn try_start(config: RpcConfig) -> std::io::Result<Self> {
        let config = RpcConfig {
            bind: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            ..config
        };
        let (tip_feed, publisher) = TipFeed::new();
        // The MempoolFeed needs a broadcast::Sender — a stand-alone
        // mempool gives us one without dragging in Node setup.
        let mempool = Arc::new(Mempool::new(MempoolConfig::default()));
        let mempool_feed = MempoolFeed::new(mempool.tx_events());

        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let handle = RpcServer::start(
            Arc::new(config),
            Arc::new(MockLedgerContext),
            tip_feed,
            mempool_feed,
            noop_metrics(),
            shutdown_rx,
        )
        .await?;

        Ok(Self {
            addr: handle.local_addr,
            shutdown_tx,
            join: handle.join,
            _publisher: publisher,
        })
    }

    pub async fn channel(&self) -> Channel {
        let url = format!("http://{}", self.addr);
        Channel::from_shared(url)
            .unwrap()
            .connect_timeout(HANG_GUARD)
            .connect()
            .await
            .expect("connect to RPC server")
    }

    pub async fn stop(self) {
        let _ = self.shutdown_tx.send(true);
        // Give the server a moment to drain. If it doesn't exit cleanly
        // we surface the join error to the test.
        match tokio::time::timeout(HANG_GUARD, self.join).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(e))) => panic!("server task errored: {e}"),
            Ok(Err(e)) => panic!("server task panicked: {e}"),
            Err(_) => panic!("server task did not exit after the shutdown signal"),
        }
    }
}
