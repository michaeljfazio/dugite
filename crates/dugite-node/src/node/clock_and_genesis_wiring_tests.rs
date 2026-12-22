//! Two pieces of wiring whose absence the unit tests of the parts cannot see.
//!
//! * The node opens its ChainDB with its configured Byron genesis hash as a
//!   genesis parent. Without it a Byron chain's epoch-0 EBB (whose parent is
//!   that hash) has no root under an empty ImmutableDB, and nothing is selected.
//! * The slot clock arm of the run loop is not gated on being a block
//!   producer: Haskell starts `hardForkBlockchainTime` for every node
//!   (`Node.hs` L549-564), so a relay sees a clock rewound beyond the tolerance
//!   as fatal too.

use dugite_primitives::hash::Hash32;

use super::era_tag_tests::Harness;
use crate::config::NodeConfig;

/// Preprod's Byron genesis hash (the parent of its epoch-0 EBB).
const PREPROD_BYRON_GENESIS_HASH: &str =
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
        .find("Some(fetched) = fetched_blocks_rx.recv() =>")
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
