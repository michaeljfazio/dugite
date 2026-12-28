//! The network files under `config/` are the ones a cardano-node release ships.
//!
//! `config/cardano-node-release.manifest` pins every shipped network file
//! (topology, peer snapshot, config, genesis, and the side configs for running
//! cardano-node) by sha256 to the cardano-node release it comes from, and
//! records the release file's own sha256 beside it. A shipped file that no
//! longer hashes to its pin has drifted: it was edited, or the release was
//! bumped without regenerating the manifest. A file listed without a stated
//! difference must equal the release file, so a hand edit cannot be hidden by
//! updating the pin.
//!
//! The manifest is the pin. Nothing here reads a cardano-node install or any
//! path outside the repository. To move to a new release see
//! `scripts/dev/regen-network-manifest.py`.
//!
//! The bytes of these files decide which peers a node trusts and which network
//! it joins. Before this test dugite's copies had drifted from the release's:
//! mainnet shipped `useLedgerAfterSlot: 0` (the release says 200620811), one
//! bootstrap peer too many, and a peer snapshot 14.9M slots older.

use dugite_node::config::NodeConfig;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The release the manifest must name, and the git rev it was built from.
const PINNED_VERSION: &str = "12.0.1";
const PINNED_REV: &str = "3d11801b2dbec354dfcd66943981f553a6b0093b";

const NETWORKS: [&str; 3] = ["mainnet", "preview", "preprod"];

fn config_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config")
}

struct Row {
    shipped_sha: String,
    shipped_path: String,
    release_path: String,
    release_sha: String,
    difference: String,
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn manifest() -> (String, Vec<Row>) {
    let text = std::fs::read_to_string(config_dir().join("cardano-node-release.manifest"))
        .expect("config/cardano-node-release.manifest exists");
    let source = text
        .lines()
        .find_map(|l| l.strip_prefix("# source: "))
        .expect("the manifest names its source on a `# source:` line")
        .to_string();
    let rows = text
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| {
            let c: Vec<&str> = l.split('\t').collect();
            assert!(c.len() >= 4, "manifest row has fewer than 4 columns: {l:?}");
            Row {
                shipped_sha: c[0].to_string(),
                shipped_path: c[1].to_string(),
                release_path: c[2].to_string(),
                release_sha: c[3].to_string(),
                difference: c.get(4).copied().unwrap_or("").to_string(),
            }
        })
        .collect();
    (source, rows)
}

#[test]
fn the_manifest_names_the_pinned_cardano_node_release() {
    let (source, rows) = manifest();
    assert_eq!(
        source,
        format!("cardano-node {PINNED_VERSION} release, git rev {PINNED_REV}"),
        "the manifest must name the release these files come from"
    );
    assert!(!rows.is_empty(), "the manifest lists no files");
}

#[test]
fn every_shipped_network_file_matches_the_pinned_release() {
    let (_, rows) = manifest();
    let mut checked = 0;
    let mut drifted = Vec::new();
    for r in &rows {
        let path = config_dir().join(&r.shipped_path);
        let bytes = std::fs::read(&path)
            .unwrap_or_else(|e| panic!("manifest lists config/{}: {e}", r.shipped_path));
        let got = sha256_hex(&bytes);
        if got != r.shipped_sha {
            drifted.push(format!(
                "config/{}: sha256 {got}, manifest pins {}",
                r.shipped_path, r.shipped_sha
            ));
        }
        // A file with no stated difference is the release file itself.
        if r.difference.is_empty() && r.shipped_sha != r.release_sha {
            drifted.push(format!(
                "config/{}: manifest pins {} but states no difference from the release file \
                 share/{} ({})",
                r.shipped_path, r.shipped_sha, r.release_path, r.release_sha
            ));
        }
        checked += 1;
    }
    assert!(checked > 0, "no manifest rows were checked");
    assert!(
        drifted.is_empty(),
        "shipped network files drifted from cardano-node {PINNED_VERSION}:\n{}",
        drifted.join("\n")
    );
}

/// Every network gets the full set: a file dropped from the manifest cannot
/// leave a network unpinned.
#[test]
fn the_manifest_covers_topology_peer_snapshot_config_and_genesis_of_every_network() {
    let (_, rows) = manifest();
    let listed: BTreeSet<&str> = rows.iter().map(|r| r.shipped_path.as_str()).collect();
    for net in NETWORKS {
        for file in [
            "topology.json",
            "peer-snapshot.json",
            "config.json",
            "byron-genesis.json",
            "shelley-genesis.json",
            "alonzo-genesis.json",
            "conway-genesis.json",
            "dijkstra-genesis.json",
        ] {
            let p = format!("{net}/{file}");
            assert!(listed.contains(p.as_str()), "{p} is not in the manifest");
        }
    }
}

/// Mainnet and preview ship cardano-node's checkpoints file, byte for byte, and their configs
/// name it with the hash of that file. Preprod has none.
#[test]
fn mainnet_and_preview_ship_the_release_checkpoints_and_preprod_none() {
    let (_, rows) = manifest();
    for net in ["mainnet", "preview"] {
        let p = format!("{net}/checkpoints.json");
        let r = rows
            .iter()
            .find(|r| r.shipped_path == p)
            .unwrap_or_else(|| panic!("{p} is not in the manifest"));
        assert!(r.difference.is_empty(), "{p} differs: {}", r.difference);
        assert_eq!(r.shipped_sha, r.release_sha, "{p}");
        let cfg: serde_json::Value = serde_json::from_slice(
            &std::fs::read(config_dir().join(net).join("config.json")).unwrap(),
        )
        .unwrap();
        let protocol = &cfg["Configuration"]["Protocol"];
        assert_eq!(protocol["CheckpointsFile"], "checkpoints.json", "{net}");
        let bytes = std::fs::read(config_dir().join(&p)).unwrap();
        assert_eq!(
            protocol["CheckpointsFileHash"].as_str().unwrap(),
            dugite_primitives::hash::blake2b_256(&bytes).to_hex(),
            "{net}: the config's CheckpointsFileHash is the hash of the shipped file"
        );
    }
    assert!(
        !rows
            .iter()
            .any(|r| r.shipped_path == "preprod/checkpoints.json"),
        "preprod ships no checkpoints"
    );
}

/// Every shipped checkpoint, through the loader startup uses.
fn shipped_checkpoints(
    net: &str,
) -> std::collections::HashMap<u64, dugite_primitives::hash::Hash32> {
    let dir = config_dir().join(net);
    let config = NodeConfig::load(&dir.join("config.json")).unwrap();
    dugite_node::checkpoints::load_configured(
        &dir,
        config.checkpoints_file.as_deref(),
        config.checkpoints_file_hash.as_deref(),
    )
    .unwrap()
}

/// The shipped checkpoints load whole: mainnet's every 2000 blocks from 2000 to 5,534,000,
/// preview's the 401 consecutive blocks from 3,788,847, preprod's none. The eleven preview
/// hashes are what Koios (`block_info`, read 2026-12-22) gives for those block heights.
#[test]
fn every_shipped_checkpoint_is_loaded_under_its_block_number() {
    let sorted = |net| {
        let mut numbers: Vec<u64> = shipped_checkpoints(net).into_keys().collect();
        numbers.sort_unstable();
        numbers
    };
    assert_eq!(
        sorted("mainnet"),
        (1..=2767).map(|i| i * 2000).collect::<Vec<_>>()
    );
    assert_eq!(
        sorted("preview"),
        (3_788_847..=3_789_247).collect::<Vec<_>>()
    );
    assert!(sorted("preprod").is_empty());

    let preview = shipped_checkpoints("preview");
    for (height, hash) in [
        (
            3788847,
            "3e065fa887f09f5d1275f7d2c42b3a92d74e53535244aff5dd500f8968e3ee5e",
        ),
        (
            3788887,
            "793d6f86df88a8c5cdf55e3ed20a14db7f6d03bf327f2d760012c8003d39f2b9",
        ),
        (
            3788927,
            "02755ba76a471e80c4cf0ae218521a339193b1d5c3063dcae50fed6b4d2c9796",
        ),
        (
            3788967,
            "00e3e417c189ca054032c996be68968711e7c0159e324cdae31fb4d771c7c891",
        ),
        (
            3789007,
            "c7f1749a425606fc765e0980cbac26a144599c351fdcb2a7eba89075d1e2b1ff",
        ),
        (
            3789047,
            "39609dbc269189fac98c89d22836fb64f4d4aae2d5d871b52d10f8114bb8046e",
        ),
        (
            3789087,
            "95b7e407f5c43e181050df4a7829e3ef9b0b46478821e3ba44244275641f92d6",
        ),
        (
            3789127,
            "b80df7c5b8398c1c27aee87cf5eaeac8bef288ddd580a21c2a66f755eba25c3d",
        ),
        (
            3789167,
            "572f7bb59ff24a78302f0bb7ea8a1d5f96aa30a539c72352840ef5c027690e70",
        ),
        (
            3789207,
            "8d1f11dac83651fa4c1e1dbb5e9b1362d9d2afb0b3c715850d495b180c6037cb",
        ),
        (
            3789247,
            "a7aa4f7d36b135abdbaa1a381604681f1a02803921c6bd0dec4f44b3b062635f",
        ),
    ] {
        assert_eq!(preview[&height].to_hex(), hash, "preview block {height}");
    }
}

/// Every block of a real mainnet ImmutableDB (EBBs included) whose number is checkpointed has
/// the checkpointed hash, with the number and hash dugite's decoder gives it: what the node
/// compares. Needs a database, and takes longer than nextest's timeout, so it is run by hand:
/// `DUGITE_MAINNET_IMMUTABLE=<db>/immutable cargo test -p dugite-node --test
/// shipped_network_files -- --ignored --nocapture`.
#[test]
#[ignore = "needs a mainnet ImmutableDB in DUGITE_MAINNET_IMMUTABLE"]
fn mainnet_checkpoints_agree_with_a_real_immutable_db() {
    let dir = std::env::var("DUGITE_MAINNET_IMMUTABLE").expect("DUGITE_MAINNET_IMMUTABLE");
    let checkpoints = shipped_checkpoints("mainnet");
    let mut chunks: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "chunk"))
        .collect();
    chunks.sort();
    let (mut blocks, mut last, mut wrong) = (0u64, 0u64, Vec::new());
    let mut compared = BTreeSet::new();
    for chunk in chunks {
        let bytes = std::fs::read(&chunk).unwrap();
        let mut at = 0;
        while at < bytes.len() {
            let mut d = minicbor::Decoder::new(&bytes[at..]);
            // A database copied while in use can end in a partial block.
            if d.skip().is_err() {
                println!("{}: stopped at offset {at}", chunk.display());
                break;
            }
            let end = at + d.position();
            let block = dugite_serialization::decode_block_minimal_with_byron_epoch_length(
                &bytes[at..end],
                21_600,
            )
            .unwrap();
            at = end;
            blocks += 1;
            last = block.block_number().0;
            if let Some(want) = checkpoints.get(&last) {
                compared.insert(last);
                if want != block.hash() {
                    wrong.push((last, block.is_byron_ebb(), block.hash().to_hex()));
                }
            }
        }
    }
    println!(
        "{blocks} blocks up to number {last}: {} checkpoints compared",
        compared.len()
    );
    assert!(
        wrong.is_empty(),
        "blocks that contradict a checkpoint: {wrong:?}"
    );
    assert_eq!(
        compared.len() as u64,
        last / 2000,
        "every checkpoint in range was compared"
    );
    assert!(!compared.is_empty());
}

/// The Helm chart carries cardano-node's configs as files, and renders them. Its copies are
/// the shipped configs, byte for byte, so the chart is pinned to the release through them.
#[test]
fn the_helm_chart_files_are_the_shipped_configs_byte_for_byte() {
    for net in NETWORKS {
        for (chart_name, shipped_name) in [
            ("config", "config.json"),
            ("topology", "topology.json"),
            ("peer-snapshot", "peer-snapshot.json"),
        ] {
            let chart = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../charts/dugite-node/files")
                .join(format!("{net}-{chart_name}.json"));
            let shipped = config_dir().join(net).join(shipped_name);
            assert_eq!(
                sha256_hex(
                    &std::fs::read(&chart).unwrap_or_else(|e| panic!("{}: {e}", chart.display()))
                ),
                sha256_hex(&std::fs::read(&shipped).unwrap()),
                "charts/dugite-node/files/{net}-{chart_name}.json differs from config/{net}/{shipped_name}"
            );
        }
    }
}

/// A row with a stated difference is checked for THAT difference and no other: undoing the
/// stated edit must give back the release file's bytes (its pinned release sha256), so a
/// further edit hidden behind a refreshed pin fails here.
///
/// - `config.json` of mainnet and preprod: `Configuration.MetricsPort` is the only addition.
///   Removing it and writing the document the way cardano-node's file is written (two-space
///   indent, sorted keys, trailing newline) gives the release bytes.
/// - `preprod/cn-preprod-oracle-config.json`: only the Prometheus port moved to 12799.
#[test]
fn a_stated_difference_is_the_only_difference() {
    let (_, rows) = manifest();
    let row = |p: &str| {
        rows.iter()
            .find(|r| r.shipped_path == p)
            .unwrap_or_else(|| panic!("{p} is not in the manifest"))
    };
    for (net, port) in [("mainnet", 12800), ("preprod", 12799)] {
        let p = format!("{net}/config.json");
        let r = row(&p);
        assert!(
            r.difference.contains("MetricsPort"),
            "{p}: {}",
            r.difference
        );
        let mut doc: Value =
            serde_json::from_slice(&std::fs::read(config_dir().join(&p)).unwrap()).unwrap();
        let removed = doc["Configuration"]
            .as_object_mut()
            .unwrap()
            .remove("MetricsPort");
        assert_eq!(removed, Some(Value::from(port)), "{p}");
        let mut bytes = serde_json::to_vec_pretty(&doc).unwrap();
        bytes.push(b'\n');
        assert_eq!(
            sha256_hex(&bytes),
            r.release_sha,
            "{p} without its MetricsPort is not the release file"
        );
    }
    let p = "preprod/cn-preprod-oracle-config.json";
    let r = row(p);
    let text = String::from_utf8(std::fs::read(config_dir().join(p)).unwrap()).unwrap();
    let undone = text.replace("127.0.0.1 12799", "127.0.0.1 12798");
    assert_ne!(undone, text, "{p}: the stated port is not in the file");
    assert_eq!(
        sha256_hex(undone.as_bytes()),
        r.release_sha,
        "{p} with the port put back is not the release's config"
    );
    // Every other row is the release file itself, but for the kept topologies.
    for r in &rows {
        if KEPT_FILES.iter().any(|(_, path)| *path == r.shipped_path) {
            assert_eq!(r.difference, KEPT, "{}", r.shipped_path);
        } else if !matches!(
            r.shipped_path.as_str(),
            "mainnet/config.json" | "preprod/config.json" | "preprod/cn-preprod-oracle-config.json"
        ) {
            assert!(
                r.difference.is_empty() && r.shipped_sha == r.release_sha,
                "{}: unexpected stated difference: {}",
                r.shipped_path,
                r.difference
            );
        }
    }
}

/// How the manifest states a file that did not move to 12.0.1 with the configuration.
const KEPT: &str = "cardano-node 11.2.4's file, unedited";

/// The topologies and peer snapshots, with the sha256 of the ones cardano-node 11.2.4
/// (git rev 206291115de9cc2c6661827e60748468062f421b) shipped.
const KEPT_FILES: [(&str, &str); 8] = [
    (
        "caedc254369b77186ece4b233e490003778ba0646e80091c2008ca72d390ab84",
        "mainnet/topology.json",
    ),
    (
        "c7b89a1fb607fb91f8d05464557da6fc0a90ef6531cee158eb774b58b1346a80",
        "mainnet/peer-snapshot.json",
    ),
    (
        "32595b3aefdda4d478f5f8c8f535e04730269dbbf444aa54010b3f90f8524409",
        "preview/topology.json",
    ),
    (
        "32595b3aefdda4d478f5f8c8f535e04730269dbbf444aa54010b3f90f8524409",
        "preview/cn-topology.json",
    ),
    (
        "00d8c558cae75f5ea553b45b62043c4f5a541145d9a15154f04750abcd9ea2b6",
        "preview/peer-snapshot.json",
    ),
    (
        "a54f93c26b73e3279e115d89832e0fa86b5924275d03193160545087f7beaf82",
        "preprod/topology.json",
    ),
    (
        "a54f93c26b73e3279e115d89832e0fa86b5924275d03193160545087f7beaf82",
        "preprod/cn-topology.json",
    ),
    (
        "fb74a73614335cd64bb9dbbd7444d3609caed48a283d70ab2b213604a33f2563",
        "preprod/peer-snapshot.json",
    ),
];

/// The topologies and peer snapshots are cardano-node 11.2.4's, byte for byte.
#[test]
fn topology_and_peer_snapshot_are_the_release_files_byte_for_byte() {
    let (_, rows) = manifest();
    for (sha, path) in KEPT_FILES {
        let r = rows
            .iter()
            .find(|r| r.shipped_path == path)
            .unwrap_or_else(|| panic!("{path} is not in the manifest"));
        assert_eq!(r.difference, KEPT, "{path}");
        assert_eq!(r.shipped_sha, sha, "{path}");
    }
}

/// Each shipped config loads, and the genesis hashes it states are the hashes
/// of the genesis files shipped beside it (a mismatch would be a different
/// network, and `validate` refuses it).
#[test]
fn the_shipped_configs_state_the_hashes_of_the_shipped_genesis_files() {
    for net in NETWORKS {
        let dir = config_dir().join(net);
        let config = NodeConfig::load(&dir.join("config.json"))
            .unwrap_or_else(|e| panic!("config/{net}/config.json loads: {e:#}"));
        for (era, hash) in [
            ("byron", &config.byron_genesis_hash),
            ("shelley", &config.shelley_genesis_hash),
            ("alonzo", &config.alonzo_genesis_hash),
            ("conway", &config.conway_genesis_hash),
            ("dijkstra", &config.dijkstra_genesis_hash),
        ] {
            assert!(
                hash.is_some(),
                "{net}: config.json pins no {era} genesis hash"
            );
        }
        config
            .validate(&dir)
            .unwrap_or_else(|e| panic!("config/{net}: the stated genesis hashes hold: {e:#}"));
    }
}
