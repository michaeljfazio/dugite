//! The network marker of a database (`protocolMagicId`), checked before the database is
//! opened, and what happens without one.

use dugite_storage::chain_db::{check_network, immutable_chunk_size, write_db_marker};

use super::era_tag_tests::{try_build_node_for_magic, try_build_node_with_config};
use crate::config::NodeConfig;

const MAINNET_GENESIS: &str = "5f20df933584822601f9e3f8c024eb5eb252fe8cefb24d1317dc3d432e940ebb";
const PREPROD_GENESIS: &str = "d4b8de7a11d929a323373cbab6c1a9bdc931beffff11db111cf9d57356ee1937";

fn genesis_json(epoch_length: u64, k: u64) -> String {
    super::era_history_startup_tests::genesis_json(epoch_length, k)
}

/// The real first block of preprod.
fn preprod_block() -> Vec<u8> {
    std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../dugite-storage/tests/fixtures/preprod_chunk0/blocks.txt"
    ))
    .expect("fixture")
    .lines()
    .next()
    .and_then(|l| hex::decode(l.split_once(' ')?.1).ok())
    .expect("a block")
}

/// Preprod's first block with the magic and the genesis hash of mainnet: the real one is
/// not in this repository.
fn mainnet_block() -> Vec<u8> {
    let real = preprod_block();
    // `[0, [[magic, prev, ..], ..]]`
    let head = hex::decode(format!("82008385015820{PREPROD_GENESIS}")).unwrap();
    assert!(real.starts_with(&head), "control");
    let ours = hex::decode(format!("820083851a2d964a095820{MAINNET_GENESIS}")).unwrap();
    [&ours[..], &real[head.len()..]].concat()
}

/// A real preview block, made the first of a chain that starts in Shelley or later: the null
/// hash as its parent, and slot 0. Preview's own first block
/// (268ae601af8f9214804735910a3301881fbe0eec9936db7d1fb9fc39e93d1e37) is not in this
/// repository. It is at slot 0 too (Koios), and ouroboros-consensus accepts no other parent.
fn shelley_start_block() -> Vec<u8> {
    let mut block = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../dugite-serialization/tests/fixtures/preview_deep_metadata_block_4821137.cbor"
    ))
    .expect("fixture");
    let decoded = dugite_serialization::decode_block_minimal(&block).expect("decodes");
    let slot = u32::try_from(decoded.slot().0).expect("slot").to_be_bytes();
    let slot = [&[0x1a][..], &slot].concat();
    let at = block.windows(5).position(|w| w == slot).expect("the slot");
    block[at..at + 5].copy_from_slice(&[0x1a, 0, 0, 0, 0]);
    let prev = [&[0x58, 0x20][..], decoded.prev_hash().as_bytes()].concat();
    let at = block.windows(34).position(|w| w == prev).expect("parent");
    block.splice(at..at + 34, [0xf6]);
    block
}

fn shipped(network: &str) -> NodeConfig {
    let path = format!(
        "{}/../../config/{network}/config.json",
        env!("CARGO_MANIFEST_DIR")
    );
    NodeConfig::load(std::path::Path::new(&path)).expect("shipped configuration")
}

/// Every database under every configuration, marked and not.
#[test]
fn every_database_under_every_configuration() {
    #[derive(Debug, PartialEq)]
    enum Start {
        Marked,
        NotTold,
        Refused,
    }
    // Each network has its own Byron genesis hash: that file holds the network magic, so
    // two networks of different magics cannot share one.
    let private = |magic, genesis: &str, shelley_at| NodeConfig {
        byron_genesis_hash: Some(genesis.repeat(32)),
        test_shelley_hard_fork_at_epoch: shelley_at,
        network_magic: Some(magic),
        ..NodeConfig::default()
    };
    let networks = [
        ("mainnet", 764_824_073, shipped("mainnet"), mainnet_block()),
        ("preprod", 1, shipped("preprod"), preprod_block()),
        ("preview", 2, shipped("preview"), shelley_start_block()),
        (
            "private, Shelley start",
            42,
            private(42, "07", Some(0)),
            shelley_start_block(),
        ),
        // Its own configuration says that it starts in Byron, not a table of magics.
        ("private, Byron start", 43, private(43, "08", Some(1)), {
            let mut block = preprod_block();
            block[7..39].copy_from_slice(&[8; 32]);
            block
        }),
    ];
    let preview = networks[2].2.hard_fork_triggers();
    assert_eq!(
        preview.get(&dugite_primitives::era::Era::Shelley),
        Some(&0),
        "the shipped preview configuration itself says that there is no Byron era"
    );
    let byron_start = |name: &str| !matches!(name, "preview" | "private, Shelley start");
    for (configured, magic, config, _) in &networks {
        assert!(config.byron_genesis_hash.is_some(), "control: {configured}");
        let chunk_size = immutable_chunk_size(2160);
        let triggers = config.hard_fork_triggers();
        let shelley_epoch = super::epoch::first_shelley_epoch(*magic, &triggers).unwrap();
        let genesis = super::genesis_start(config, None, chunk_size, shelley_epoch);
        assert_eq!(
            genesis.byron_slots > 0,
            dugite_ledger::start_era(&triggers, shelley_epoch)
                == dugite_primitives::era::Era::Byron,
            "{configured}: the start era of the ledger"
        );
        for (stored, stored_magic, _, block) in &networks {
            for marked in [false, true] {
                let db = tempfile::tempdir().unwrap();
                let immutable = db.path().join("immutable");
                std::fs::create_dir(&immutable).unwrap();
                std::fs::write(immutable.join("00000.chunk"), block).unwrap();
                if marked {
                    write_db_marker(db.path(), *stored_magic).unwrap();
                }
                let expected = if configured == stored && (marked || byron_start(stored)) {
                    Start::Marked
                } else if !marked && !byron_start(configured) && !byron_start(stored) {
                    Start::NotTold
                } else {
                    Start::Refused
                };
                let found = match check_network(db.path(), *magic, &genesis, chunk_size) {
                    Ok(true) => Start::Marked,
                    Ok(false) => Start::NotTold,
                    Err(_) => Start::Refused,
                };
                assert_eq!(
                    found, expected,
                    "the database of {stored} (marked: {marked}) under {configured}"
                );
            }
        }
    }
}

/// A database marked for another network is refused before it is opened: opening
/// creates the storage directories, and may cut a chain it takes for damaged.
/// ouroboros-consensus 5.5.0.0 `Node.hs` runs `checkDbMarker` first too.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_of_another_network_is_refused_before_it_is_opened() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("shelley-genesis.json"),
        genesis_json(86_400, 432),
    )
    .expect("write genesis");
    let db = dir.path().join("db");
    std::fs::create_dir(&db).expect("create db");
    std::fs::write(db.join("protocolMagicId"), "1").expect("write marker");
    let start = |magic| {
        try_build_node_for_magic(dir.path(), dugite_storage::StorageConfig::default(), magic)
    };

    let err = start(2)
        .err()
        .expect("a database of network 1 must not start on network 2");
    assert!(
        format!("{err:#}").contains("holds network magic 1"),
        "{err:#}"
    );
    let left: Vec<_> = std::fs::read_dir(&db)
        .expect("read db")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert_eq!(left, ["protocolMagicId"], "nothing was opened or created");

    // The control: the same directory starts on its own network.
    start(1).expect("a database of network 1 starts on network 1");
}

/// A database without a marker is compared with the configured genesis before it is
/// opened, after a clean stop too, and is marked once it has passed.
#[tokio::test(flavor = "multi_thread")]
async fn an_unmarked_database_of_another_genesis_is_refused_before_it_is_opened() {
    let first = preprod_block();
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("shelley-genesis.json"),
        genesis_json(432_000, 2160),
    )
    .expect("write genesis");
    let immutable = dir.path().join("db").join("immutable");
    std::fs::create_dir_all(&immutable).expect("create db");
    std::fs::write(immutable.join("00000.chunk"), first).expect("write chunk");
    // After a clean stop, so that the check of every block does not run.
    std::fs::write(immutable.join("clean"), "2").expect("write clean marker");
    let start = |byron_genesis_hash: String| {
        try_build_node_with_config(
            dir.path(),
            dugite_storage::StorageConfig::default(),
            crate::config::NodeConfig {
                shelley_genesis_file: Some("shelley-genesis.json".into()),
                byron_genesis_hash: Some(byron_genesis_hash),
                network_magic: Some(1),
                ..Default::default()
            },
        )
    };
    let marker = dir.path().join("db/protocolMagicId");

    let err = start("08".repeat(32)).err().expect("another genesis");
    let err = format!("{err:#}");
    assert!(
        err.contains(PREPROD_GENESIS) && err.contains("0808"),
        "{err}"
    );
    assert!(!marker.exists());
    assert_eq!(
        std::fs::read_dir(&immutable).expect("read").count(),
        2,
        "nothing was opened or created"
    );

    start(PREPROD_GENESIS.into()).expect("the control: its own genesis");
    assert_eq!(std::fs::read_to_string(&marker).expect("marker"), "1");
}

/// Two chains that start in Shelley cannot be told apart by their first block. The node
/// starts, and does not claim in a marker that somebody checked.
#[tokio::test(flavor = "multi_thread")]
async fn an_unmarked_database_that_does_not_tell_gets_no_marker() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("shelley-genesis.json"),
        genesis_json(432_000, 2160),
    )
    .expect("write genesis");
    let immutable = dir.path().join("db").join("immutable");
    let marker = dir.path().join("db/protocolMagicId");
    let start = || {
        try_build_node_with_config(
            dir.path(),
            dugite_storage::StorageConfig::default(),
            NodeConfig {
                shelley_genesis_file: Some("shelley-genesis.json".into()),
                byron_genesis_hash: Some("07".repeat(32)),
                network_magic: Some(42),
                // The stored block is a Conway one, so the chain has to start there.
                test_shelley_hard_fork_at_epoch: Some(0),
                test_allegra_hard_fork_at_epoch: Some(0),
                test_mary_hard_fork_at_epoch: Some(0),
                test_alonzo_hard_fork_at_epoch: Some(0),
                test_babbage_hard_fork_at_epoch: Some(0),
                test_conway_hard_fork_at_epoch: Some(0),
                ..NodeConfig::default()
            },
        )
    };
    std::fs::create_dir_all(&immutable).expect("create db");
    std::fs::write(immutable.join("00000.chunk"), shelley_start_block()).expect("write chunk");
    std::fs::write(immutable.join("clean"), "2").expect("write clean marker");
    drop(start().expect("it starts"));
    assert!(!marker.exists());

    // The control: a new database is marked when it is made.
    std::fs::remove_dir_all(dir.path().join("db")).expect("remove");
    drop(start().expect("it starts"));
    assert_eq!(std::fs::read_to_string(&marker).expect("marker"), "42");
}

/// An import that was interrupted while it replaced the database leaves blocks and a ledger that
/// may not belong together. The start is refused before anything is opened, whatever is there.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_with_an_interrupted_import_is_refused_before_it_is_opened() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("shelley-genesis.json"),
        genesis_json(86_400, 432),
    )
    .expect("write genesis");
    let db = dir.path().join("db");
    std::fs::create_dir(&db).expect("create db");
    dugite_storage::import_marker::begin(&db).expect("mark");
    let start =
        || try_build_node_for_magic(dir.path(), dugite_storage::StorageConfig::default(), 2);

    let err = format!("{:#}", start().err().expect("refused"));
    assert!(
        err.contains("has not ended") && err.contains("`dugite-node mithril-import` again"),
        "{err}"
    );
    let left = std::fs::read_dir(&db).expect("read").count();
    assert_eq!(left, 1, "nothing was opened or written");

    dugite_storage::import_marker::finish(&db, &[]).expect("unmark");
    start().expect("control: without the mark it starts");
}
