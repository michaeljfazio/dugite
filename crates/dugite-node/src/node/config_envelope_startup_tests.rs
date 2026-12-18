//! A node starts from the cardano-node 11.2 `cardano-config` enveloped network
//! configs exactly as from dugite's flat ones, and refuses to start without the
//! genesis that gives it a network identity.
//!
//! Each test goes through the startup path `run_node` takes: `NodeConfig::load`
//! on the file, `NodeConfig::validate` against its directory, then `Node::new`,
//! which loads the genesis files and builds the initial ledger. What is asserted
//! is read off the `Node` that results.
//!
//! The enveloped configs are the published ones, unedited
//! (`tests/fixtures/cardano-config-v2/README.md`). Before #1120 dugite read such a
//! file "successfully" with every field at its default: no genesis files, so the
//! node started as a mainnet node on built-in parameters, whatever network the
//! file described.

use super::era_tag_tests::try_build_node_with_config;
use super::Node;
use crate::config::NodeConfig;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

/// dugite's pre-envelope flat network config for `network`: the files
/// `config/<network>/config.json` held before they became cardano-node 11.2.4's
/// enveloped ones. The flat dialect is still read (cardano-node 11.2.x reads it
/// too), so these keep it covered.
fn flat_fixture(network: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/flat-config")
        .join(format!("{network}.config.json"))
}

fn fixture_dir(network: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/cardano-config-v2")
        .join(network)
}

/// Stage `config_file` (copied unedited) in a fresh directory together with
/// dugite's own `config/<network>/` genesis files, under the names the loaded
/// configuration gives them, and the checkpoints file beside the config.
/// Returns the directory, the config path and the loaded configuration.
fn stage(network: &str, config_file: &Path) -> (tempfile::TempDir, PathBuf, NodeConfig) {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join(config_file.file_name().unwrap());
    std::fs::copy(config_file, &config_path).expect("copy config");
    let config = NodeConfig::load(&config_path).expect("the published config loads");

    let genesis_dir = repo_root().join("config").join(network);
    for (era, name) in [
        ("byron", &config.byron_genesis_file),
        ("shelley", &config.shelley_genesis_file),
        ("alonzo", &config.alonzo_genesis_file),
        ("conway", &config.conway_genesis_file),
    ] {
        if let Some(name) = name {
            let target = dir.path().join(name);
            if !target.exists() {
                std::fs::copy(genesis_dir.join(format!("{era}-genesis.json")), &target)
                    .expect("copy genesis");
            }
        }
    }
    if let Some(ref cp) = config.checkpoints_file {
        let target = dir.path().join(cp);
        if !target.exists() {
            let source = config_file.parent().unwrap().join(cp);
            std::fs::copy(source, &target).expect("copy checkpoints");
        }
    }
    (dir, config_path, config)
}

/// What a started node says about its network.
#[derive(Debug, PartialEq)]
struct Identity {
    network_magic: u64,
    byron_epoch_length: u64,
    shelley_genesis_hash: Option<String>,
    checkpoints: usize,
}

/// Load, validate and start a node on `config_file`, as `run_node` does.
fn start(network: &str, config_file: &Path) -> Identity {
    let (dir, config_path, config) = stage(network, config_file);
    let config_dir = config_path.parent().unwrap().to_path_buf();
    config
        .validate(&config_dir)
        .expect("the published config validates");
    let node =
        try_build_node_with_config(dir.path(), dugite_storage::StorageConfig::default(), config)
            .unwrap_or_else(|e| panic!("Node::new on the {network} config: {e:#}"));
    Identity {
        network_magic: node.network_magic,
        byron_epoch_length: node.byron_epoch_length,
        shelley_genesis_hash: node.expected_shelley_genesis_hash.map(|h| h.to_hex()),
        checkpoints: node.consensus.checkpoints.len(),
    }
}

/// The magic, Byron epoch length (`10 * k`) and Shelley genesis hash each
/// network's genesis gives.
fn expected(network: &str) -> (u64, u64, &'static str) {
    match network {
        "mainnet" => (
            764824073,
            21600,
            "1a3be38bcbb7911969283716ad7aa550250226b76a61fc51cc9a9a35d9276d81",
        ),
        "preprod" => (
            1,
            21600,
            "162d29c4e1cf6b8a84f2d692e67a3ac6bc7851bc3e6e4afe64d15778bed8bd86",
        ),
        "preview" => (
            2,
            4320,
            "363498d1024f84bb39d3fa9593ce391483cb40d479b87233f868d6e57c3a400d",
        ),
        other => panic!("no expectation for {other}"),
    }
}

fn assert_identity(network: &str, got: &Identity) {
    let (magic, epoch_length, shelley_hash) = expected(network);
    assert_eq!(
        got.network_magic, magic,
        "{network}: the node's network magic comes from the config's genesis: {got:?}"
    );
    assert_eq!(
        got.byron_epoch_length, epoch_length,
        "{network}: the Byron genesis was loaded: {got:?}"
    );
    assert_eq!(
        got.shelley_genesis_hash.as_deref(),
        Some(shelley_hash),
        "{network}: the Shelley genesis was loaded: {got:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_11_2_mainnet_envelope_starts_a_mainnet_node() {
    let got = start(
        "mainnet",
        &fixture_dir("mainnet").join("mainnet-config.json"),
    );
    assert_identity("mainnet", &got);
    assert!(
        got.checkpoints > 0,
        "the envelope's CheckpointsFile is loaded, relative to the config: {got:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_11_2_preprod_envelope_starts_a_preprod_node() {
    let got = start("preprod", &fixture_dir("preprod").join("config.json"));
    assert_identity("preprod", &got);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_11_2_preview_envelope_starts_a_preview_node() {
    let got = start("preview", &fixture_dir("preview").join("config.json"));
    assert_identity("preview", &got);
    assert!(
        got.checkpoints > 0,
        "the envelope's CheckpointsFile is loaded, relative to the config: {got:?}"
    );
}

/// dugite's flat configs still start a node on the same network as the
/// published envelopes do.
#[tokio::test(flavor = "multi_thread")]
async fn the_flat_configs_start_the_same_networks() {
    for network in ["mainnet", "preprod", "preview"] {
        let flat = start(network, &flat_fixture(network));
        assert_identity(network, &flat);
    }
}

/// The configs dugite ships (`config/<network>/config.json`, cardano-node
/// 11.2.4's enveloped ones) start a node on the network they are named for.
#[tokio::test(flavor = "multi_thread")]
async fn the_shipped_configs_start_the_same_networks() {
    for network in ["mainnet", "preprod", "preview"] {
        let shipped = start(
            network,
            &repo_root().join("config").join(network).join("config.json"),
        );
        assert_identity(network, &shipped);
    }
}

/// The enveloped and flat configs agree on everything the envelope gives that
/// both read: the genesis files' hashes and the Byron network-magic rule.
#[test]
fn envelope_and_flat_configs_pin_the_same_geneses() {
    for (network, envelope) in [
        (
            "mainnet",
            fixture_dir("mainnet").join("mainnet-config.json"),
        ),
        ("preprod", fixture_dir("preprod").join("config.json")),
        ("preview", fixture_dir("preview").join("config.json")),
    ] {
        let e = NodeConfig::load(&envelope).expect("envelope loads");
        let f = NodeConfig::load(&flat_fixture(network)).expect("flat config loads");
        let hashes = |c: &NodeConfig| {
            [
                c.byron_genesis_hash.clone(),
                c.shelley_genesis_hash.clone(),
                c.alonzo_genesis_hash.clone(),
                c.conway_genesis_hash.clone(),
            ]
        };
        assert_eq!(hashes(&e), hashes(&f), "{network}");
        assert!(hashes(&e).iter().all(Option::is_some), "{network}");
        // An envelope takes its network magic from the genesis alone.
        assert_eq!(e.network_magic, None, "{network}");
    }
}

// ── A configured genesis that does not load stops `Node::new` ─────────────────
//
// cardano-node reads and decodes every era genesis before it starts
// (cardano-config 2.2.3.0 `File.hs` L326-343), so one it cannot read stops it.
// `Node::new` already refused a Shelley genesis it could not load, but caught
// Byron, Alonzo and Conway load errors, logged a warning and carried on without
// that genesis.

fn startup_error_with(file: &str, set: impl FnOnce(&mut NodeConfig)) -> String {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join(file), b"{ not json").expect("write");
    let mut config = NodeConfig::default();
    set(&mut config);
    match try_build_node_with_config(dir.path(), dugite_storage::StorageConfig::default(), config) {
        Ok(_) => panic!("Node::new started on a {file} it cannot load"),
        Err(e) => format!("{e:#}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_a_byron_genesis_it_cannot_load() {
    let e = startup_error_with("byron.json", |c| {
        c.byron_genesis_file = Some("byron.json".into())
    });
    assert!(e.contains("failed to load the Byron genesis"), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_an_alonzo_genesis_it_cannot_load() {
    let e = startup_error_with("alonzo.json", |c| {
        c.alonzo_genesis_file = Some("alonzo.json".into())
    });
    assert!(e.contains("failed to load the Alonzo genesis"), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_a_conway_genesis_it_cannot_load() {
    let e = startup_error_with("conway.json", |c| {
        c.conway_genesis_file = Some("conway.json".into())
    });
    assert!(e.contains("failed to load the Conway genesis"), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_a_dijkstra_genesis_it_cannot_load() {
    // cardano-config 2.2.3.0 `File.hs` L422-428 `readExperimentalGenesisOrThrow`;
    // flat form: cardano-node 11.2.3 `Protocol/Cardano.hs` L137-143.
    let e = startup_error_with("dijkstra.json", |c| {
        c.experimental_hard_forks_enabled = true;
        c.dijkstra_genesis_file = Some("dijkstra.json".into());
    });
    assert!(e.contains("failed to load the Dijkstra genesis"), "{e}");
}

// ── The Dijkstra genesis, on the shipped preview config ───────────────────────
//
// The flat preview config (`tests/fixtures/flat-config/preview.config.json`)
// sets `ExperimentalHardForksEnabled: true` and names no Dijkstra genesis. It
// must keep starting (covered by `the_flat_configs_start_the_same_networks`);
// the tests below add a `DijkstraGenesisFile` to it.

const DIJKSTRA_GENESIS: &str = r#"{
    "maxRefScriptSizePerBlock": 1048576,
    "maxRefScriptSizePerTx": 204800,
    "refScriptCostStride": 25600,
    "refScriptCostMultiplier": 1.2
}"#;

/// Start a node on the preview flat config with a `DijkstraGenesisFile`
/// holding `dijkstra`, and `ExperimentalHardForksEnabled` set to `experimental`.
fn start_preview_with_dijkstra(dijkstra: &str, experimental: bool) -> anyhow::Result<Node> {
    let (dir, config_path, mut config) = stage("preview", &flat_fixture("preview"));
    assert!(
        config.experimental_hard_forks_enabled,
        "the flat preview config sets ExperimentalHardForksEnabled"
    );
    std::fs::write(dir.path().join("dijkstra-genesis.json"), dijkstra).expect("write");
    config.dijkstra_genesis_file = Some("dijkstra-genesis.json".into());
    config.experimental_hard_forks_enabled = experimental;
    config
        .validate(config_path.parent().unwrap())
        .expect("the config validates");
    let node =
        try_build_node_with_config(dir.path(), dugite_storage::StorageConfig::default(), config);
    drop(dir);
    node
}

#[tokio::test(flavor = "multi_thread")]
async fn the_preview_config_starts_with_a_dijkstra_genesis_that_loads() {
    let node = start_preview_with_dijkstra(DIJKSTRA_GENESIS, true)
        .unwrap_or_else(|e| panic!("preview with a valid Dijkstra genesis: {e:#}"));
    assert_eq!(node.network_magic, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_preview_config_refuses_a_dijkstra_genesis_that_does_not_decode() {
    let Err(e) = start_preview_with_dijkstra(r#"{ "maxRefScriptSizePerBlock": "#, true) else {
        panic!("Node::new started on a Dijkstra genesis it cannot decode");
    };
    let e = format!("{e:#}");
    assert!(e.contains("failed to load the Dijkstra genesis"), "{e}");
}

/// With `ExperimentalHardForksEnabled` off cardano-node does not open a named
/// Dijkstra genesis (cardano-config `File.hs` L349-359; cardano-node `POM.hs`
/// L361), so a broken one does not stop it.
#[tokio::test(flavor = "multi_thread")]
async fn a_dijkstra_genesis_is_not_read_with_experimental_hard_forks_off() {
    let node = start_preview_with_dijkstra("{ not json", false)
        .unwrap_or_else(|e| panic!("the Dijkstra genesis was read with the flag off: {e:#}"));
    assert_eq!(node.network_magic, 2);
}

// ── StartAsNonProducingNode ───────────────────────────────────────────────────
//
// cardano-config 2.2.3.0 `File/Protocol.hs` L156-162: "true suppresses block
// production even with credentials present"; cardano-node 11.2.3 `Run.hs`
// L262-266 starts with `DisabledBlockForging`. dugite used to ignore the key, so
// a standby producer given credentials forged.
//
// What is asserted is `Node::block_producer`, the one field both forge gates
// read: the forge ticker in the run loop (`if has_block_producer`, where
// `has_block_producer = self.block_producer.is_some()`) and
// `try_forge_block_at`, which returns at once without credentials.

/// CBOR byte string holding `data` (all lengths here are under 65536).
fn cbor_bytes(data: &[u8]) -> Vec<u8> {
    let mut out = match data.len() {
        n @ 0..=23 => vec![0x40 | n as u8],
        n @ 24..=255 => vec![0x58, n as u8],
        n => {
            let n = n as u16;
            vec![0x59, (n >> 8) as u8, n as u8]
        }
    };
    out.extend_from_slice(data);
    out
}

fn text_envelope(dir: &Path, name: &str, type_: &str, cbor: &[u8]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(
        &path,
        format!(
            r#"{{"type":"{type_}","description":"","cborHex":"{}"}}"#,
            hex::encode(cbor)
        ),
    )
    .expect("write key file");
    path
}

/// VRF signing key, KES signing key and operational certificate files, in the
/// order `try_build_node_with_credentials` takes them.
fn credential_files(dir: &Path) -> [PathBuf; 3] {
    let vrf = text_envelope(
        dir,
        "vrf.skey",
        "VrfSigningKey_PraosVRF",
        &cbor_bytes(&[7u8; 32]),
    );
    let (kes_sk, kes_pk) = dugite_crypto::kes::kes_keygen(&[0xAB; 32]).expect("kes keygen");
    let kes = text_envelope(
        dir,
        "kes.skey",
        "KesSigningKey_ed25519_kes_2^6",
        &cbor_bytes(&kes_sk),
    );
    let cold_vk = dugite_crypto::keys::PaymentSigningKey::generate()
        .verification_key()
        .to_bytes();
    // [[kes_vkey, sequence 0, kes period 0, sigma], cold_vkey]
    let mut opcert = vec![0x82, 0x84];
    opcert.extend(cbor_bytes(&kes_pk[..32]));
    opcert.extend([0x00, 0x00]);
    opcert.extend(cbor_bytes(&[0u8; 64]));
    opcert.extend(cbor_bytes(&cold_vk));
    let opcert = text_envelope(dir, "opcert.cert", "NodeOperationalCertificate", &opcert);
    [vrf, kes, opcert]
}

/// Start a node with block-producer credentials on `config_file` after setting
/// `StartAsNonProducingNode` to `non_producing` in the file itself, under
/// `section` (`None` for the flat form, `Some("Protocol")` in an envelope).
/// Returns whether the started node will forge.
fn forges(network: &str, config_file: &Path, section: Option<&str>, non_producing: bool) -> bool {
    let staging = tempfile::tempdir().expect("tempdir");
    let mut doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(config_file).unwrap()).unwrap();
    let target = match section {
        None => &mut doc,
        Some(s) => &mut doc["Configuration"][s],
    };
    target["StartAsNonProducingNode"] = serde_json::Value::Bool(non_producing);
    let edited = staging.path().join(config_file.file_name().unwrap());
    std::fs::write(&edited, serde_json::to_vec(&doc).unwrap()).unwrap();
    // Checkpoints are looked up beside the original file.
    if let Some(cp) = NodeConfig::load(&edited).unwrap().checkpoints_file {
        std::fs::copy(
            config_file.parent().unwrap().join(&cp),
            staging.path().join(&cp),
        )
        .unwrap();
    }

    let (dir, config_path, config) = stage(network, &edited);
    config
        .validate(config_path.parent().unwrap())
        .expect("the config validates");
    let credentials = credential_files(dir.path());
    let node = super::era_tag_tests::try_build_node_with_credentials(
        dir.path(),
        dugite_storage::StorageConfig::default(),
        config,
        Some(credentials),
    )
    .unwrap_or_else(|e| panic!("Node::new with credentials on {network}: {e:#}"));
    // The peer-sharing default still sees a node holding credentials, as
    // cardano-node's `hasProtocolFile` does (`POM.hs` L949-953): a standby
    // producer must not start sharing peers.
    assert!(node.has_forging_credentials, "{network}");
    assert!(
        !node
            .config
            .effective_peer_sharing(node.has_forging_credentials),
        "{network}: peer sharing stays off by default for a producer"
    );
    node.block_producer.is_some()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_flat_config_with_start_as_non_producing_node_does_not_forge() {
    let flat = flat_fixture("preview");
    assert!(
        forges("preview", &flat, None, false),
        "control: the credentials load and the node forges without the setting"
    );
    assert!(
        !forges("preview", &flat, None, true),
        "StartAsNonProducingNode: true must disable forging despite credentials"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_envelope_with_start_as_non_producing_node_does_not_forge() {
    let envelope = fixture_dir("preview").join("config.json");
    assert!(
        forges("preview", &envelope, Some("Protocol"), false),
        "control: the credentials load and the node forges without the setting"
    );
    assert!(
        !forges("preview", &envelope, Some("Protocol"), true),
        "Configuration.Protocol.StartAsNonProducingNode: true must disable forging"
    );
}

/// Every shipped topology and peer snapshot goes through the parsers the node uses, and the
/// snapshot the topology names is found where the node looks for it (beside the topology).
/// A byte-exact copy of the release that the node cannot read is no copy at all.
#[test]
fn the_shipped_topologies_and_peer_snapshots_parse() {
    for network in ["mainnet", "preview", "preprod"] {
        let dir = repo_root().join("config").join(network);
        let topology = crate::topology::Topology::load(&dir.join("topology.json"))
            .unwrap_or_else(|e| panic!("{network} topology: {e:#}"));
        assert!(
            topology
                .bootstrap_peers
                .as_ref()
                .is_some_and(|b| !b.is_empty()),
            "{network}: the release lists bootstrap peers"
        );
        assert!(
            topology.use_ledger_after_slot.is_some_and(|s| s > 0),
            "{network}: the release's useLedgerAfterSlot"
        );
        let snapshot_name = topology
            .peer_snapshot_file
            .as_deref()
            .unwrap_or_else(|| panic!("{network}: the release names a peerSnapshotFile"));
        let text = std::fs::read_to_string(dir.join(snapshot_name))
            .unwrap_or_else(|e| panic!("{network} peer snapshot: {e}"));
        let snapshot = crate::ledger_peers::parse_peer_snapshot(&text)
            .unwrap_or_else(|e| panic!("{network} peer snapshot: {e}"));
        assert!(
            snapshot.pools.len() > 10,
            "{network}: the snapshot yields {} big pools",
            snapshot.pools.len()
        );
        assert!(snapshot.pools.iter().all(|p| !p.relays.is_empty()));
    }
}
