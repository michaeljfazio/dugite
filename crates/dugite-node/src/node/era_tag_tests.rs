//! A peer-supplied block's era tag must not steer the ledger (#1233).
//!
//! These tests drive the REAL node path: a `Node` built by `Node::new` on a
//! temporary database, a block pushed through the `fetched_blocks_rx` channel,
//! and `apply_fetched_block` (ChainSelQueue -> ChainDB -> header validation ->
//! ledger apply -> rollback on failure). Nothing is mocked below that.
//!
//! The block bytes come from the real forge (`forge_block`) with a pool that
//! sits in the `set` snapshot and holds real VRF, KES and opcert keys, so the
//! ONLY thing that can reject a re-tagged copy is the era check: every case
//! first proves the honest, untagged copy of the same bytes passes
//! `validate_peer_header_full`.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use dugite_crypto::keys::PaymentSigningKey;
use dugite_crypto::{kes, vrf};
use dugite_ledger::state::{PoolRegistration, StakeSnapshot};
use dugite_primitives::block::{Block, Point, ProtocolVersion};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, blake2b_256, Hash32};
use dugite_primitives::time::{BlockNo, EpochNo, SlotNo};
use dugite_primitives::value::Lovelace;
use tokio::sync::mpsc;

use super::connection_lifecycle::{FetchedBlock, PeerFailureKind};
use super::{Node, NodeArgs, StoredBlockPeers};
use crate::config::NodeConfig;
use crate::forge::{forge_block, BlockProducerConfig, BlockProducerCredentials};
use crate::topology::Topology;

pub(super) const EPOCH_LENGTH: u64 = 100;
const SLOTS_PER_KES_PERIOD: u64 = 129_600;

/// A devnet-shaped Shelley genesis. `systemStart` is far in the past so every
/// slot the tests use is behind the wall clock (no FutureBlock).
pub(super) fn shelley_genesis_json(pv_major: u64, security_param: u64) -> String {
    format!(
        r#"{{
  "systemStart": "2020-01-01T00:00:00Z",
  "networkMagic": 42,
  "networkId": "Testnet",
  "activeSlotsCoeff": 0.5,
  "securityParam": {security_param},
  "epochLength": {EPOCH_LENGTH},
  "slotLength": 1,
  "maxLovelaceSupply": 60000000000000000,
  "maxKESEvolutions": 62,
  "slotsPerKESPeriod": {SLOTS_PER_KES_PERIOD},
  "genDelegs": {{}}, "initialFunds": {{}}, "updateQuorum": 2,
  "protocolParams": {{
    "extraEntropy": {{ "tag": "NeutralNonce" }}, "decentralisationParam": 0, "minFeeA": 44, "minFeeB": 155381, "maxBlockBodySize": 90112,
    "maxTxSize": 16384, "maxBlockHeaderSize": 1100, "keyDeposit": 2000000,
    "poolDeposit": 500000000, "minPoolCost": 340000000, "eMax": 18,
    "nOpt": 500, "a0": 0.3, "rho": 0.003, "tau": 0.2,
    "protocolVersion": {{ "major": {pv_major}, "minor": 0 }}
  }}
}}"#
    )
}

/// Real keys for one pool: Ed25519 cold key, VRF, Sum6Kes, and an opcert signed
/// by the cold key.
pub(super) fn pool_credentials() -> (BlockProducerCredentials, Hash32) {
    pool_credentials_with_counter(0)
}

/// [`pool_credentials`] with the operational certificate's issue number
/// `opcert_seq`: the same pool, VRF and KES keys, a differently signed opcert.
pub(super) fn pool_credentials_with_counter(opcert_seq: u64) -> (BlockProducerCredentials, Hash32) {
    let cold_sk = PaymentSigningKey::from_bytes(&[0x11; 32]).expect("cold key");
    let cold_vkey = cold_sk.verification_key().to_bytes().to_vec();
    let pool_id = blake2b_224(&cold_vkey);

    let vrf_kp = vrf::generate_vrf_keypair_from_secret(&[0x22; 32]);
    let (kes_sk, kes_pk) = kes::kes_keygen(&[0x33; 32]).expect("kes keygen");

    let opcert_kes_period = 0u64;
    let signable =
        dugite_crypto::ocert::ocert_signable_bytes(&kes_pk, opcert_seq, opcert_kes_period);
    let sigma = cold_sk.sign(&signable);

    let vrf_keyhash = blake2b_256(&vrf_kp.public_key);
    (
        BlockProducerCredentials {
            vrf_skey: *vrf_kp.secret_key(),
            vrf_vkey: vrf_kp.public_key,
            cold_vkey,
            kes_skey: dugite_crypto::kes::KesHotKey::new(kes_sk),
            kes_vkey: kes_pk.to_vec(),
            opcert_sequence: opcert_seq,
            opcert_kes_period,
            opcert_sigma: sigma,
            pool_id,
            voting_keys: Vec::new(),
        },
        vrf_keyhash,
    )
}

/// The wire block number of the block at `position` in a harness chain.
///
/// Harness chains are numbered from 1: the bootstrap block is "block 1" and
/// every test's literals count on from it. Haskell numbers the FIRST block of a
/// chain 0 (`expectedFirstBlockNo`) and the node enforces that, so the number
/// forged into the header is one less than the position.
pub(super) fn wire_block_no(position: u64) -> BlockNo {
    assert!(position >= 1, "harness positions start at 1");
    BlockNo(position - 1)
}

/// Every line that names the txs a pass removed: (emitting thread, the txs). Filled by the
/// capture layer of [`install_test_subscriber`].
pub(super) static DROPPED_TX_EVENTS: std::sync::Mutex<Vec<(std::thread::ThreadId, String)>> =
    std::sync::Mutex::new(Vec::new());

/// Records which thread removed txs from a pool, and which.
struct DroppedTxCapture;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for DroppedTxCapture {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        #[derive(Default)]
        struct Fields {
            message: String,
            txs: String,
        }
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                match field.name() {
                    "message" => self.message = format!("{value:?}"),
                    "txs" => self.txs = format!("{value:?}"),
                    _ => {}
                }
            }
        }
        let mut f = Fields::default();
        event.record(&mut f);
        if f.message.contains("no longer valid") {
            DROPPED_TX_EVENTS
                .lock()
                .unwrap()
                .push((std::thread::current().id(), f.txs));
        }
    }
}

/// Installs the process-wide test subscriber once; later calls are no-ops. It is global because
/// the code under test logs from threads of the blocking pool, which a thread-scoped default
/// would not see. Every test of the process shares it, so a test that reads its events must key
/// them on something of its own (the tx hash), never on a count of the whole process.
pub(super) fn install_test_subscriber() {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::Layer;
    let fmt = tracing_subscriber::fmt::layer()
        .with_test_writer()
        .with_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        );
    let _ = tracing_subscriber::registry()
        .with(fmt)
        .with(DroppedTxCapture)
        .try_init();
}

pub(super) struct Harness {
    pub(super) node: Node,
    pub(super) creds: BlockProducerCredentials,
    pub(super) tx: mpsc::Sender<super::forge_task::ToApply>,
    pub(super) peer_rx: mpsc::Receiver<(std::net::SocketAddr, PeerFailureKind)>,
    pub(super) dir: tempfile::TempDir,
}

thread_local! {
    static VOLATILE_RETAIN: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

thread_local! {
    static GENESIS_MODE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the nodes the calling test builds from here on run in Genesis mode.
pub(super) fn build_in_genesis_mode(on: bool) {
    GENESIS_MODE.set(on);
}

/// Every node the calling test builds from here on, restarted ones included,
/// keeps `blocks` blocks volatile. It stands in for `DUGITE_VOLATILE_RETAIN`,
/// which is process-wide: `cargo test` and `cargo llvm-cov` run a crate's tests
/// as threads of one process.
pub(super) fn retain_volatile_blocks(blocks: u64) {
    VOLATILE_RETAIN.set(Some(blocks));
}

/// `Node::new` on the database in `dir`, as the harness builds it.
pub(super) fn build_node(dir: &std::path::Path, storage: dugite_storage::StorageConfig) -> Node {
    try_build_node(dir, storage).expect("Node::new on a temp database")
}

/// As [`build_node`], with these hard fork triggers in the configuration.
pub(super) fn build_node_with_triggers(
    dir: &std::path::Path,
    storage: dugite_storage::StorageConfig,
    triggers: &std::collections::BTreeMap<Era, u64>,
) -> Node {
    let mut config = config_for_magic(42);
    set_triggers(&mut config, triggers);
    try_build_node_with_config(dir, storage, config).expect("Node::new on a temp database")
}

fn config_for_magic(magic: u64) -> NodeConfig {
    NodeConfig {
        shelley_genesis_file: Some("shelley-genesis.json".into()),
        network_magic: Some(magic),
        ..NodeConfig::default()
    }
}

/// Drop `node` and wait until nothing holds its database, for a test that opens
/// the same directory again. The chain-selection task has a share of the
/// `ChainDB` and lets go of it only when it runs next, after the drop. (A real
/// restart is a new process.)
pub(super) async fn close_node(node: Node) {
    let db = node.database_path.clone();
    let chain_db = Arc::downgrade(&node.chain_db);
    let ledger = Arc::downgrade(&node.ledger_state);
    drop(node);
    let limit = std::time::Duration::from_secs(10);
    let start = std::time::Instant::now();
    loop {
        // The count is zero before the database itself is dropped, so ask the
        // locks too.
        let holders = (chain_db.strong_count(), ledger.strong_count());
        let locks = if holders == (0, 0) {
            let chain = dugite_storage::db_lock::DbDirLock::acquire(&db).map(drop);
            let store = dugite_lsm::check_unlocked(&db.join("utxo-store"));
            if chain.is_ok() && store.is_ok() {
                return;
            }
            format!("{chain:?}, {store:?}")
        } else {
            "not asked".into()
        };
        assert!(
            start.elapsed() < limit,
            "a task still holds the database {limit:?} after the node was dropped: \
             {} on the ChainDB, {} on the ledger; locks: {locks}",
            holders.0,
            holders.1,
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

/// As [`build_node`], returning `Node::new`'s error.
pub(super) fn try_build_node(
    dir: &std::path::Path,
    storage: dugite_storage::StorageConfig,
) -> anyhow::Result<Node> {
    try_build_node_for_magic(dir, storage, 42)
}

/// As [`try_build_node`] for the network `magic`.
pub(super) fn try_build_node_for_magic(
    dir: &std::path::Path,
    storage: dugite_storage::StorageConfig,
    magic: u64,
) -> anyhow::Result<Node> {
    try_build_node_with_config(dir, storage, config_for_magic(magic))
}

/// `Node::new` on the database in `dir` for `config`, whose files resolve
/// against `dir` (where `config.json` is taken to live), as `run_node` does.
/// Without triggers the chain starts in the era of its genesis protocol version
/// (`start_in_the_genesis_era`); [`try_build_node_as_configured`] adds nothing.
pub(super) fn try_build_node_with_config(
    dir: &std::path::Path,
    storage: dugite_storage::StorageConfig,
    config: NodeConfig,
) -> anyhow::Result<Node> {
    try_build_node_with_credentials(dir, storage, config, None)
}

/// The triggers of a chain that starts in `era`.
pub(super) fn triggers_up_to(era: Era) -> std::collections::BTreeMap<Era, u64> {
    (Era::Shelley.to_era_index()..=era.to_era_index())
        .filter_map(|i| Era::from_era_index(i as u16))
        .map(|era| (era, 0))
        .collect()
}

/// Make the chain of `config` start in the era of its genesis protocol version, in Shelley
/// at the least, as our devnet does. A configuration that has a trigger of its own is left
/// alone, and so is one of a network with a Byron era.
fn start_in_the_genesis_era(dir: &std::path::Path, config: &mut NodeConfig) {
    if !config.hard_fork_triggers().is_empty() {
        return;
    }
    let Some(file) = &config.shelley_genesis_file else {
        return;
    };
    let Ok(genesis) = std::fs::read(dir.join(file)) else {
        return;
    };
    let Ok(genesis) = serde_json::from_slice::<serde_json::Value>(&genesis) else {
        return;
    };
    let Some(major) = genesis["protocolParams"]["protocolVersion"]["major"].as_u64() else {
        return;
    };
    let magic = config
        .network_magic
        .or(genesis["networkMagic"].as_u64())
        .unwrap_or(42);
    if crate::node::epoch::shelley_transition_epoch_for_magic(magic).unwrap_or(0) != 0 {
        return;
    }
    let mut triggers = triggers_up_to(Era::from_protocol_major(major));
    triggers.insert(Era::Shelley, 0);
    set_triggers(config, &triggers);
}

pub(super) fn set_triggers(config: &mut NodeConfig, at: &std::collections::BTreeMap<Era, u64>) {
    let at = |era| at.get(&era).copied();
    config.test_shelley_hard_fork_at_epoch = at(Era::Shelley);
    config.test_allegra_hard_fork_at_epoch = at(Era::Allegra);
    config.test_mary_hard_fork_at_epoch = at(Era::Mary);
    config.test_alonzo_hard_fork_at_epoch = at(Era::Alonzo);
    config.test_babbage_hard_fork_at_epoch = at(Era::Babbage);
    config.test_conway_hard_fork_at_epoch = at(Era::Conway);
    config.test_dijkstra_hard_fork_at_epoch = at(Era::Dijkstra);
}

/// As [`try_build_node_with_config`], passing `--shelley-vrf-key`,
/// `--shelley-kes-key` and `--shelley-operational-certificate` (in that order)
/// when `credentials` is given.
pub(super) fn try_build_node_with_credentials(
    dir: &std::path::Path,
    storage: dugite_storage::StorageConfig,
    mut config: NodeConfig,
    credentials: Option<[std::path::PathBuf; 3]>,
) -> anyhow::Result<Node> {
    start_in_the_genesis_era(dir, &mut config);
    try_build_node_as_configured(dir, storage, config, credentials)
}

/// `Node::new` with exactly this configuration.
pub(super) fn try_build_node_as_configured(
    dir: &std::path::Path,
    storage: dugite_storage::StorageConfig,
    config: NodeConfig,
    credentials: Option<[std::path::PathBuf; 3]>,
) -> anyhow::Result<Node> {
    let [vrf, kes, opcert] = match credentials {
        Some([vrf, kes, opcert]) => [Some(vrf), Some(kes), Some(opcert)],
        None => [None, None, None],
    };
    let mut node = Node::new(NodeArgs {
        config,
        topology: Topology::default(),
        topology_path: dir.join("topology.json"),
        config_path: dir.join("config.json"),
        database_path: dir.join("db"),
        socket_path: dir.join("node.sock"),
        host_addr: "127.0.0.1".into(),
        port: 0,
        config_dir: dir.to_path_buf(),
        shelley_kes_key: kes,
        shelley_vrf_key: vrf,
        shelley_operational_certificate: opcert,
        shelley_bls_key: None,
        _shelley_cold_key: None,
        rpc_config: None,
        metrics_host: "127.0.0.1".to_string(),
        metrics_port: 0,
        require_metrics: false,
        compat_metrics: false,
        liveness_threshold_secs: 0,
        mempool_max_tx: 100,
        mempool_max_bytes: None,
        snapshot_max_retained: 2,
        storage_config: storage,
        consensus_mode: if GENESIS_MODE.get() {
            "genesis"
        } else {
            "praos"
        }
        .into(),
        log_handle: None,
    })?;
    node.volatile_retain_override = VOLATILE_RETAIN.get();
    Ok(node)
}

impl Harness {
    /// A node whose ledger is at protocol version `pv_major`, with the test
    /// pool holding 100% of the `set` snapshot.
    pub(super) async fn new(pv_major: u64) -> Self {
        Self::new_with(pv_major, 40, dugite_storage::StorageConfig::default()).await
    }

    /// As [`Self::new`], with security parameter `k` and a storage config.
    pub(super) async fn new_with(
        pv_major: u64,
        security_param: u64,
        storage: dugite_storage::StorageConfig,
    ) -> Self {
        Self::new_with_genesis_magic(pv_major, security_param, storage, |g| g, 42).await
    }

    /// As [`Self::new_with`], with the Shelley genesis text passed through `edit`
    /// before the node starts (a genesis parameter is in every ledger state a
    /// rollback restores, unlike a value written into the live state).
    pub(super) async fn new_with_genesis(
        pv_major: u64,
        security_param: u64,
        storage: dugite_storage::StorageConfig,
        edit: impl FnOnce(String) -> String,
    ) -> Self {
        Self::new_with_genesis_magic(pv_major, security_param, storage, edit, 42).await
    }

    /// As [`Self::new_with`] on the network `magic` (the era-history tables are
    /// keyed by it).
    pub(super) async fn new_with_magic(
        pv_major: u64,
        security_param: u64,
        storage: dugite_storage::StorageConfig,
        magic: u64,
    ) -> Self {
        Self::new_with_genesis_magic(pv_major, security_param, storage, |g| g, magic).await
    }

    /// As [`Self::new`], on a chain whose first block names `genesis` as its
    /// parent: a Byron chain, configured with its Byron genesis hash.
    pub(super) async fn new_with_byron_genesis(pv_major: u64, genesis: Hash32) -> Self {
        let config = NodeConfig {
            shelley_genesis_file: Some("shelley-genesis.json".into()),
            network_magic: Some(42),
            byron_genesis_hash: Some(genesis.to_hex()),
            ..NodeConfig::default()
        };
        let storage = dugite_storage::StorageConfig::default();
        Self::new_with_config(pv_major, 40, storage, |g| g, |_| config).await
    }

    /// As [`Self::new_with_byron_genesis`], reading `network`'s shipped Byron
    /// genesis file, with or without `ByronGenesisHash` in the configuration.
    pub(super) async fn new_with_byron_genesis_file(
        pv_major: u64,
        network: &str,
        hash: Option<&str>,
    ) -> Self {
        let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../config")
            .join(network)
            .join("byron-genesis.json");
        let (byron, _) = crate::genesis::ByronGenesis::load_with_hash(&file).expect("genesis");
        let config = NodeConfig {
            shelley_genesis_file: Some("shelley-genesis.json".into()),
            network_magic: Some(42),
            byron_genesis_file: Some(file.to_str().expect("a UTF-8 path").into()),
            byron_genesis_hash: hash.map(Into::into),
            ..NodeConfig::default()
        };
        let storage = dugite_storage::StorageConfig::default();
        // The two geneses have to name the same k.
        let k = byron.security_param();
        Self::new_with_config(pv_major, k, storage, |g| g, |_| config).await
    }

    /// Both of the above: genesis `edit` and network `magic`.
    pub(super) async fn new_with_genesis_magic(
        pv_major: u64,
        security_param: u64,
        storage: dugite_storage::StorageConfig,
        edit: impl FnOnce(String) -> String,
        magic: u64,
    ) -> Self {
        let config = NodeConfig {
            shelley_genesis_file: Some("shelley-genesis.json".into()),
            network_magic: Some(magic),
            ..NodeConfig::default()
        };
        Self::new_with_config(pv_major, security_param, storage, edit, |_| config).await
    }

    /// As [`Self::new_with_genesis`], with the node configuration `config`
    /// returns. It is given the node's directory, to write further files the
    /// configuration names, and must name `shelley-genesis.json`.
    pub(super) async fn new_with_config(
        pv_major: u64,
        security_param: u64,
        storage: dugite_storage::StorageConfig,
        edit: impl FnOnce(String) -> String,
        config: impl FnOnce(&std::path::Path) -> NodeConfig,
    ) -> Self {
        install_test_subscriber();
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("shelley-genesis.json"),
            edit(shelley_genesis_json(pv_major, security_param)),
        )
        .expect("write genesis");
        let config = config(dir.path());
        let node = try_build_node_with_config(dir.path(), storage, config)
            .expect("Node::new on a temp database");

        let (creds, vrf_keyhash) = pool_credentials();

        // The pool holds all stake in the `set` snapshot (leader election).
        {
            let mut ls = node.ledger_state.write().await;
            assert_eq!(ls.epochs.protocol_params.protocol_version_major, pv_major);
            let reg = PoolRegistration {
                pool_id: creds.pool_id,
                vrf_keyhash,
                pledge: Lovelace(0),
                cost: Lovelace(0),
                margin_numerator: 0,
                margin_denominator: 1,
                reward_account: vec![0xe0; 29],
                owners: vec![],
                relays: vec![],
                metadata_url: None,
                metadata_hash: None,
                bls_key: None,
            };
            let mut snap = StakeSnapshot::empty(EpochNo(0));
            snap.pool_stake.insert(creds.pool_id, Lovelace(1_000_000));
            // Back that stake with a delegation, as a real snapshot's is: a
            // restarted node rebuilds `pool_stake` from `delegations` and
            // `stake_distribution` (`recompute_snapshot_pool_stakes`), which
            // would otherwise wipe the pool and leave it "unregistered" for
            // the header check of the startup replay.
            let backing = Hash32::from_bytes([0x77; 32]);
            Arc::make_mut(&mut snap.delegations).insert(backing, creds.pool_id);
            Arc::make_mut(&mut snap.stake_distribution).insert(backing, Lovelace(1_000_000));
            snap.pool_params = Arc::new(HashMap::from([(creds.pool_id, reg)]));
            // Also `mark`, which a block of the NEXT epoch is judged by (the
            // pre-rotation distribution, `issuer_view_for_slot`).
            ls.epochs.snapshots.mark = Some(snap.clone());
            ls.epochs.snapshots.set = Some(snap);
        }

        let (tx, rx) = mpsc::channel(16);
        let mut node = node;
        node.fetched_blocks_rx = Some(rx);
        let (peer_tx, peer_rx) = mpsc::channel(16);
        node.peer_failure_tx = Some(peer_tx);
        Harness {
            node,
            creds,
            tx,
            peer_rx,
            dir,
        }
    }

    /// Make the ledger know that protocol version `major` is adopted at the next
    /// epoch boundary: a quorum of genesis delegates voted for it (pre-Conway
    /// PPUP, the way every hard fork up to Conway was enacted).
    pub(super) async fn schedule_hard_fork(&self, major: u64) {
        self.vote_hard_fork(major).await;
        // As if k blocks had followed the voting deadline.
        let mut ls = self.node.ledger_state.write().await;
        ls.blocks_after_voting = Some(ls.security_param as u32);
        assert_eq!(
            ls.era_due_at_next_boundary(),
            Era::from_protocol_major(major)
        );
    }

    /// The votes alone. The era changes once k blocks follow the voting deadline.
    pub(super) async fn vote_hard_fork(&self, major: u64) {
        use dugite_primitives::transaction::ProtocolParamUpdate;
        let mut ls = self.node.ledger_state.write().await;
        let ppu = ProtocolParamUpdate {
            protocol_version_major: Some(major),
            protocol_version_minor: Some(0),
            ..Default::default()
        };
        let epoch = ls.epoch;
        ls.epochs.pending_pp_updates.insert(
            epoch,
            vec![
                (Hash32::from_bytes([1; 32]), ppu.clone()),
                (Hash32::from_bytes([2; 32]), ppu),
            ],
        );
    }

    pub(super) async fn ledger_epoch(&self) -> u64 {
        self.node.ledger_state.read().await.epoch.0
    }

    pub(super) async fn ledger_era(&self) -> Era {
        self.node.ledger_state.read().await.era
    }

    pub(super) async fn ledger_tip_point(&self) -> Point {
        self.node.ledger_state.read().await.tip.point.clone()
    }

    pub(super) async fn chain_db_tip_point(&self) -> Point {
        self.node.chain_db.read().await.get_tip().point
    }

    pub(super) fn header_failures(&self) -> u64 {
        self.node
            .metrics
            .header_validation_failures_total
            .load(Ordering::Relaxed)
    }

    async fn has_block(&self, hash: &Hash32) -> bool {
        self.node.chain_db.read().await.has_block(hash)
    }

    pub(super) async fn is_marked_invalid(&self, hash: &Hash32) -> bool {
        let handle = self.node.chain_sel_handle.as_ref().expect("chain sel");
        let mut cache = handle.invalid_cache.write().await;
        cache.get(hash).is_some()
    }

    /// Forge a block with the REAL forge at `slot`, as `era`, and return its
    /// wire bytes. Returns `None` if the pool is not the slot leader.
    pub(super) async fn forge_at(
        &mut self,
        era: Era,
        pv_major: u64,
        slot: u64,
        block_no: u64,
        prev_hash: Hash32,
    ) -> Vec<u8> {
        self.forge_at_with_txs(era, pv_major, slot, block_no, prev_hash, vec![])
            .await
    }

    /// As [`Harness::forge_at`], with `txs` in the block body (the forge's
    /// block builder, which does not judge them).
    pub(super) async fn forge_at_with_txs(
        &mut self,
        era: Era,
        pv_major: u64,
        slot: u64,
        block_no: u64,
        prev_hash: Hash32,
        txs: Vec<dugite_primitives::transaction::Transaction>,
    ) -> Vec<u8> {
        let nonce = self
            .node
            .ledger_state
            .read()
            .await
            .epoch_nonce_for_slot(slot);
        let cfg = BlockProducerConfig {
            protocol_version: ProtocolVersion {
                major: pv_major,
                minor: 0,
            },
            era,
            slots_per_kes_period: SLOTS_PER_KES_PERIOD,
            max_kes_evolutions: 62,
            ..BlockProducerConfig::default()
        };
        let (_, cbor) = forge_block(
            &self.creds,
            &cfg,
            SlotNo(slot),
            wire_block_no(block_no),
            prev_hash,
            &nonce,
            txs,
        )
        .expect("forge");
        cbor
    }

    pub(super) fn decode(
        &self,
        cbor: &[u8],
    ) -> Result<Block, dugite_serialization::SerializationError> {
        dugite_serialization::decode_block_with_byron_epoch_length(
            cbor,
            self.node.byron_epoch_length,
        )
    }

    /// `validate_peer_header_full` as a STRICT node runs it. The harness engine
    /// is non-strict, which tolerates a failed leader proof or signature, so a
    /// slot chosen with it may be one the pool did not lead; a block that is
    /// going to be stored and replayed must be chosen with this.
    pub(super) async fn validate_strict(
        &mut self,
        block: &Block,
    ) -> Result<(), dugite_consensus::ConsensusError> {
        let was_strict = self.node.consensus.strict_verification();
        self.node.consensus.set_strict_verification(true);
        let checked = self.node.validate_peer_header_full(block).await;
        self.node.consensus.set_strict_verification(was_strict);
        checked
    }

    /// First slot at or after `from` where the pool is elected AND the honest
    /// block passes the node's full header validation, except the block-number
    /// continuity check against the ledger tip: the block may extend another
    /// parent (a competing fork), and delivery runs that check anyway. Returns
    /// the honest bytes (era `era`).
    pub(super) async fn honest_leader_block(
        &mut self,
        era: Era,
        pv_major: u64,
        from: u64,
        to: u64,
        block_no: u64,
        prev_hash: Hash32,
    ) -> (u64, Vec<u8>) {
        let mut last_err = String::new();
        // The first slot a NON-strict engine accepts, kept as the answer when no
        // slot passes a strict one (a fork whose parent the ledger is not on).
        let mut lenient: Option<(u64, Vec<u8>)> = None;
        for slot in from..to {
            let cbor = self
                .forge_at(era, pv_major, slot, block_no, prev_hash)
                .await;
            let block = self.decode(&cbor).expect("honest block decodes");
            assert_eq!(block.era, era);
            // A non-strict engine tolerates a failed leader proof or signature,
            // so every slot would pass it. Prefer a slot a STRICT node accepts:
            // the startup replay and the gap bridge judge stored blocks that
            // way.
            let was_strict = self.node.consensus.strict_verification();
            self.node.skip_block_no_check_for_test = true;
            self.node.consensus.set_strict_verification(true);
            let strict = self.node.validate_peer_header_full(&block).await;
            self.node.consensus.set_strict_verification(false);
            let loose = self.node.validate_peer_header_full(&block).await;
            self.node.consensus.set_strict_verification(was_strict);
            self.node.skip_block_no_check_for_test = false;
            match (strict, loose) {
                (Ok(()), _) => return (slot, cbor),
                (Err(_), Ok(())) => {
                    lenient.get_or_insert((slot, cbor));
                }
                (Err(e), Err(_)) => last_err = e.to_string(),
            }
        }
        if let Some(found) = lenient {
            return found;
        }
        panic!("pool was never elected in slots {from}..{to}; last error: {last_err}");
    }

    /// Push `cbor` through the real channel and apply it exactly as the run
    /// loop does.
    pub(super) async fn deliver(&mut self, cbor: &[u8]) -> Block {
        self.deliver_from("127.0.0.1:3001".parse().unwrap(), cbor)
            .await
    }

    /// As [`Self::deliver`], served by `peer`.
    pub(super) async fn deliver_from(&mut self, peer: std::net::SocketAddr, cbor: &[u8]) -> Block {
        let block = self.decode(cbor).expect("block decodes");
        let fetched = FetchedBlock {
            peer,
            connection: super::peer_connection::ConnectionNumber::NONE,
            block: block.clone(),
            tip_slot: block.slot().0,
            tip_hash: *block.hash().as_bytes(),
            tip_block_number: block.block_number().0,
            on_its_way: Default::default(),
        };
        let fetched = super::forge_task::ToApply::Fetched(fetched);
        self.tx.send(fetched).await.expect("channel open");
        let received = self
            .node
            .fetched_blocks_rx
            .as_mut()
            .expect("rx")
            .recv()
            .await
            .expect("block on channel")
            .fetched();
        self.node.apply_fetched_block(received).await;
        block
    }

    /// Apply the first (genesis) block, which fixes the ledger era, and return
    /// `(slot, hash)` of the new tip.
    pub(super) async fn bootstrap(&mut self, era: Era, pv_major: u64) -> (u64, Hash32) {
        let (slot, cbor) = self
            .honest_leader_block(era, pv_major, 1, 200, 1, Hash32::ZERO)
            .await;
        let block = self.deliver(&cbor).await;
        assert_eq!(self.ledger_era().await, era, "genesis block fixes the era");
        assert_eq!(
            self.ledger_tip_point().await,
            Point::Specific(SlotNo(slot), *block.hash()),
            "the bootstrap block must apply"
        );
        (slot, *block.hash())
    }
}

/// Re-wrap forged Conway bytes `[7, body]` under another era tag.
pub(super) fn retag(cbor: &[u8], new_tag: u8) -> Vec<u8> {
    assert_eq!(&cbor[..2], &[0x82, 0x07], "forged Conway block: [7, body]");
    let mut out = cbor.to_vec();
    out[1] = new_tag;
    out
}

/// The Dijkstra block that has the fields of a forged Conway block without transactions. Its
/// KES signature is that of the Conway header: no check of an era tag gets as far.
fn as_dijkstra(cbor: &[u8]) -> Vec<u8> {
    use dugite_serialization::{encode_block, encode_dijkstra_block_body};
    let mut block = dugite_serialization::decode_block(cbor).expect("forged block");
    assert!(block.transactions.is_empty());
    let body = encode_dijkstra_block_body(&[], &Default::default());
    block.header.body_hash = blake2b_256(&body);
    block.header.body_size = body.len() as u64;
    block.era = Era::Dijkstra;
    let signature = block.header.kes_signature.clone();
    encode_block(&block, &signature)
}

/// Hand-built Byron epoch boundary block `[0, [header, body, extra]]` that
/// extends `prev_hash`. An EBB has no signature, no VRF and no KES: nothing but
/// its wrapper says it is not an ordinary block.
pub(super) fn byron_ebb(prev_hash: &Hash32, epoch: u64, block_no: u64) -> Vec<u8> {
    let mut e = minicbor::Encoder::new(Vec::new());
    e.array(2).unwrap().u8(0).unwrap(); // [0, ebb]
    e.array(3).unwrap();
    // header = [magic, prev_hash, body_proof, [epoch, [difficulty]], extra]
    e.array(5).unwrap();
    e.u32(42).unwrap();
    e.bytes(prev_hash.as_bytes()).unwrap();
    e.bytes(&[0u8; 32]).unwrap();
    e.array(2).unwrap().u64(epoch).unwrap();
    e.array(1).unwrap().u64(block_no).unwrap();
    e.array(1).unwrap().map(0).unwrap();
    e.array(0).unwrap(); // body: stakeholder ids
    e.array(1).unwrap().map(0).unwrap(); // extra
    e.into_writer()
}

/// Everything a rejected, wrongly tagged block must leave behind, and what it
/// must NOT: the copy shares the honest block's hash, so that hash may be
/// neither blacklisted nor left in the ChainDB.
async fn assert_rejected(
    h: &mut Harness,
    bad: &Block,
    era_before: Era,
    parent: (u64, Hash32),
    failures_before: u64,
) {
    let parent_point = Point::Specific(SlotNo(parent.0), parent.1);
    assert_eq!(h.ledger_era().await, era_before, "ledger era must not move");
    assert_eq!(
        h.ledger_tip_point().await,
        parent_point,
        "ledger tip is the parent"
    );
    assert_eq!(
        h.chain_db_tip_point().await,
        parent_point,
        "ChainDB tip is the parent"
    );
    assert!(
        !h.is_marked_invalid(bad.hash()).await,
        "the hash must NOT be blacklisted: the era tag is not part of it"
    );
    assert!(
        !h.has_block(bad.hash()).await,
        "the re-tagged bytes must not stay in the ChainDB under that hash"
    );
    assert_eq!(
        h.header_failures(),
        failures_before + 1,
        "header-validation failure counted exactly once"
    );
    let (_peer, kind) = h.peer_rx.try_recv().expect("the serving peer is reported");
    assert_eq!(
        kind,
        PeerFailureKind::ProtocolFault(super::peer_connection::ConnectionNumber::NONE)
    );
    assert!(h.peer_rx.try_recv().is_err(), "reported exactly once");
}

/// The chain must go on after a rejected block: an honest block at the same
/// height arrives and the ledger ends on it.
async fn assert_honest_block_applies(
    h: &mut Harness,
    era: Era,
    pv: u64,
    parent: (u64, Hash32),
    after_slot: u64,
) {
    let (slot, cbor) = h
        .honest_leader_block(era, pv, after_slot + 1, after_slot + 200, 2, parent.1)
        .await;
    let honest = h.deliver(&cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(slot), *honest.hash()),
        "an honest block after a rejected one must apply"
    );
    assert_eq!(h.ledger_era().await, era);
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
}

/// Core of every re-tagged case.
async fn retagged_case(honest_era: Era, pv: u64, new_tag: u8) {
    let mut h = Harness::new(pv).await;
    let parent = h.bootstrap(honest_era, pv).await;

    // A leader block at the next height, signed by the real pool.
    let (slot, honest_cbor) = h
        .honest_leader_block(honest_era, pv, parent.0 + 1, parent.0 + 200, 2, parent.1)
        .await;
    // Control: the untagged bytes pass full header validation, so the era tag
    // is the ONLY thing wrong with the re-tagged copy.
    let honest_block = h.decode(&honest_cbor).unwrap();
    h.node
        .validate_peer_header_full(&honest_block)
        .await
        .expect("control: honest bytes validate");

    let bad_cbor = if new_tag == 8 {
        // The bytes under the other tag are no block at all.
        assert!(h.decode(&retag(&honest_cbor, 8)).is_err());
        as_dijkstra(&honest_cbor)
    } else {
        retag(&honest_cbor, new_tag)
    };
    let bad_block = h.decode(&bad_cbor).expect("re-tagged bytes decode by tag");
    assert_ne!(
        bad_block.era, honest_era,
        "the tag must change the decoded era"
    );
    let err = h
        .node
        .validate_peer_header_full(&bad_block)
        .await
        .expect_err("a wrongly tagged block must fail header validation");
    assert!(err.to_string().contains("era tag check"), "{err}");
    assert_eq!(bad_block.header.slot, SlotNo(slot));

    let failures = h.header_failures();
    let bad = h.deliver(&bad_cbor).await;
    assert_rejected(&mut h, &bad, honest_era, parent, failures).await;

    // The re-tagged copy arrived FIRST. The honest copy has the SAME hash, up to
    // Conway, and must still apply.
    assert_eq!(bad.hash() == honest_block.hash(), new_tag != 8);
    let honest = h.deliver(&honest_cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(slot), *honest.hash()),
        "the honest copy with the same hash must apply after the re-tagged one"
    );
    assert_eq!(h.ledger_era().await, honest_era);
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
}

/// A Babbage tag on a Conway-era block at PV10 (the reported case).
#[tokio::test(flavor = "multi_thread")]
async fn babbage_tag_in_conway_is_rejected() {
    retagged_case(Era::Conway, 10, 6).await;
}

/// A Dijkstra tag at PV10: an early upgrade mid-epoch.
#[tokio::test(flavor = "multi_thread")]
async fn dijkstra_tag_at_pv10_is_rejected() {
    retagged_case(Era::Conway, 10, 8).await;
}

/// A peer-supplied Byron EBB extending the tip, on a Conway ledger. This is the
/// case that needs no stake: an EBB carries no VRF, KES or signature.
#[tokio::test(flavor = "multi_thread")]
async fn byron_ebb_extending_the_tip_is_rejected_on_a_conway_ledger() {
    let mut h = Harness::new(10).await;
    let parent = h.bootstrap(Era::Conway, 10).await;

    let ebb_cbor = byron_ebb(&parent.1, 1, 2);
    let ebb = h.decode(&ebb_cbor).expect("EBB decodes");
    assert_eq!(ebb.era, Era::Byron);
    assert_eq!(*ebb.prev_hash(), parent.1);

    let failures = h.header_failures();
    let bad = h.deliver(&ebb_cbor).await;
    assert_rejected(&mut h, &bad, Era::Conway, parent, failures).await;
    assert_honest_block_applies(&mut h, Era::Conway, 10, parent, parent.0).await;
}

/// FINDING (reported in the PR): on main, a peer-supplied `[0, ebb]` block IS
/// admitted by chain selection and the ChainDB as the selected tip. Nothing
/// before the ledger looks at the tag, so only the era check stands between
/// that block and the ledger.
#[tokio::test(flavor = "multi_thread")]
async fn byron_ebb_is_admitted_by_chain_selection_as_the_tip() {
    let mut h = Harness::new(10).await;
    let parent = h.bootstrap(Era::Conway, 10).await;

    let ebb_cbor = byron_ebb(&parent.1, 1, 2);
    let ebb = h.decode(&ebb_cbor).unwrap();
    let handle = h.node.chain_sel_handle.clone().expect("chain sel");
    let verdict = handle
        .submit_block_with_view(
            *ebb.hash(),
            ebb.slot(),
            ebb.block_number(),
            *ebb.prev_hash(),
            ebb_cbor,
            dugite_consensus::SelectView::of_block(&ebb),
        )
        .await;
    assert!(
        matches!(
            verdict,
            Some(dugite_storage::AddBlockResult::AddedAsTip { .. })
        ),
        "chain selection admits the peer EBB as the tip: {verdict:?}"
    );
    assert_eq!(
        h.chain_db_tip_point().await,
        Point::Specific(ebb.slot(), *ebb.hash()),
        "the ChainDB selected tip is now the EBB"
    );
}

/// A legitimate era boundary must still pass: a Babbage ledger that KNOWS a
/// hard fork to PV9 is due (a quorum of genesis delegates voted for it), then the
/// first block of the next epoch tagged Conway (PV9 header, the +1 the HFC
/// allows).
#[tokio::test(flavor = "multi_thread")]
async fn legitimate_era_boundary_block_is_accepted() {
    let mut h = Harness::new(8).await;
    let parent = h.bootstrap(Era::Babbage, 8).await;
    assert!(parent.0 < EPOCH_LENGTH, "bootstrap block is in epoch 0");
    h.schedule_hard_fork(9).await;

    // First Conway block of epoch 1.
    let (slot, cbor) = h
        .honest_leader_block(
            Era::Conway,
            9,
            EPOCH_LENGTH,
            EPOCH_LENGTH + 100,
            2,
            parent.1,
        )
        .await;
    let before = h.header_failures();
    let block = h.deliver(&cbor).await;
    assert_eq!(block.era, Era::Conway);
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(slot), *block.hash()),
        "the era-boundary block must apply"
    );
    assert_eq!(h.ledger_era().await, Era::Conway);
    assert_eq!(h.header_failures(), before, "no header failure");
    assert!(!h.is_marked_invalid(block.hash()).await);
}

/// The same Babbage ledger with NO hard fork due: a Conway-tagged first block of
/// the next epoch is not a boundary fork. (The old rule accepted it: any
/// upgrade on the first block of an epoch.)
#[tokio::test(flavor = "multi_thread")]
async fn conway_tag_on_the_first_block_of_an_epoch_with_no_fork_due_is_rejected() {
    let mut h = Harness::new(8).await;
    let parent = h.bootstrap(Era::Babbage, 8).await;
    // Same VRF input as the honest Babbage block at that slot.
    let (slot, _) = h
        .honest_leader_block(
            Era::Babbage,
            8,
            EPOCH_LENGTH,
            EPOCH_LENGTH + 100,
            2,
            parent.1,
        )
        .await;
    let cbor = h.forge_at(Era::Conway, 9, slot, 2, parent.1).await;
    let failures = h.header_failures();
    let bad = h.deliver(&cbor).await;
    assert_rejected(&mut h, &bad, Era::Babbage, parent, failures).await;
    assert_honest_block_applies(&mut h, Era::Babbage, 8, parent, slot).await;
}

/// THE PROBE. On a PV10 Conway ledger the first block of epoch 1 comes as a Dijkstra
/// block. No hard fork is due, so it must be rejected; the
/// honest one must then apply, and so must the next block. (The old
/// rule accepted it, the ledger became Dijkstra at PV10, and the next honest
/// block was rejected as an "era downgrade": a stake-free permanent wedge.)
#[tokio::test(flavor = "multi_thread")]
async fn retagged_first_block_of_an_epoch_with_no_fork_due_is_rejected_and_the_chain_goes_on() {
    let mut h = Harness::new(10).await;
    let parent = h.bootstrap(Era::Conway, 10).await;
    let (slot, honest_cbor) = h
        .honest_leader_block(
            Era::Conway,
            10,
            EPOCH_LENGTH,
            EPOCH_LENGTH + 100,
            2,
            parent.1,
        )
        .await;
    let honest_block = h.decode(&honest_cbor).unwrap();
    assert_eq!(
        h.node.ledger_state.read().await.era_due_at_next_boundary(),
        Era::Conway,
        "no hard fork is due"
    );
    let bad_cbor = as_dijkstra(&honest_cbor);
    let failures = h.header_failures();
    let bad = h.deliver(&bad_cbor).await;
    assert_eq!(bad.era, Era::Dijkstra);
    assert_rejected(&mut h, &bad, Era::Conway, parent, failures).await;

    let honest = h.deliver(&honest_cbor).await;
    assert_eq!(honest.hash(), honest_block.hash());
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(slot), *honest.hash()),
        "the honest first block of the epoch applies"
    );
    assert_eq!(h.ledger_era().await, Era::Conway);

    // And the chain keeps going.
    let (slot3, cbor3) = h
        .honest_leader_block(Era::Conway, 10, slot + 1, slot + 100, 3, *honest.hash())
        .await;
    let next = h.deliver(&cbor3).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(slot3), *next.hash()),
        "the next honest block applies"
    );
    assert_eq!(h.ledger_era().await, Era::Conway);
}

/// The other half of the same wedge: a hard fork IS due and the first block of
/// the epoch is tagged with the OLD era. Accepting it would leave the ledger in
/// the old era under the new protocol version and reject every honest block
/// after it.
#[tokio::test(flavor = "multi_thread")]
async fn old_era_tag_on_the_first_block_after_a_due_fork_is_rejected() {
    let mut h = Harness::new(8).await;
    let parent = h.bootstrap(Era::Babbage, 8).await;
    h.schedule_hard_fork(9).await;
    // Elected slot, found with the honest Conway block of the due fork.
    let (slot, _) = h
        .honest_leader_block(
            Era::Conway,
            9,
            EPOCH_LENGTH,
            EPOCH_LENGTH + 100,
            2,
            parent.1,
        )
        .await;
    let cbor = h.forge_at(Era::Babbage, 8, slot, 2, parent.1).await;
    let failures = h.header_failures();
    let bad = h.deliver(&cbor).await;
    assert_rejected(&mut h, &bad, Era::Babbage, parent, failures).await;

    // The honest Conway block of the due fork then applies.
    let (cslot, ccbor) = h
        .honest_leader_block(
            Era::Conway,
            9,
            EPOCH_LENGTH,
            EPOCH_LENGTH + 100,
            2,
            parent.1,
        )
        .await;
    let ok = h.deliver(&ccbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(cslot), *ok.hash())
    );
    assert_eq!(h.ledger_era().await, Era::Conway);
}

/// A `TestConwayHardForkAtEpoch` trigger makes the fork due at that epoch with
/// no protocol-version change (cardano-node `TriggerHardForkAtEpoch`).
#[tokio::test(flavor = "multi_thread")]
async fn a_trigger_hard_fork_at_epoch_makes_the_fork_due_without_a_pv_change() {
    let mut h = Harness::new(8).await;
    let parent = h.bootstrap(Era::Babbage, 8).await;
    h.node
        .ledger_state
        .write()
        .await
        .set_hard_fork_triggers([(Era::Conway, 1)].into_iter().collect());
    let (slot, cbor) = h
        .honest_leader_block(
            Era::Conway,
            8,
            EPOCH_LENGTH,
            EPOCH_LENGTH + 100,
            2,
            parent.1,
        )
        .await;
    let block = h.deliver(&cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(slot), *block.hash())
    );
    assert_eq!(h.ledger_era().await, Era::Conway);
}

/// The ledger's own check (`apply_block`) with the node's checks bypassed: the
/// wrong-era block is stored, fails ledger apply, and is discarded WITHOUT
/// blacklisting its hash, the peer is reported, and the bytes are gone from the
/// volatile WAL too: reopening the volatile directory does not bring them back
/// under the honest hash.
#[tokio::test(flavor = "multi_thread")]
async fn ledger_site_rejection_is_discarded_durably_and_not_blacklisted() {
    let mut h = Harness::new(10).await;
    let parent = h.bootstrap(Era::Conway, 10).await;
    let (slot, honest_cbor) = h
        .honest_leader_block(Era::Conway, 10, parent.0 + 1, parent.0 + 100, 2, parent.1)
        .await;
    let bad_cbor = retag(&honest_cbor, 6);
    h.node.skip_era_checks_for_test = true;
    let failures = h.header_failures();
    let bad = h.deliver(&bad_cbor).await;
    h.node.skip_era_checks_for_test = false;

    // It really went through the store and the ledger (not the node checks).
    assert_rejected(&mut h, &bad, Era::Conway, parent, failures).await;

    // Durable: a fresh open of the volatile directory (WAL replay) must not
    // contain the re-tagged bytes.
    let volatile = h.dir.path().join("db").join("volatile");
    let reopened =
        dugite_storage::VolatileDB::open(&volatile, dugite_storage::Durability::NoImmutableStore)
            .expect("reopen volatile");
    assert!(
        !reopened.has_block(bad.hash()),
        "the re-tagged bytes must not come back from the WAL"
    );
    assert!(
        reopened.has_block(&parent.1),
        "the control: surviving blocks are still in the WAL"
    );
    drop(reopened);

    let honest = h.deliver(&honest_cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(slot), *honest.hash())
    );
}

/// The same Conway tag on the SAME ledger but inside epoch 0 is an early
/// upgrade, not a boundary: rejected.
#[tokio::test(flavor = "multi_thread")]
async fn conway_tag_mid_epoch_on_a_babbage_ledger_is_rejected() {
    let mut h = Harness::new(8).await;
    let parent = h.bootstrap(Era::Babbage, 8).await;

    // Elected slot, found with the honest Babbage block; the Conway block at
    // the same slot has the same VRF input, so the pool is elected there too.
    let (slot, _) = h
        .honest_leader_block(Era::Babbage, 8, parent.0 + 1, EPOCH_LENGTH - 1, 2, parent.1)
        .await;
    let cbor = h.forge_at(Era::Conway, 9, slot, 2, parent.1).await;
    let bad_block = h.decode(&cbor).unwrap();
    assert_eq!(bad_block.era, Era::Conway);
    let err = h
        .node
        .validate_peer_header_full(&bad_block)
        .await
        .expect_err("a mid-epoch era upgrade must fail header validation");
    assert!(err.to_string().contains("era tag check"), "{err}");

    let failures = h.header_failures();
    let bad = h.deliver(&cbor).await;
    assert_rejected(&mut h, &bad, Era::Babbage, parent, failures).await;
    assert_honest_block_applies(&mut h, Era::Babbage, 8, parent, slot).await;
}

/// A re-tagged copy from one peer, then the honest block from another: the honest
/// one is adopted, and chain selection judges it by its own era.
#[tokio::test(flavor = "multi_thread")]
async fn the_honest_block_after_a_retagged_copy_is_adopted_with_its_own_era() {
    let mut h = Harness::new(10).await;
    let parent = h.bootstrap(Era::Conway, 10).await;
    let (slot, honest_cbor) = h
        .honest_leader_block(Era::Conway, 10, parent.0 + 1, parent.0 + 100, 2, parent.1)
        .await;
    let bad = h.deliver_from(addr(1), &retag(&honest_cbor, 6)).await;
    assert_eq!(bad.era, Era::Babbage);
    assert!(
        !h.has_block(bad.hash()).await,
        "the re-tagged copy is not stored"
    );

    let honest = h.deliver_from(addr(2), &honest_cbor).await;
    assert_eq!(honest.hash(), bad.hash());
    let expected = Point::Specific(SlotNo(slot), *honest.hash());
    assert_eq!(h.chain_db_tip_point().await, expected);
    assert_eq!(h.ledger_tip_point().await, expected);
    let view = h
        .node
        .chain_db
        .write()
        .await
        .volatile_view(honest.hash())
        .expect("a view");
    assert_eq!(view, dugite_consensus::SelectView::of_block(&honest));
    assert_ne!(view, dugite_consensus::SelectView::of_block(&bad));
}

/// The re-tagged copy is stored first because it does not extend the ledger tip
/// yet (the pre-storage check cannot decide), and is rejected later, when a
/// fork through it is replayed. The stored copy must then be removed and its
/// hash left usable, so the honest copy still applies.
#[tokio::test(flavor = "multi_thread")]
async fn retagged_copy_stored_out_of_order_is_removed_when_its_fork_is_replayed() {
    let mut h = Harness::new(10).await;
    let a = h.bootstrap(Era::Conway, 10).await;

    // Chain A -> X (applied): the ledger tip is X.
    let (x_slot, x_cbor) = h
        .honest_leader_block(Era::Conway, 10, a.0 + 1, a.0 + 100, 2, a.1)
        .await;
    let x = h.deliver(&x_cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(x_slot), *x.hash())
    );

    // A competing branch A -> B -> E, with B delivered RE-TAGGED.
    let (b_slot, b_cbor) = h
        .honest_leader_block(Era::Conway, 10, x_slot + 1, x_slot + 100, 2, a.1)
        .await;
    let b = h.decode(&b_cbor).unwrap();
    let (_, e_cbor) = h
        .honest_leader_block(Era::Conway, 10, b_slot + 1, b_slot + 100, 3, *b.hash())
        .await;
    let failures = h.header_failures();
    let b_bad = h.deliver(&retag(&b_cbor, 6)).await;
    assert_eq!(b_bad.hash(), b.hash());
    // Whether the fork A -> B' is replayed on arrival of B' (it wins the equal
    // height tiebreak) or on arrival of E, the replay is where it is rejected.
    h.deliver(&e_cbor).await;

    assert_eq!(h.ledger_era().await, Era::Conway);
    assert!(
        !h.is_marked_invalid(b.hash()).await,
        "the hash must NOT be blacklisted"
    );
    assert!(
        !h.has_block(b.hash()).await,
        "the re-tagged copy must be removed from the ChainDB"
    );
    assert_eq!(h.header_failures(), failures + 1);
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);

    // The honest copy of B (same hash) is accepted, and the chain moves on
    // through it.
    h.deliver(&b_cbor).await;
    assert!(h.has_block(b.hash()).await);
    assert!(!h.is_marked_invalid(b.hash()).await);
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
}

/// An empty epoch puts the next block two epochs ahead of the ledger tip (here:
/// within the forecast horizon, epoch 2 of a 100-slot epoch). A re-tag DOWNGRADE
/// across the gap (Conway to Babbage) is rejected and the honest copy applies.
#[tokio::test(flavor = "multi_thread")]
async fn retag_downgrade_two_epochs_ahead_is_rejected() {
    let mut h = Harness::new(10).await;
    let parent = h.bootstrap(Era::Conway, 10).await;
    let (slot, honest_cbor) = h
        .honest_leader_block(Era::Conway, 10, 2 * EPOCH_LENGTH, 240, 2, parent.1)
        .await;
    assert!(slot >= 2 * EPOCH_LENGTH, "two epochs past the ledger tip");
    let failures = h.header_failures();
    let bad = h.deliver(&retag(&honest_cbor, 6)).await;
    assert_rejected(&mut h, &bad, Era::Conway, parent, failures).await;
    let honest = h.deliver(&honest_cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(slot), *honest.hash())
    );
    assert_eq!(h.ledger_era().await, Era::Conway);
}

fn addr(port: u16) -> std::net::SocketAddr {
    format!("127.0.0.1:{port}").parse().unwrap()
}

/// The recorded server is the one that served THOSE bytes: the same hash with
/// other bytes is another entry, and an existing entry is never overwritten.
#[test]
fn stored_block_peers_key_on_the_bytes_and_never_overwrite() {
    let mut m = StoredBlockPeers::new(8);
    let h = Hash32::from_bytes([7; 32]);
    m.record(&h, b"honest bytes", addr(1));
    m.record(&h, b"re-tagged bytes", addr(2));
    // A later delivery of the same bytes does not take the entry over.
    m.record(&h, b"honest bytes", addr(3));
    assert_eq!(m.take(&h, b"re-tagged bytes"), Some(addr(2).into()));
    assert_eq!(m.take(&h, b"honest bytes"), Some(addr(1).into()));
    assert_eq!(m.take(&h, b"honest bytes"), None, "taken once");
    assert_eq!(m.take(&h, b"never stored"), None);
}

/// Eviction is least-recently-used: a flood evicts the oldest entries, never
/// everything, and an entry that is looked at again survives.
#[test]
fn stored_block_peers_evict_least_recently_used_not_everything() {
    let mut m = StoredBlockPeers::new(4);
    let h = |i: u8| Hash32::from_bytes([i; 32]);
    for i in 0..4u8 {
        m.record(&h(i), b"b", addr(1000 + i as u16));
    }
    // Re-recording block 0 marks it recently used (no overwrite).
    m.record(&h(0), b"b", addr(9));
    // A flood of 3 new entries evicts the three least recently used (1, 2, 3).
    for i in 10..13u8 {
        m.record(&h(i), b"b", addr(2000 + i as u16));
    }
    assert_eq!(m.len(), 4, "bounded, not cleared");
    assert_eq!(
        m.take(&h(0), b"b"),
        Some(addr(1000).into()),
        "touched entry survives"
    );
    assert_eq!(m.take(&h(1), b"b"), None);
    assert_eq!(
        m.take(&h(12), b"b"),
        Some(addr(2012).into()),
        "newest survive"
    );
}

/// Node path: the honest copy is served by P1 and applies; the re-tagged copy of
/// the same hash comes from P3. P3 is the peer that is faulted, and the map holds
/// only the honest bytes' server (the re-tagged copy was never stored).
#[tokio::test(flavor = "multi_thread")]
async fn the_peer_that_served_the_rejected_bytes_is_the_one_faulted() {
    let mut h = Harness::new(10).await;
    let a = h.bootstrap(Era::Conway, 10).await;
    let (_, honest_cbor) = h
        .honest_leader_block(Era::Conway, 10, a.0 + 1, a.0 + 100, 2, a.1)
        .await;
    let honest = h.decode(&honest_cbor).unwrap();
    h.deliver_from(addr(3001), &honest_cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(honest.slot(), *honest.hash())
    );

    // The same hash, re-tagged, from another peer.
    h.deliver_from(addr(3003), &retag(&honest_cbor, 6)).await;
    let (peer, kind) = h.peer_rx.try_recv().expect("a peer is reported");
    assert_eq!(peer, addr(3003), "the server of the rejected bytes");
    assert_eq!(
        kind,
        PeerFailureKind::ProtocolFault(super::peer_connection::ConnectionNumber::NONE)
    );
    assert!(h.peer_rx.try_recv().is_err());

    let mut peers = h.node.stored_block_peers.lock();
    assert_eq!(peers.len(), 2, "bootstrap block + the honest copy only");
    assert_eq!(
        peers.take(honest.hash(), &honest_cbor),
        Some(addr(3001).into()),
        "the honest copy keeps its server"
    );
    assert_eq!(
        peers.take(honest.hash(), &retag(&honest_cbor, 6)),
        None,
        "the re-tagged bytes were never stored"
    );
}

/// The forecast-horizon gate reads the ledger-tip watch. A node starts with no
/// subscriber on it: the chainsync tasks subscribe only once peers connect. A
/// tip published before then (the start-up seed, the post-replay publish) must
/// still be what the first subscriber reads, or the gate measures every header
/// against the restored snapshot's tip, and a start more than a stability
/// window behind the ChainDB tip parks every peer for good.
#[tokio::test(flavor = "multi_thread")]
async fn a_tip_published_before_any_peer_subscribes_reaches_the_forecast_gate() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("shelley-genesis.json"),
        shelley_genesis_json(10, 40),
    )
    .expect("write genesis");
    let mut node = build_node(dir.path(), dugite_storage::StorageConfig::default());
    assert_eq!(
        node.ledger_tip_slot_tx.receiver_count(),
        0,
        "a freshly built node holds no receiver on the tip watch"
    );
    // `Node::new` creates the watch holding the restored snapshot's tip and drops
    // its receiver. Reproduce that with the wedged restart's snapshot tip, far
    // more than a stability window behind the ChainDB tip below.
    let snapshot_tip_slot = 56_497_980;
    node.ledger_tip_slot_tx = tokio::sync::watch::channel(Some(SlotNo(snapshot_tip_slot))).0;
    assert_eq!(node.ledger_tip_slot_tx.receiver_count(), 0);

    // The post-replay publish, as `run` makes it before any peer is connected.
    let tip_slot = 62_840_306;
    let mut ls = node.ledger_state.read().await.clone();
    ls.tip = dugite_primitives::block::Tip {
        point: Point::Specific(SlotNo(tip_slot), Hash32::from_bytes([7; 32])),
        block_number: BlockNo(2_597_555),
    };
    // A header is judged by the views of the ledger's epoch and the next.
    ls.epoch = EpochNo(ls.epoch_of_slot(tip_slot));
    node.publish_ledger_view(&ls);

    // The first chainsync task subscribes afterwards and runs the gate on the
    // next header, 22 slots on.
    let rx = node.ledger_tip_slot_tx.subscribe();
    let mut peer = super::header_shadow::PeerShadow::new(
        node.header_shadow.clone(),
        &node.consensus,
        "127.0.0.1:3001".parse().unwrap(),
    );
    peer.anchor(&ls.tip.point);
    let standing = peer.standing(SlotNo(tip_slot + 22)).map(|s| s.era.is_ok());
    assert_eq!(
        standing,
        Ok(true),
        "a header just past the published tip is in range at once"
    );
    assert_eq!(
        *rx.borrow(),
        Some(SlotNo(tip_slot)),
        "the published tip is kept"
    );

    // The other start-up seeds take the same path.
    node.set_ledger_tip_watch(Some(SlotNo(tip_slot + 1_000)));
    assert_eq!(
        *node.ledger_tip_slot_tx.subscribe().borrow(),
        Some(SlotNo(tip_slot + 1_000))
    );
}

// ─── Issuer view at an epoch boundary ────────────────────────────────────────
//
// A header in epoch N+1, validated against a ledger still in epoch N, reads the
// issuer's pool distribution from the PRE-rotation `mark` (Haskell TICKF:
// `pd' = ssStakeMarkPoolDistr`, Conway `Rules/Tickf.hs` L48/L62-63). A header in
// epoch N reads `set` (`nesPd`). The stake and the VRF key hash come from the
// same snapshot, and a pool absent from it is `VRFKeyUnknown`
// (`Protocol/Praos.hs` L584-587): no fallback to live registration.
//
// Every block here is chosen by construction to be ELECTED at the pool's stake
// (see `elected_block`), so these tests keep their meaning once the
// leader-value check is fatal: the only thing that can refuse or accept them is
// the issuer view under test.

/// Stake that makes the harness pool hold ~all stake.
const BIG_STAKE: u64 = 1_000_000_000_000;
/// The other pool in every snapshot holds this much.
const OTHER_STAKE: u64 = 1_000_000;

/// The key the harness pool is NOT registered with in the other snapshot.
fn stale_vrf_keyhash() -> Hash32 {
    Hash32::from_bytes([0xAB; 32])
}

/// Registration of the harness pool with `vrf_keyhash`.
fn registration(h: &Harness, vrf_keyhash: Hash32) -> PoolRegistration {
    PoolRegistration {
        pool_id: h.creds.pool_id,
        vrf_keyhash,
        pledge: Lovelace(0),
        cost: Lovelace(0),
        margin_numerator: 0,
        margin_denominator: 1,
        reward_account: vec![0xe0; 29],
        owners: vec![],
        relays: vec![],
        metadata_url: None,
        metadata_hash: None,
        bls_key: None,
    }
}

/// A snapshot with a second pool holding [`OTHER_STAKE`] and, when `entry` is
/// `Some((key, stake))`, the harness pool registered with `key` holding
/// `stake`. `None` is a snapshot that does not contain the harness pool.
fn issuer_snapshot(h: &Harness, epoch: u64, entry: Option<(Hash32, u64)>) -> StakeSnapshot {
    let mut snap = StakeSnapshot::empty(EpochNo(epoch));
    let other = blake2b_224(b"another pool");
    snap.pool_stake.insert(other, Lovelace(OTHER_STAKE));
    let mut params = HashMap::from([(
        other,
        PoolRegistration {
            pool_id: other,
            ..registration(h, Hash32::from_bytes([0xCD; 32]))
        },
    )]);
    if let Some((key, stake)) = entry {
        snap.pool_stake.insert(h.creds.pool_id, Lovelace(stake));
        params.insert(h.creds.pool_id, registration(h, key));
    }
    snap.pool_params = Arc::new(params);
    snap
}

/// What a test wants in `set` / `mark`: no snapshot at all (`None`), a snapshot
/// without the harness pool (`Some(None)`), or one holding it under a key at
/// [`BIG_STAKE`] (`Some(Some(key))`).
type SnapSpec = Option<Option<Hash32>>;

fn build_snapshot(h: &Harness, spec: SnapSpec) -> Option<StakeSnapshot> {
    spec.map(|entry| issuer_snapshot(h, 0, entry.map(|key| (key, BIG_STAKE))))
}

/// Bootstrap a Conway ledger into epoch 0, then install `set` and `mark` and
/// switch the consensus engine to strict verification (as after replay).
/// `live_key` registers the pool in the live `certs.pool_params` only.
async fn boundary_harness(
    set: SnapSpec,
    mark: SnapSpec,
    live_key: Option<Hash32>,
) -> (Harness, (u64, Hash32)) {
    let mut h = Harness::new(10).await;
    let parent = h.bootstrap(Era::Conway, 10).await;
    assert!(parent.0 < EPOCH_LENGTH, "bootstrap block is in epoch 0");
    let set = build_snapshot(&h, set);
    let mark = build_snapshot(&h, mark);
    let live = live_key.map(|k| registration(&h, k));
    {
        let mut ls = h.node.ledger_state.write().await;
        ls.epochs.snapshots.set = set;
        ls.epochs.snapshots.mark = mark;
        if let Some(reg) = live {
            ls.certs.pool_params = Arc::new(HashMap::from([(reg.pool_id, reg)]));
        }
    }
    h.node.consensus.set_strict_verification(true);
    (h, parent)
}

/// Does `block`'s leader VRF value clear the threshold at `stake` of
/// `stake + OTHER_STAKE`? Computed with the exact-rational routine the
/// validator uses, from the block's own VRF output.
fn elected_at(h: &Harness, block: &Block, stake: u64) -> bool {
    let (f_num, f_den) = h.node.consensus.active_slot_coeff_rational;
    dugite_crypto::vrf::check_leader_value_full_rational(
        &dugite_consensus::slot_leader::vrf_leader_value(&block.header.vrf_result.output),
        stake,
        (stake + OTHER_STAKE).into(),
        f_num,
        f_den,
    )
}

/// The honestly forged block (real VRF/KES) at the first slot in `from..to`
/// that is elected at `elected` stake and, when `not_elected` is given, NOT
/// elected at that stake.
async fn elected_block(
    h: &mut Harness,
    parent: (u64, Hash32),
    from: u64,
    to: u64,
    elected: u64,
    not_elected: Option<u64>,
) -> Vec<u8> {
    for slot in from..to {
        let cbor = h.forge_at(Era::Conway, 10, slot, 2, parent.1).await;
        let block = h.decode(&cbor).expect("decodes");
        if elected_at(h, &block, elected) && not_elected.is_none_or(|s| !elected_at(h, &block, s)) {
            return cbor;
        }
    }
    panic!("no slot in {from}..{to} is elected at {elected} (and not at {not_elected:?})");
}

/// A block elected at [`BIG_STAKE`], in epoch N+1 (the ledger is in epoch N).
async fn first_block_of_next_epoch(h: &mut Harness, parent: (u64, Hash32)) -> Vec<u8> {
    elected_block(h, parent, EPOCH_LENGTH, 2 * EPOCH_LENGTH, BIG_STAKE, None).await
}

/// Deliver a block that must be refused: counted, blacklisted, ledger unmoved.
async fn deliver_expecting_refusal(h: &mut Harness, cbor: &[u8], parent: (u64, Hash32)) {
    let failures = h.header_failures();
    let bad = h.deliver(cbor).await;
    assert_eq!(h.header_failures(), failures + 1, "one header failure");
    assert!(
        h.is_marked_invalid(bad.hash()).await,
        "a block that fails header validation is blacklisted"
    );
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(parent.0), parent.1),
        "the refused block must not move the ledger"
    );
}

/// Deliver a block that must be applied.
async fn deliver_expecting_apply(h: &mut Harness, cbor: &[u8]) -> Block {
    let failures = h.header_failures();
    let block = h.deliver(cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(block.slot(), *block.hash()),
        "the block must apply"
    );
    assert_eq!(h.header_failures(), failures, "no header failure");
    block
}

/// The pool's VRF key is rotated: `set` still holds the old key, `mark` the new
/// one. The first block of N+1 is signed with the new key and must be accepted,
/// because Haskell judges it against `mark`.
#[tokio::test(flavor = "multi_thread")]
async fn first_block_of_next_epoch_is_judged_against_the_mark_vrf_key() {
    let (_, real) = pool_credentials();
    let (mut h, parent) = boundary_harness(
        Some(Some(stale_vrf_keyhash())),
        Some(Some(real)),
        Some(stale_vrf_keyhash()),
    )
    .await;
    let cbor = first_block_of_next_epoch(&mut h, parent).await;
    let block = h.decode(&cbor).expect("decodes");
    assert!(block.slot().0 >= EPOCH_LENGTH);
    h.node
        .validate_peer_header_full(&block)
        .await
        .expect("the new key is registered in `mark`, which is the view for epoch N+1");
    deliver_expecting_apply(&mut h, &cbor).await;
}

/// The converse: `set` holds the key the block is signed with, `mark` an older
/// or different one. Haskell reads `mark` for this header, so it is refused.
#[tokio::test(flavor = "multi_thread")]
async fn first_block_of_next_epoch_with_a_key_only_the_set_snapshot_has_is_refused() {
    let (_, real) = pool_credentials();
    let (mut h, parent) = boundary_harness(
        Some(Some(real)),
        Some(Some(stale_vrf_keyhash())),
        Some(real),
    )
    .await;
    let cbor = first_block_of_next_epoch(&mut h, parent).await;
    let block = h.decode(&cbor).expect("decodes");
    let err = h
        .node
        .validate_peer_header_full(&block)
        .await
        .expect_err("`mark` registers a different key for the pool");
    assert!(
        matches!(err, dugite_consensus::ConsensusError::VrfKeyMismatch),
        "{err:?}"
    );
    deliver_expecting_refusal(&mut h, &cbor, parent).await;
}

/// A block in the ledger's OWN epoch still reads `set`; `mark` is ignored.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_in_the_ledgers_own_epoch_is_judged_against_the_set_vrf_key() {
    let (_, real) = pool_credentials();
    let (mut h, parent) =
        boundary_harness(Some(Some(real)), Some(Some(stale_vrf_keyhash())), None).await;
    let cbor = elected_block(&mut h, parent, parent.0 + 1, EPOCH_LENGTH, BIG_STAKE, None).await;
    let block = h.decode(&cbor).expect("decodes");
    assert!(block.slot().0 < EPOCH_LENGTH);
    h.node
        .validate_peer_header_full(&block)
        .await
        .expect("same epoch: `set` registers the signing key");
    deliver_expecting_apply(&mut h, &cbor).await;
}

/// A pool that `mark` does not contain is `VRFKeyUnknown`, even though `set` and
/// the live registration both hold it: the live-registration fallback is gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_pool_missing_from_mark_is_refused_even_if_set_and_live_registration_have_it() {
    let (_, real) = pool_credentials();
    let (mut h, parent) = boundary_harness(Some(Some(real)), Some(None), Some(real)).await;
    let cbor = first_block_of_next_epoch(&mut h, parent).await;
    let block = h.decode(&cbor).expect("decodes");
    let err = h
        .node
        .validate_peer_header_full(&block)
        .await
        .expect_err("the pool is not in the distribution for epoch N+1");
    assert!(
        matches!(
            err,
            dugite_consensus::ConsensusError::UnregisteredPool { .. }
        ),
        "{err:?}"
    );
    deliver_expecting_refusal(&mut h, &cbor, parent).await;
}

// ─── Conway-from-genesis devnet: `set` cleared, `mark` pre-filled ────────────
//
// A devnet that boots in Conway keeps the genesis distribution in `mark` and
// clears `set` (Haskell: `nesPd` is the genesis distribution, built by
// `resetStakeDistribution`, `Transition.hs` L600-608, and
// `seedInitialStakeSnapshots`, consensus `Cardano/Node.hs` L403-411). Until the
// first SNAP rotation populates `set`, a block in epoch 0 is judged against that
// genesis distribution, not against live stake and not refused as unregistered.

/// Two pools in the genesis distribution (the harness pool and another), `set`
/// cleared, NOTHING live: the block is judged against the `mark` pre-fill.
#[tokio::test(flavor = "multi_thread")]
async fn a_two_pool_devnet_genesis_judges_epoch_zero_blocks_against_the_mark_prefill() {
    let (_, real) = pool_credentials();
    let (mut h, parent) = boundary_harness(None, Some(Some(real)), None).await;
    {
        let ls = h.node.ledger_state.read().await;
        assert!(ls.epochs.snapshots.set.is_none());
        let mark = ls.epochs.snapshots.mark.as_ref().expect("pre-fill");
        assert_eq!(
            mark.pool_stake.len(),
            2,
            "two pools in the genesis distribution"
        );
        assert!(
            ls.certs.pool_params.is_empty(),
            "nothing live to fall back on"
        );
    }
    let cbor = elected_block(&mut h, parent, parent.0 + 1, EPOCH_LENGTH, BIG_STAKE, None).await;
    let block = h.decode(&cbor).expect("decodes");
    assert!(
        block.slot().0 < EPOCH_LENGTH,
        "a block in the ledger's own epoch"
    );
    h.node
        .validate_peer_header_full(&block)
        .await
        .expect("the pre-fill registers this pool and its key");
    deliver_expecting_apply(&mut h, &cbor).await;
}

/// The same devnet: a pool the genesis distribution does not hold is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_pool_outside_the_devnet_genesis_distribution_is_refused() {
    let (_, real) = pool_credentials();
    let (mut h, parent) = boundary_harness(None, Some(None), Some(real)).await;
    let cbor = elected_block(&mut h, parent, parent.0 + 1, EPOCH_LENGTH, BIG_STAKE, None).await;
    let block = h.decode(&cbor).expect("decodes");
    let err = h
        .node
        .validate_peer_header_full(&block)
        .await
        .expect_err("registered live, but not in the genesis distribution");
    assert!(
        matches!(
            err,
            dugite_consensus::ConsensusError::UnregisteredPool { .. }
        ),
        "{err:?}"
    );
    deliver_expecting_refusal(&mut h, &cbor, parent).await;
}

// ─── The leader-value check is fatal ─────────────────────────────────────────
//
// Haskell `doValidateVRFSignature` ends in
//   checkLeaderNatValue vrfLeaderVal sigma f ?! VRFLeaderValueTooBig ...
// (`Protocol/Praos.hs` L599-600, release-ouroboros-consensus-5.4.0.1), with no
// warm-up exemption. These tests use real VRF/KES blocks from the real forge,
// chosen so the SAME block is elected at one stake and not at the other.

/// Stake that makes the harness pool hold ~none of it (a millionth).
const TINY_STAKE: u64 = 1;

/// Ledger in epoch 0 with a bootstrap block, strict, `set` and `mark` giving the
/// harness pool `set_stake` and `mark_stake` (real VRF key in both).
async fn stake_harness(set_stake: u64, mark_stake: u64) -> (Harness, (u64, Hash32)) {
    let (_, real) = pool_credentials();
    let mut h = Harness::new(10).await;
    let parent = h.bootstrap(Era::Conway, 10).await;
    assert!(parent.0 < EPOCH_LENGTH, "bootstrap block is in epoch 0");
    let set = issuer_snapshot(&h, 0, Some((real, set_stake)));
    let mark = issuer_snapshot(&h, 0, Some((real, mark_stake)));
    {
        let mut ls = h.node.ledger_state.write().await;
        ls.epochs.snapshots.set = Some(set);
        ls.epochs.snapshots.mark = Some(mark);
    }
    h.node.consensus.set_strict_verification(true);
    (h, parent)
}

fn is_leader_value_refusal(e: &dugite_consensus::ConsensusError) -> bool {
    matches!(e, dugite_consensus::ConsensusError::InvalidBlock(m)
        if m.contains("leader eligibility"))
}

/// A leader value over the threshold is refused through the real apply path.
#[tokio::test(flavor = "multi_thread")]
async fn a_leader_value_over_the_threshold_is_refused() {
    let (mut h, parent) = stake_harness(TINY_STAKE, TINY_STAKE).await;
    // Elected at BIG_STAKE, not at TINY_STAKE: only the stake in `set`
    // separates refusal from acceptance (the test below).
    let cbor = elected_block(
        &mut h,
        parent,
        parent.0 + 1,
        EPOCH_LENGTH,
        BIG_STAKE,
        Some(TINY_STAKE),
    )
    .await;
    let block = h.decode(&cbor).expect("decodes");
    let err = h
        .node
        .validate_peer_header_full(&block)
        .await
        .expect_err("the pool holds a millionth of the stake");
    assert!(is_leader_value_refusal(&err), "{err:?}");
    deliver_expecting_refusal(&mut h, &cbor, parent).await;
}

/// A leader value under the threshold is accepted and applied.
#[tokio::test(flavor = "multi_thread")]
async fn a_leader_value_under_the_threshold_is_accepted() {
    let (mut h, parent) = stake_harness(BIG_STAKE, BIG_STAKE).await;
    let cbor = elected_block(
        &mut h,
        parent,
        parent.0 + 1,
        EPOCH_LENGTH,
        BIG_STAKE,
        Some(TINY_STAKE),
    )
    .await;
    deliver_expecting_apply(&mut h, &cbor).await;
}

/// The first block of N+1 is judged against `mark`: elected under `mark` and not
/// under `set` is accepted.
#[tokio::test(flavor = "multi_thread")]
async fn first_block_of_next_epoch_elected_under_mark_but_not_set_is_accepted() {
    let (mut h, parent) = stake_harness(TINY_STAKE, BIG_STAKE).await;
    let cbor = elected_block(
        &mut h,
        parent,
        EPOCH_LENGTH,
        2 * EPOCH_LENGTH,
        BIG_STAKE,
        Some(TINY_STAKE),
    )
    .await;
    let block = deliver_expecting_apply(&mut h, &cbor).await;
    assert!(block.slot().0 >= EPOCH_LENGTH);
}

/// The opposite: elected under `set` and not under `mark` is refused, with the
/// leader-eligibility error, a header failure, and a blacklist entry.
#[tokio::test(flavor = "multi_thread")]
async fn first_block_of_next_epoch_elected_under_set_but_not_mark_is_refused() {
    let (mut h, parent) = stake_harness(BIG_STAKE, TINY_STAKE).await;
    let cbor = elected_block(
        &mut h,
        parent,
        EPOCH_LENGTH,
        2 * EPOCH_LENGTH,
        BIG_STAKE,
        Some(TINY_STAKE),
    )
    .await;
    let block = h.decode(&cbor).expect("decodes");
    let err = h
        .node
        .validate_peer_header_full(&block)
        .await
        .expect_err("`mark` gives the pool a millionth of the stake");
    assert!(is_leader_value_refusal(&err), "{err:?}");
    deliver_expecting_refusal(&mut h, &cbor, parent).await;
}

/// A Praos header of the next epoch is checked without the extra entropy the ledger holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_conway_header_is_accepted_whatever_extra_entropy_the_ledger_holds() {
    let mut h = Harness::new(10).await;
    let candidate = {
        let mut ledger = h.node.ledger_state.write().await;
        ledger.consensus.extra_entropy =
            dugite_primitives::nonce::Nonce::Hash(Hash32::from_bytes([0xe7; 32]));
        assert_eq!(ledger.consensus.last_epoch_block_nonce, Hash32::ZERO);
        ledger.consensus.candidate_nonce
    };
    let (slot, cbor) = h
        .honest_leader_block(
            Era::Conway,
            10,
            EPOCH_LENGTH,
            2 * EPOCH_LENGTH,
            1,
            Hash32::ZERO,
        )
        .await;
    // What it was forged with is the candidate nonce alone ...
    let ledger = h.node.ledger_state.read().await;
    assert_eq!(ledger.epoch_nonce_for_slot(slot), candidate);
    drop(ledger);
    // ... and header validation expects the same.
    let block = h.decode(&cbor).expect("decodes");
    h.node.skip_block_no_check_for_test = true;
    h.validate_strict(&block).await.expect("a valid header");
}

// ─── The same rule for a header that a ChainSync session brings ──────────────
//
// `validateHeader` runs on the ticked chain-dependent state of the header's slot
// (ouroboros-consensus 5.5.0.0 `MiniProtocol/ChainSync/Client.hs` `checkValid`,
// L1914-1932), whose ledger view across the epoch boundary is the pool distribution of
// the NEXT epoch: `mark` here. The tests above hold that for a block; these hold it for
// the header check of a session, which reads the snapshots on a path of its own
// (`dugite_ledger::state::header_state`).

/// The verdict of the header check on `cbor`'s header, the first that a peer sends after
/// `parent`, by the ledger as it is now.
async fn verdict_of_the_header_check(
    h: &Harness,
    parent: (u64, Hash32),
    cbor: &[u8],
) -> super::header_shadow::Verdict {
    {
        let ls = h.node.ledger_state.read().await;
        // The snapshots were changed in place.
        h.node.header_shadow.publish_recomputed(&ls);
    }
    let at = Point::Specific(SlotNo(parent.0), parent.1);
    let mut peer = super::header_shadow_tests::session(h, &at);
    let header = super::vrf_output_tests::conway_wire_header(cbor);
    let arrived = super::wire_header::WireHeader::read(&header, 0).expect("a header");
    let never = tokio_util::sync::CancellationToken::new();
    peer.roll_forward(&arrived, &never, std::future::pending())
        .await
        .expect("the check ends")
}

/// A peer's first header of the next epoch, from a pool that `mark` has and `set` has
/// not, passes; from a pool that `set` has and `mark` has not, it is refused as from an
/// unknown pool.
#[tokio::test(flavor = "multi_thread")]
async fn a_peers_first_header_of_the_next_epoch_is_from_a_pool_of_mark() {
    use super::header_shadow::Verdict;
    let (_, real) = pool_credentials();

    let (mut h, parent) = boundary_harness(Some(None), Some(Some(real)), None).await;
    let cbor = first_block_of_next_epoch(&mut h, parent).await;
    assert!(h.decode(&cbor).expect("decodes").slot().0 >= EPOCH_LENGTH);
    let found = verdict_of_the_header_check(&h, parent, &cbor).await;
    assert!(matches!(found, Verdict::Passed), "in mark only: {found:?}");

    let (mut h, parent) = boundary_harness(Some(Some(real)), Some(None), Some(real)).await;
    let cbor = first_block_of_next_epoch(&mut h, parent).await;
    let found = verdict_of_the_header_check(&h, parent, &cbor).await;
    assert!(
        matches!(
            &found,
            Verdict::Refused(refusal) if matches!(
                refusal.error,
                dugite_consensus::ConsensusError::UnregisteredPool { .. }
            )
        ),
        "in set only: {found:?}"
    );
    let line = "dugite_chainsync_headers_refused_total{reason=\"unknown_pool\"} 1\n";
    assert!(h.node.metrics.to_prometheus().contains(line), "{line}");
}

/// And its leader threshold is that of the stake in `mark`: a header elected by the
/// stake of `mark` and not by that of `set` passes, and the same header is refused for
/// its leader value when the stakes are the other way round.
#[tokio::test(flavor = "multi_thread")]
async fn a_peers_first_header_of_the_next_epoch_is_elected_by_the_stake_of_mark() {
    use super::header_shadow::Verdict;
    for (set, mark, passes) in [
        (TINY_STAKE, BIG_STAKE, true),
        (BIG_STAKE, TINY_STAKE, false),
    ] {
        let (mut h, parent) = stake_harness(set, mark).await;
        let cbor = elected_block(
            &mut h,
            parent,
            EPOCH_LENGTH,
            2 * EPOCH_LENGTH,
            BIG_STAKE,
            Some(TINY_STAKE),
        )
        .await;
        let found = verdict_of_the_header_check(&h, parent, &cbor).await;
        match &found {
            Verdict::Passed if passes => {}
            Verdict::Refused(refusal) if !passes => {
                assert!(is_leader_value_refusal(&refusal.error), "{found:?}");
                let line = "dugite_chainsync_headers_refused_total{reason=\"leader\"} 1\n";
                assert!(h.node.metrics.to_prometheus().contains(line), "{line}");
            }
            _ => panic!("set {set}, mark {mark}: {found:?}"),
        }
    }
}
