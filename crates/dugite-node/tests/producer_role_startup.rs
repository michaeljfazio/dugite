//! A block producer started with its key arguments gets a producer's peer-target defaults, on
//! the first read of the config and on every later one (the SIGHUP reload calls
//! `NodeConfig::load` again).
//!
//! This is the production wiring: `main.rs` reads the config with
//! `NodeConfig::load_for_startup`, which records the role from the key arguments before the
//! load. The role is a process-wide value set once, so this file holds ONE test and gets a
//! process of its own; a test that left the role set would change what every other test in a
//! shared process reads.

use dugite_node::config::NodeConfig;
use std::path::Path;

fn flat_config_without_targets(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("config.json");
    std::fs::write(
        &path,
        r#"{"ByronGenesisFile": "b.json", "ShelleyGenesisFile": "s.json",
            "AlonzoGenesisFile": "a.json", "ConwayGenesisFile": "c.json",
            "DijkstraGenesisFile": "d.json"}"#,
    )
    .unwrap();
    path
}

#[test]
fn a_producer_gets_the_producer_targets_at_startup_and_on_reload() {
    let dir = tempfile::tempdir().unwrap();
    let path = flat_config_without_targets(dir.path());
    let key = Path::new("kes.skey");

    let started = NodeConfig::load_for_startup(
        &path,
        [
            Some(key),
            Some(Path::new("vrf.skey")),
            Some(Path::new("node.cert")),
            None,
        ],
    )
    .unwrap();
    assert_eq!(
        (
            started.target_number_of_root_peers,
            started.target_number_of_known_peers
        ),
        (100, 100),
        "startup read of a producer"
    );

    // The SIGHUP reload: a plain `NodeConfig::load` of the same file, no arguments.
    let reloaded = NodeConfig::load(&path).unwrap();
    assert_eq!(
        (
            reloaded.target_number_of_root_peers,
            reloaded.target_number_of_known_peers
        ),
        (100, 100),
        "reload of a producer's config"
    );

    // The wiring `run_node` uses is the one tested here.
    let main_rs =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/main.rs")).unwrap();
    assert!(
        main_rs.contains("NodeConfig::load_for_startup("),
        "main.rs must read the config with NodeConfig::load_for_startup"
    );
}
