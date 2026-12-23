//! The era a chain starts in: every node configuration of the repository against its
//! network, and a configuration that does not fit the stored chain.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;

use super::era_tag_tests::{close_node, try_build_node_as_configured, Harness};
use super::restart_rollback_tests::{chain, graceful_stop, node_config_with};
use super::start_era::{check, check_stored_chain, PUBLIC_NETWORKS};
use super::startup_replay_tests::lsm_storage;
use crate::config::NodeConfig;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The network magic of each of [`PUBLIC_NETWORKS`].
fn magic_of(network: &str) -> u64 {
    match network {
        "mainnet" => 764_824_073,
        "preprod" => 1,
        "preview" => 2,
        other => panic!("{other}"),
    }
}

/// Every JSON file below `dir` that names a Shelley genesis file.
fn node_configs(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            node_configs(&path, found);
        } else if path.extension().is_some_and(|e| e == "json")
            && std::fs::read_to_string(&path).is_ok_and(|t| t.contains("\"ShelleyGenesisFile\""))
        {
            found.push(path);
        }
    }
}

/// The network magic and the first era the chain of `config` has, by the hash of its
/// Shelley genesis: the file it names, or the hash it gives where the file is not there.
fn network_of(path: &Path, config: &NodeConfig) -> Option<(&'static str, u64, Era)> {
    let file = config.shelley_genesis_file.as_ref()?;
    if path.starts_with(repo().join("testnet")) {
        // A template, or what `setup.sh` made of it: every era at epoch 0.
        return Some(("devnet", 42, Era::Conway));
    }
    let hash = match std::fs::read(path.parent()?.join(file)) {
        Ok(bytes) => dugite_primitives::hash::blake2b_256(&bytes).to_hex(),
        Err(_) => config.shelley_genesis_hash.clone()?,
    };
    let (name, _, era) = PUBLIC_NETWORKS.iter().find(|(_, h, _)| *h == hash)?;
    Some((*name, magic_of(name), *era))
}

/// A configuration without the `Test<Era>HardForkAtEpoch` lines its network needs starts
/// the chain in another era and refuses its first block. New files are found by themselves.
#[test]
fn every_node_configuration_starts_its_chain_in_the_first_era_of_its_network() {
    let mut files = Vec::new();
    for dir in ["config", "charts", "testnet"] {
        node_configs(&repo().join(dir), &mut files);
    }
    files.sort();
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    let mut wrong = Vec::new();
    for path in &files {
        let config = NodeConfig::load(path).unwrap_or_else(|e| panic!("{}: {e:#}", path.display()));
        let Some((network, magic, era)) = network_of(path, &config) else {
            wrong.push(format!("{}: of no known network", path.display()));
            continue;
        };
        *seen.entry(network).or_default() += 1;
        let transition = super::epoch::shelley_transition_epoch_for_magic(magic);
        let starts = dugite_ledger::start_era(&config.hard_fork_triggers(), transition);
        if starts != era {
            wrong.push(format!(
                "{}: {network} starts in {era}, this in {starts}",
                path.display()
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert_eq!(
        seen.keys().copied().collect::<BTreeSet<_>>(),
        BTreeSet::from(["devnet", "mainnet", "preprod", "preview"]),
        "control: configurations of every network were found: {seen:?}"
    );
    for dir in ["config/bp-pair", "charts", "testnet", "config/preview"] {
        let dir = repo().join(dir);
        assert!(files.iter().any(|f| f.starts_with(&dir)), "{dir:?}");
    }
}

/// The complete configurations printed in the documentation, one network a section.
#[test]
fn the_configurations_in_the_documentation_start_in_the_right_era() {
    let page = std::fs::read_to_string(repo().join("docs/src/running/networks.md")).unwrap();
    let mut seen = 0;
    for (network, _, era) in PUBLIC_NETWORKS {
        let name = format!("Create a `config-{network}.json`");
        let after = &page[page.find(&name).unwrap_or_else(|| panic!("{name}"))..];
        let json = after.split("```json").nth(1).unwrap();
        let json = json.split("```").next().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, json).unwrap();
        let config = NodeConfig::load(&path).unwrap_or_else(|e| panic!("{network}: {e:#}"));
        let transition = super::epoch::shelley_transition_epoch_for_magic(magic_of(network));
        let starts = dugite_ledger::start_era(&config.hard_fork_triggers(), transition);
        assert_eq!(starts, era, "{network}: {json}");
        seen += 1;
    }
    assert_eq!(seen, 3);
}

fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.insert(path.clone(), Vec::new());
            found.extend(files(&path));
        } else {
            let data = std::fs::read(&path).unwrap();
            found.insert(path, data);
        }
    }
    found
}

/// Only a Byron block's slot depends on it.
const CHUNK_SIZE: u64 = 21_600;

/// Preprod's first Alonzo block, as it is stored.
fn first_alonzo_block() -> Vec<u8> {
    include_str!("../../tests/fixtures/preprod_era_changes/preprod_era_changes.txt")
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| hex::decode(l.rsplit(' ').next().unwrap()).unwrap())
        .find(|b| b[1] == 5)
        .unwrap()
}

const LINES: &str = "\"TestShelleyHardForkAtEpoch\": 0, \"TestAllegraHardForkAtEpoch\": 0, \
                     \"TestMaryHardForkAtEpoch\": 0, \"TestAlonzoHardForkAtEpoch\": 0";

/// An operator's preview configuration from before the lines were needed, on a stored
/// chain: one refusal that names them, and no file is written. With them it passes.
#[test]
fn a_preview_configuration_without_the_lines_is_refused_with_them_named() {
    let shipped = NodeConfig::load(&repo().join("config/preview/config.json")).unwrap();
    // The configuration dugite shipped for preview before.
    let old = "crates/dugite-node/tests/fixtures/flat-config/preview.config.json";
    let old = NodeConfig::load(&repo().join(old)).unwrap();
    assert!(old.hard_fork_triggers().is_empty(), "control: no lines");
    let db = tempfile::tempdir().unwrap();
    check_stored_chain(db.path(), CHUNK_SIZE, &old, None, 0).expect("a new database");
    let immutable = db.path().join("immutable");
    std::fs::create_dir(&immutable).unwrap();
    // The first chunk has no block, the second starts with an Alonzo one.
    std::fs::write(immutable.join("00000.chunk"), b"").unwrap();
    check_stored_chain(db.path(), CHUNK_SIZE, &old, None, 0).expect("no block");
    std::fs::write(immutable.join("00001.chunk"), first_alonzo_block()).unwrap();
    let before = files(db.path());

    let error = check_stored_chain(db.path(), CHUNK_SIZE, &old, None, 0)
        .unwrap_err()
        .to_string();
    for part in [
        "its first block is of the Alonzo era, and the node configuration starts the chain in \
         Shelley",
        "The database was not changed",
        &format!("Add these lines to it: {LINES}. "),
    ] {
        assert!(error.contains(part), "{part}\n{error}");
    }
    check_stored_chain(db.path(), CHUNK_SIZE, &shipped, None, 0)
        .expect("the shipped configuration");
    assert_eq!(files(db.path()), before);

    // A first chunk that is gone or damaged is for the open to judge.
    std::fs::write(immutable.join("00000.chunk"), [0xff; 40]).unwrap();
    check_stored_chain(db.path(), CHUNK_SIZE, &old, None, 0).expect("not readable");
    std::fs::remove_file(immutable.join("00000.chunk")).unwrap();
    check_stored_chain(db.path(), CHUNK_SIZE, &old, None, 0)
        .expect("the start of the chain is not there");
}

/// The advice for every pair of eras is what makes the check pass.
#[test]
fn the_advice_fits_every_first_block() {
    let with = |up_to: Era| {
        let triggers = super::era_tag_tests::triggers_up_to(up_to);
        let at = |era| triggers.get(&era).copied();
        NodeConfig {
            test_shelley_hard_fork_at_epoch: at(Era::Shelley),
            test_allegra_hard_fork_at_epoch: at(Era::Allegra),
            test_mary_hard_fork_at_epoch: at(Era::Mary),
            test_alonzo_hard_fork_at_epoch: at(Era::Alonzo),
            test_babbage_hard_fork_at_epoch: at(Era::Babbage),
            test_conway_hard_fork_at_epoch: at(Era::Conway),
            ..NodeConfig::default()
        }
    };
    check(None, Era::Conway, &with(Era::Conway), 0).unwrap();
    check(None, Era::Byron, &with(Era::Byron), 208).unwrap();
    let refused = |stored, config: &NodeConfig, transition| {
        check(None, stored, config, transition)
            .unwrap_err()
            .to_string()
    };
    let error = refused(Era::Alonzo, &with(Era::Conway), 0);
    assert!(
        error.contains(
            "Remove these lines from it: \"TestBabbageHardForkAtEpoch\": 0, \
             \"TestConwayHardForkAtEpoch\": 0. "
        ),
        "{error}"
    );
    // Preview's configuration on mainnet's database, whose Shelley era comes from the table.
    let error = refused(Era::Byron, &with(Era::Alonzo), 208);
    assert!(
        error.contains(&format!("Remove these lines from it: {LINES}. ")),
        "{error}"
    );
    // A network of one's own with a Byron era.
    let error = refused(Era::Byron, &with(Era::Byron), 0);
    assert!(
        error.contains("Set \"TestShelleyHardForkAtEpoch\" in it to the epoch"),
        "{error}"
    );
    let own = NodeConfig {
        test_shelley_hard_fork_at_epoch: Some(3),
        ..NodeConfig::default()
    };
    check(None, Era::Byron, &own, 0).unwrap();
}

/// The whole node on a database it stopped cleanly, with ledger snapshots and an LSM
/// store: every start is refused before anything is opened, so a supervisor that starts it
/// again and again loses nothing. The right configuration then goes on from the snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_whose_configuration_does_not_fit_leaves_its_database_alone() {
    let (h, blocks) = chain(&lsm_storage()).await;
    graceful_stop(&h).await;
    let Harness { node, dir, .. } = h;
    close_node(node).await;
    let start = |config| try_build_node_as_configured(dir.path(), lsm_storage(), config, None);
    let old = node_config_with(dir.path(), Some(3));
    assert!(old.hard_fork_triggers().is_empty(), "control: no lines");
    let database = dir.path().join("db");
    let before = files(&database);
    assert!(
        before
            .keys()
            .any(|f| f.to_string_lossy().contains("ledger-snapshot"))
            && before
                .keys()
                .any(|f| f.to_string_lossy().contains("utxo-store")),
        "control: there is something to lose"
    );
    for _ in 0..3 {
        let error = match start(old.clone()) {
            Ok(_) => panic!("the node started"),
            Err(e) => format!("{e:#}"),
        };
        assert!(
            error.contains("its first block is of the Conway era")
                && error.contains("\"TestConwayHardForkAtEpoch\": 0"),
            "{error}"
        );
        assert_eq!(files(&database), before, "nothing was written");
    }
    let mut right = old;
    right.test_shelley_hard_fork_at_epoch = Some(0);
    right.test_allegra_hard_fork_at_epoch = Some(0);
    right.test_mary_hard_fork_at_epoch = Some(0);
    right.test_alonzo_hard_fork_at_epoch = Some(0);
    right.test_babbage_hard_fork_at_epoch = Some(0);
    right.test_conway_hard_fork_at_epoch = Some(0);
    let node = start(right).unwrap_or_else(|e| panic!("{e:#}"));
    let ledger = node.ledger_state.read().await;
    assert_ne!(
        ledger.tip.point,
        dugite_primitives::block::Point::Origin,
        "the snapshot was kept"
    );
    assert!(blocks.len() > 3);
}

/// A chain that is shorter than k is in the VolatileDB only, and is refused as well.
#[tokio::test(flavor = "multi_thread")]
async fn a_chain_in_the_volatile_database_only_is_compared_too() {
    let mut h = Harness::new(10).await;
    let (_, hash) = h.bootstrap(Era::Conway, 10).await;
    h.node.flush_chain_db_for_shutdown().await;
    let Harness { node, dir, .. } = h;
    close_node(node).await;
    assert_ne!(hash, Hash32::ZERO);
    let old = NodeConfig {
        shelley_genesis_file: Some("shelley-genesis.json".into()),
        network_magic: Some(42),
        ..NodeConfig::default()
    };
    let error = match try_build_node_as_configured(dir.path(), Default::default(), old, None) {
        Ok(_) => panic!("the node started"),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        error.contains("its first block is of the Conway era"),
        "{error}"
    );
}

/// With an empty database there is no block to compare, but the public networks are known
/// by their Shelley genesis. The node is refused at the start and creates no database.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_database_of_a_public_network_is_refused_too() {
    let dir = tempfile::tempdir().unwrap();
    let preview = repo().join("config/preview");
    for era in ["byron", "shelley", "alonzo", "conway"] {
        let name = format!("{era}-genesis.json");
        std::fs::copy(preview.join(&name), dir.path().join(&name)).unwrap();
    }
    let old = repo().join("crates/dugite-node/tests/fixtures/flat-config/preview.config.json");
    let old = NodeConfig::load(&old).unwrap();
    let error = match try_build_node_as_configured(dir.path(), Default::default(), old, None) {
        Ok(_) => panic!("the node started"),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        error.contains(
            "The configuration does not fit preview's chain: its first block is of the Alonzo era"
        ) && error.contains(&format!("Add these lines to it: {LINES}. ")),
        "{error}"
    );
    assert!(!dir.path().join("db/immutable").exists());

    // Each network with its own configuration passes, and one that is not known does too.
    let empty = tempfile::tempdir().unwrap();
    for (network, hash, _) in PUBLIC_NETWORKS {
        let genesis = std::fs::read(repo().join(format!("config/{network}/shelley-genesis.json")));
        let genesis = dugite_primitives::hash::blake2b_256(&genesis.unwrap());
        assert_eq!(genesis.to_hex(), hash, "{network}");
        let config = repo().join(format!("config/{network}/config.json"));
        let config = NodeConfig::load(&config).unwrap();
        let transition = super::epoch::shelley_transition_epoch_for_magic(magic_of(network));
        check_stored_chain(empty.path(), CHUNK_SIZE, &config, Some(genesis), transition)
            .unwrap_or_else(|e| panic!("{network}: {e:#}"));
    }
    let none = NodeConfig::default();
    check_stored_chain(
        empty.path(),
        CHUNK_SIZE,
        &none,
        Some(Hash32::from_bytes([7; 32])),
        0,
    )
    .unwrap();
}
