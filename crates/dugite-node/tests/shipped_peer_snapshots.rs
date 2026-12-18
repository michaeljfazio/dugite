//! Every shipped topology and peer snapshot passes the startup checks
//! cardano-node 11.2.4 makes on them (`Run.hs` `updateLedgerPeerSnapshot`),
//! which dugite now makes too and which stop the node when they fail: a
//! snapshot for another network, at the genesis point or older than the
//! topology's `useLedgerAfterSlot`.
//!
//! The artifacts: `config/{mainnet,preview,preprod}` (copied whole into the
//! Docker image, whose default command runs the preview topology) and the Helm
//! chart (whose topology names no snapshot).

use std::path::{Path, PathBuf};

use dugite_node::ledger_peers::{check_peer_snapshot, PeerSnapshotDecision, UseLedgerPeers};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn json(path: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The network's magic, from the Shelley genesis file its config names.
fn network_magic(dir: &Path) -> u32 {
    let config = json(&dir.join("config.json"));
    let genesis = config
        .get("ShelleyGenesisFile")
        .and_then(|v| v.as_str())
        .unwrap_or("shelley-genesis.json");
    let genesis = json(&dir.join(genesis));
    genesis["networkMagic"].as_u64().expect("networkMagic") as u32
}

#[test]
fn every_shipped_peer_snapshot_passes_the_startup_checks() {
    let mut checked = 0;
    for network in ["mainnet", "preview", "preprod"] {
        let dir = repo().join("config").join(network);
        let topology = json(&dir.join("topology.json"));
        let ulp = UseLedgerPeers::from_topology(topology["useLedgerAfterSlot"].as_i64());
        // A snapshot the topology names is checked against it; one shipped
        // beside a topology that does not name it must still pass, since an
        // operator may name it.
        let file = topology["peerSnapshotFile"]
            .as_str()
            .unwrap_or("peer-snapshot.json");
        let path = dir.join(file);
        if !path.exists() {
            assert!(
                topology["peerSnapshotFile"].is_null(),
                "{network}: the topology names a missing snapshot {}",
                path.display()
            );
            continue;
        }
        let magic = network_magic(&dir);
        // Genesis mode is the stricter one (an unreadable file is fatal too).
        for genesis_mode in [true, false] {
            let decision = check_peer_snapshot(
                &path.display().to_string(),
                std::fs::read_to_string(&path).map_err(|e| e.to_string()),
                if ulp.is_enabled() {
                    ulp
                } else {
                    UseLedgerPeers::Always
                },
                magic,
                genesis_mode,
            );
            assert!(
                matches!(decision, Ok(PeerSnapshotDecision::Use(_))),
                "{network} (genesis mode {genesis_mode}): {decision:?}"
            );
        }
        checked += 1;
    }
    assert!(checked > 0, "no shipped snapshot was checked");
}

/// The Helm chart's topology names no peer snapshot, so it has nothing to
/// fail. If it ever names one, that file needs a check here.
#[test]
fn the_helm_chart_topology_names_no_peer_snapshot() {
    let template =
        std::fs::read_to_string(repo().join("charts/dugite-node/templates/configmap.yaml"))
            .unwrap();
    let values = std::fs::read_to_string(repo().join("charts/dugite-node/values.yaml")).unwrap();
    assert!(!template.contains("peerSnapshotFile"));
    assert!(!values.contains("peerSnapshotFile"));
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
