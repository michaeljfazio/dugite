//! Two pieces of wiring whose absence the unit tests of the parts cannot see.
//!
//! * The node opens its ChainDB with its configured Byron genesis hash as a
//!   genesis parent. Without it a Byron chain's epoch-0 EBB (whose parent is
//!   that hash) has no root under an empty ImmutableDB, and nothing is selected.
//! * The slot clock arm of the run loop is not gated on being a block
//!   producer: Haskell starts `hardForkBlockchainTime` for every node
//!   (`Node.hs` L549-564), so a relay sees a clock rewound beyond the tolerance
//!   as fatal too.

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};

use super::era_tag_tests::Harness;
use super::startup_replay_tests::extend;
use crate::config::NodeConfig;

/// Preprod's Byron genesis hash (the parent of its epoch-0 EBB).
pub(super) const PREPROD_BYRON_GENESIS_HASH: &str =
    "d4b8de7a11d929a323373cbab6c1a9bdc931beffff11db111cf9d57356ee1937";

/// A real `Node::new` with `ByronGenesisHash` in its configuration opens the
/// ChainDB with that hash as a genesis parent. Passing an empty list instead
/// (what the node did before) is what this fails on.
#[tokio::test(flavor = "multi_thread")]
async fn the_node_opens_its_chain_db_with_the_configured_byron_genesis_hash() {
    let h = Harness::new_with_config(
        10,
        40,
        dugite_storage::StorageConfig::default(),
        |g| g,
        |_| NodeConfig {
            shelley_genesis_file: Some("shelley-genesis.json".into()),
            network_magic: Some(42),
            byron_genesis_hash: Some(PREPROD_BYRON_GENESIS_HASH.into()),
            ..NodeConfig::default()
        },
    )
    .await;
    let parents = h.node.chain_db.read().await.genesis_parents().to_vec();
    assert_eq!(
        parents,
        vec![Hash32::from_hex(PREPROD_BYRON_GENESIS_HASH).unwrap()],
        "the configured Byron genesis hash is the ChainDB's genesis parent"
    );
}

/// The hash each network's first block names as its parent (`cardano-cli byron
/// genesis print-genesis-hash`; mainnet's and preprod's are in the real blocks).
const BYRON_GENESIS_HASHES: [(&str, &str); 3] = [
    (
        "mainnet",
        "5f20df933584822601f9e3f8c024eb5eb252fe8cefb24d1317dc3d432e940ebb",
    ),
    ("preprod", PREPROD_BYRON_GENESIS_HASH),
    (
        "preview",
        "83de1d7302569ad56cf9139a41e2e11346d4cb4a31c00142557b6ab3fa550761",
    ),
];

/// From an empty store a node on each shipped Byron genesis selects a first block
/// that names the genesis hash as its parent, and none that names another hash,
/// with `ByronGenesisHash` in the configuration and without it: cardano-node then
/// uses the hash it computed (`readGenesis`, `Cardano.Node.Protocol.Byron`).
#[tokio::test(flavor = "multi_thread")]
async fn the_first_block_of_each_shipped_network_is_selected() {
    for (network, genesis) in BYRON_GENESIS_HASHES {
        for configured in [None, Some(genesis)] {
            let h = Harness::new_with_byron_genesis_file(10, network, configured).await;
            let case = format!("{network}, ByronGenesisHash {configured:?}");
            let genesis = Hash32::from_hex(genesis).unwrap();
            let mut db = h.node.chain_db.write().await;
            assert_eq!(db.genesis_parents(), [genesis], "{case}");
            let other = Hash32::from_bytes([0x99; 32]);
            for (parent, hash, selected) in [(other, [1; 32], false), (genesis, [2; 32], true)] {
                let hash = Hash32::from_bytes(hash);
                db.add_block(hash, SlotNo(0), BlockNo(0), parent, vec![0x80])
                    .unwrap();
                let tip = if selected {
                    Point::Specific(SlotNo(0), hash)
                } else {
                    Point::Origin
                };
                assert_eq!(db.get_tip().point, tip, "{case}");
            }
        }
    }
}

/// The database of a node that had no `ByronGenesisHash` and took another hash for
/// its genesis: the first blocks of its chain are stored, and were not selected
/// when it was opened again. The next start selects them.
#[tokio::test(flavor = "multi_thread")]
async fn stored_first_blocks_are_selected_when_the_genesis_hash_is_corrected() {
    let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../config/preprod/byron-genesis.json");
    let of_the_bytes = dugite_primitives::hash::blake2b_256(&std::fs::read(&file).unwrap());
    let blocks: Vec<_> = super::chunk_replay_start_tests::preprod_byron_era()[..10]
        .iter()
        .map(|raw| {
            (
                dugite_serialization::decode_block_minimal(raw).unwrap(),
                raw.clone(),
            )
        })
        .collect();
    let last = blocks.last().unwrap().0.header.clone();
    let config = |dir: &std::path::Path| {
        let open = || {
            dugite_storage::ChainDB::open_with_genesis_parents(
                &dir.join("db"),
                &dugite_storage::ImmutableConfig::default(),
                40,
                21_600,
                &[of_the_bytes],
                super::stored_body_bound_to_header,
            )
            .unwrap()
        };
        let mut db = open();
        for (block, raw) in blocks {
            let h = block.header;
            db.add_block(h.header_hash, h.slot, h.block_number, h.prev_hash, raw)
                .unwrap();
        }
        db.persist().unwrap();
        drop(db);
        assert_eq!(
            open().get_tip().point,
            Point::Origin,
            "set-up: not selected"
        );
        NodeConfig {
            shelley_genesis_file: Some("shelley-genesis.json".into()),
            network_magic: Some(42),
            byron_genesis_file: Some(file.to_str().expect("a UTF-8 path").into()),
            // The chain starts in Byron, as preprod's does.
            test_shelley_hard_fork_at_epoch: Some(4),
            ..NodeConfig::default()
        }
    };
    let storage = dugite_storage::StorageConfig::default();
    let h = Harness::new_with_config(10, 2160, storage, |g| g, config).await;
    assert_eq!(
        h.chain_db_tip_point().await,
        Point::Specific(last.slot, last.header_hash)
    );
}

/// A network that starts in a later era, as a devnet does: its first block has no
/// previous hash, also where a Byron genesis is configured. From an empty store
/// the node selects and applies it, a peer's and its own, and the chain on top
/// of it is copied to the ImmutableDB.
#[tokio::test(flavor = "multi_thread")]
async fn a_chain_that_starts_after_byron_starts_from_an_empty_store() {
    let (network, hash) = BYRON_GENESIS_HASHES[2];
    // No Byron genesis; its file alone; the file and `ByronGenesisHash`.
    for byron_genesis in [None, Some(None), Some(Some(hash))] {
        for own in [false, true] {
            let mut h = match byron_genesis {
                Some(hash) => Harness::new_with_byron_genesis_file(10, network, hash).await,
                None => Harness::new(10).await,
            };
            assert_eq!(h.chain_db_tip_point().await, Point::Origin);
            let mut tip = if own {
                h.enable_forging().await;
                h.forge_first_block_in(1, 200).await.expect("a first block")
            } else {
                h.bootstrap(Era::Conway, 10).await
            };
            let first = Point::Specific(SlotNo(tip.0), tip.1);
            assert_eq!(h.ledger_tip_point().await, first);
            assert_eq!(h.chain_db_tip_point().await, first);
            let stored = h.node.chain_db.read().await.get_block(&tip.1).unwrap();
            let block = h.decode(&stored.expect("stored")).unwrap();
            assert_eq!(*block.prev_hash(), Hash32::ZERO, "no previous hash");

            let mut third = tip;
            for position in 2..=5 {
                tip = extend(&mut h, tip.0 + 1, position, tip.1).await;
                if position == 3 {
                    third = tip;
                }
            }
            let mut db = h.node.chain_db.write().await;
            assert_eq!(
                db.shown()
                    .flush_to_immutable_batch_retain(2, u64::MAX)
                    .unwrap(),
                3
            );
            let third = Point::Specific(SlotNo(third.0), third.1);
            assert_eq!(db.get_immutable_tip().point, third);
        }
    }
}

/// The slot clock's select arm has no guard. A source scan, because the arm
/// lives inside the run loop: the text between the clock's `next_wake()` call
/// and the arm's `=>` must be empty. A `, if ...` there (for example on
/// `block_producer`) would stop a relay's clock, and its fatal rewind.
#[test]
fn the_slot_clock_arm_of_the_run_loop_is_not_gated() {
    let src = include_str!("mod.rs");
    let marker = "slot_clock.slot_rx.changed()";
    let at = src.find(marker).expect("the slot clock arm");
    assert_eq!(
        src.matches(marker).count(),
        1,
        "exactly one slot clock arm in the run loop"
    );
    let rest = &src[at + marker.len()..];
    let arrow = rest.find("=>").expect("the arm's =>");
    assert_eq!(
        rest[..arrow].trim(),
        "",
        "the slot clock arm has a guard: {:?}",
        rest[..arrow].trim()
    );
}

/// The slot clock arm is second in the `biased` select, ahead of every block
/// arm: anything before it would starve it while the fetched-block queue is not
/// empty (`forge_clock_tests::the_clock_arm_after_a_never_empty_block_arm_is_starved`).
#[test]
fn the_slot_clock_arm_precedes_every_block_arm_in_the_run_loop() {
    let src = include_str!("mod.rs");
    let clock = src
        .find("slot_clock.slot_rx.changed()")
        .expect("the slot clock arm");
    let biased = src[..clock].rfind("biased;").expect("the biased select");
    let before = &src[biased..clock];
    assert!(
        before.contains("shutdown_rx.changed()"),
        "the shutdown arm comes first"
    );
    for later in [
        "fetched_blocks_rx.recv()",
        "maintenance_ticker.tick()",
        "governor_ticker.tick()",
        "connect_result_rx.recv()",
        "inbound_accept_rx.recv()",
        "peer_failure_rx.recv()",
        "keepalive_rtt_rx.recv()",
        "gsm_watch_rx.changed()",
        "reselect.requested()",
    ] {
        assert!(src[clock..].contains(later), "{later} is a later arm");
        assert!(
            !before.contains(later),
            "{later} is polled before the slot clock arm"
        );
    }
}

/// The reprocess arm comes before the fetched-block arm: in this `biased` select
/// it would otherwise wait for as long as blocks keep coming, and the blocks the
/// LoE deferred with it.
#[test]
fn the_reselect_arm_precedes_the_fetched_block_arm_in_the_run_loop() {
    let src = include_str!("mod.rs");
    let marker = "_ = reselect.requested() =>";
    assert_eq!(src.matches(marker).count(), 1, "one ungated reselect arm");
    let reselect = src.find(marker).expect("the reselect arm");
    let clock = src
        .find("slot_clock.slot_rx.changed()")
        .expect("the slot clock arm");
    let blocks = src
        .find("Some(fetched) = fetched_blocks_rx.recv(), if open.blocks =>")
        .expect("the fetched-block arm");
    assert!(clock < reselect && reselect < blocks);
}

/// The clock is its own task: the run loop never awaits `ForgeClock::next_wake`
/// itself, it only reads the slot the clock task publishes.
#[test]
fn the_run_loop_does_not_drive_the_clock_itself() {
    let src = include_str!("mod.rs");
    assert!(
        src.contains("forge_clock::spawn_slot_clock("),
        "the clock runs as its own task"
    );
    assert!(
        !src.contains(".next_wake()"),
        "the run loop awaits the clock's next_wake itself"
    );
}

/// The slot arm hands the clock's result, including a dead task, to
/// `on_slot_clock_change` (exercised by `deferred_phase2_tests`), and the run
/// loop's result for a stopped clock is `clock_stop_exit`.
#[test]
fn the_slot_arm_routes_a_dead_clock_task_to_a_stop() {
    let src = include_str!("mod.rs");
    let arm = src
        .find("slot_clock.slot_rx.changed() =>")
        .expect("the slot clock arm");
    // The arm's body: up to the next arm's marker comment, char-boundary safe.
    let rest = src.get(arm..).expect("the arm starts on a char boundary");
    let body = rest
        .find("// ── Process fetched blocks")
        .and_then(|end| rest.get(..end))
        .expect("the fetched-block arm follows the slot arm");
    assert!(
        body.contains("self.on_slot_clock_change(changed, &mut slot_clock)"),
        "the arm passes the whole changed() result, not only Ok: {body}"
    );
    assert!(src.contains("clock_stop_exit(clock_fatal)"));
}

/// BlockFetch rests while the disk monitor's own flag is set: the run loop gives that
/// one to the connection manager, no other. A source scan, as above.
#[test]
fn block_fetch_reads_the_flag_of_the_disk_monitor() {
    let src = include_str!("mod.rs");
    let marker = "ConnectionLifecycleManager::new(";
    assert_eq!(src.matches(marker).count(), 1);
    let at = src.find(marker).unwrap();
    let end = src[at..]
        .find("n2n_tx_validator,")
        .expect("a later argument");
    let flag = "self.ingestion_paused.clone(),";
    assert_eq!(src[at..at + end].matches(flag).count(), 1);
    assert!(src[..at].contains("let ingestion_paused = self.ingestion_paused.clone();"));
}
