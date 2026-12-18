//! Every shipped topology and peer snapshot passes the startup checks
//! cardano-node 11.2.4 makes on them (`Run.hs` `updateLedgerPeerSnapshot`),
//! which dugite now makes too and which stop the node when they fail: a
//! snapshot for another network, at the genesis point or older than the
//! topology's `useLedgerAfterSlot`.
//!
//! The artifacts: every topology under `config/` (copied whole into the
//! Docker image, whose default command runs the preview topology), each
//! network's shipped snapshot (exactly mainnet, preview and preprod ship
//! one), and the Helm chart's copies under `charts/dugite-node/files/`, whose
//! topology names its snapshot mounted beside it.

use std::path::{Path, PathBuf};

use dugite_node::ledger_peers::{check_peer_snapshot, PeerSnapshotDecision, UseLedgerPeers};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn json(path: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The Shelley genesis file a config names: under `Configuration.Protocol`
/// in a cardano-config envelope, at the top level in the flat form.
fn shelley_genesis_file(config: &serde_json::Value) -> String {
    config["Configuration"]["Protocol"]["ShelleyGenesisFile"]
        .as_str()
        .or_else(|| config["ShelleyGenesisFile"].as_str())
        .expect("the config names a Shelley genesis file")
        .to_string()
}

/// The network's magic, from the Shelley genesis file its config names.
fn network_magic(dir: &Path) -> u32 {
    config_magic(&dir.join("config.json"))
}

/// The config file beside a topology: `X.topology.json` → `X.config.json`,
/// `cn-topology.json` → `cn-config.json`, `topology.json` → `config.json`.
fn config_beside(topology: &Path) -> Option<PathBuf> {
    let name = topology.file_name()?.to_str()?;
    let config = if let Some(stem) = name.strip_suffix(".topology.json") {
        format!("{stem}.config.json")
    } else {
        name.replace("topology", "config")
    };
    let path = topology.with_file_name(config);
    path.exists().then_some(path)
}

/// The network magic of the Shelley genesis a config file names.
fn config_magic(config: &Path) -> u32 {
    let genesis = shelley_genesis_file(&json(config));
    let genesis = json(&config.parent().unwrap().join(genesis));
    genesis["networkMagic"].as_u64().expect("networkMagic") as u32
}

fn topologies(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            topologies(&path, out);
        } else if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with("topology.json"))
        {
            out.push(path);
        }
    }
}

/// Run the startup checks, in both consensus modes (Genesis mode is the
/// stricter one: an unreadable file is fatal too).
fn assert_passes(what: &str, snapshot: &Path, ulp: UseLedgerPeers, magic: u32) {
    for genesis_mode in [true, false] {
        let decision = check_peer_snapshot(
            &snapshot.display().to_string(),
            std::fs::read_to_string(snapshot).map_err(|e| e.to_string()),
            ulp,
            magic,
            genesis_mode,
        );
        assert!(
            matches!(decision, Ok(PeerSnapshotDecision::Use(_))),
            "{what} (genesis mode {genesis_mode}): {decision:?}"
        );
    }
}

/// Every topology under `config/` (all of it is copied into the Docker
/// image): a snapshot it names exists, beside the topology as cardano-node
/// resolves it, and passes the checks for the network its config names.
#[test]
fn every_shipped_topology_names_a_snapshot_that_passes_the_startup_checks() {
    let mut found = Vec::new();
    topologies(&repo().join("config"), &mut found);
    found.sort();
    assert!(found.len() >= 10, "{found:?}");
    let mut named = 0;
    for topology_path in &found {
        let what = topology_path.display().to_string();
        let topology = json(topology_path);
        let Some(file) = topology["peerSnapshotFile"].as_str() else {
            continue;
        };
        let snapshot = topology_path.parent().unwrap().join(file);
        assert!(
            snapshot.exists(),
            "{what} names a missing snapshot {}",
            snapshot.display()
        );
        let config = config_beside(topology_path)
            .unwrap_or_else(|| panic!("{what} names a snapshot but has no config beside it"));
        let ulp = UseLedgerPeers::from_topology(topology["useLedgerAfterSlot"].as_i64());
        // With ledger peers off cardano-node reads no snapshot; it must still
        // pass once an operator turns them on.
        let ulp = if ulp.is_enabled() {
            ulp
        } else {
            UseLedgerPeers::Always
        };
        assert_passes(&what, &snapshot, ulp, config_magic(&config));
        named += 1;
    }
    assert!(
        named >= 4,
        "mainnet, preview, preprod and the bp-pair BP name a snapshot: {named}"
    );
}

/// Each network's shipped snapshot passes the checks against that network's
/// topology, named or not (an operator may name it): exactly the three.
#[test]
fn every_shipped_peer_snapshot_passes_the_startup_checks() {
    let mut checked = Vec::new();
    for network in ["mainnet", "preview", "preprod"] {
        let dir = repo().join("config").join(network);
        let topology = json(&dir.join("topology.json"));
        let ulp = UseLedgerPeers::from_topology(topology["useLedgerAfterSlot"].as_i64());
        let ulp = if ulp.is_enabled() {
            ulp
        } else {
            UseLedgerPeers::Always
        };
        let file = topology["peerSnapshotFile"]
            .as_str()
            .unwrap_or("peer-snapshot.json");
        assert_passes(network, &dir.join(file), ulp, network_magic(&dir));
        checked.push(network);
    }
    assert_eq!(checked, ["mainnet", "preview", "preprod"]);
    // Exactly these three networks ship a snapshot.
    let mut shipping: Vec<String> = std::fs::read_dir(repo().join("config"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|d| d.join("peer-snapshot.json").exists())
        .map(|d| d.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    shipping.sort();
    assert_eq!(shipping, ["mainnet", "preprod", "preview"]);
}

/// The Helm chart renders `files/<network>-topology.json` with
/// `files/<network>-peer-snapshot.json` mounted beside it as
/// `peer-snapshot.json` (`templates/configmap.yaml`). For each of exactly the
/// three networks the chart ships, the topology names that snapshot and it
/// passes the checks for the network's magic.
#[test]
fn the_helm_charts_topologies_and_snapshots_pass_the_startup_checks() {
    let files = repo().join("charts/dugite-node/files");
    let mut networks: Vec<String> = std::fs::read_dir(&files)
        .unwrap()
        .filter_map(|e| {
            let name = e.unwrap().file_name().to_string_lossy().into_owned();
            name.strip_suffix("-topology.json").map(str::to_string)
        })
        .collect();
    networks.sort();
    assert_eq!(networks, ["mainnet", "preprod", "preview"]);
    let template =
        std::fs::read_to_string(repo().join("charts/dugite-node/templates/configmap.yaml"))
            .unwrap();
    assert!(template.contains("peer-snapshot.json: |"));
    assert!(template.contains(r#"(printf "files/%s-peer-snapshot.json" $name)"#));
    for network in &networks {
        let what = format!("helm {network}");
        let topology = json(&files.join(format!("{network}-topology.json")));
        assert_eq!(
            topology["peerSnapshotFile"].as_str(),
            Some("peer-snapshot.json"),
            "{what}: the snapshot is mounted beside the topology as peer-snapshot.json"
        );
        let ulp = UseLedgerPeers::from_topology(topology["useLedgerAfterSlot"].as_i64());
        assert!(ulp.is_enabled(), "{what}: ledger peers on");
        let magic = network_magic(&repo().join("config").join(network));
        assert_passes(
            &what,
            &files.join(format!("{network}-peer-snapshot.json")),
            ulp,
            magic,
        );
    }
}

/// The Docker image's default command runs a topology from `config/`, which
/// the test above covers.
#[test]
fn the_docker_default_topology_is_a_checked_one() {
    let dockerfile = std::fs::read_to_string(repo().join("Dockerfile")).unwrap();
    assert!(
        ["mainnet", "preview", "preprod"]
            .iter()
            .any(|n| dockerfile.contains(&format!("/opt/dugite/config/{n}/topology.json"))),
        "the Dockerfile's default topology is not one of config/{{mainnet,preview,preprod}}"
    );
    assert!(dockerfile.contains("COPY config/ /opt/dugite/config/"));
}
