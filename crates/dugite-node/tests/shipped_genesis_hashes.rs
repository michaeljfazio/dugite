//! Every configuration under `config/` pins the genesis files it names.
//!
//! The node refuses to start on a mismatch (`NodeConfig::validate`), so a wrong
//! pin makes a shipped configuration unusable. Three had one: the BLAKE2b-256 of
//! the Byron genesis file's bytes, where Byron's hash is taken over canonical
//! JSON.

use dugite_node::config::NodeConfig;
use std::path::{Path, PathBuf};

fn configs(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            configs(&path, found);
        } else if path.extension().is_some_and(|e| e == "json")
            && std::fs::read_to_string(&path)
                .unwrap()
                .contains("\"ByronGenesisFile\"")
        {
            found.push(path);
        }
    }
}

#[test]
fn every_shipped_config_loads_and_its_genesis_hashes_match_the_files() {
    let mut found = Vec::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
    configs(&root, &mut found);
    found.sort();
    assert!(found.len() >= 11, "{found:?}");

    let mut wrong = Vec::new();
    for path in &found {
        let checked = NodeConfig::load(path).and_then(|config| {
            // `validate` compares a hash only where the config gives one.
            anyhow::ensure!(
                config.byron_genesis_hash.is_some() && config.shelley_genesis_hash.is_some(),
                "no Byron or no Shelley genesis hash"
            );
            config.validate(path.parent().unwrap())
        });
        if let Err(e) = checked {
            wrong.push(format!("{}: {e:#}", path.display()));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
