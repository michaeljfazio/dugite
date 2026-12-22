//! The GSM state the real `Node::run` starts in and the states it goes
//! through, against ouroboros-consensus 5.5.0.0:
//!
//! - `initializationGsmState` (`Node/GSM.hs` L181-207): no caught-up marker is
//!   PreSyncing; the marker counts only while the ledger tip is younger than
//!   `maxCaughtUpAge`, and is removed otherwise. The age of a ledger at Origin
//!   is the time since the system start (L490-491).
//! - `realGsmEntryPoints` (L271-315): PreSyncing to Syncing once the HAA
//!   holds, and no CaughtUp without a peer (L382-384).
//!
//! The node is a block producer in Genesis mode whose only peer, its relay,
//! is unreachable: `LocalRootsOnly`, so its HAA holds with no peer.

use std::time::Duration;

use dugite_primitives::era::Era;

use super::empty_topology_tests::with_hang_guard;
use super::era_tag_tests::Harness;
use crate::gsm::GenesisSyncState;
use crate::topology::Topology;

const PV: u64 = 10;
/// Bounds a hang; a state that never comes is reported with those seen.
const WAIT: Duration = Duration::from_secs(40);

/// One trustable local root at a loopback port nothing listens on.
fn producer_topology() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let relay = listener.local_addr().expect("local addr");
    drop(listener);
    format!(
        r#"{{
  "bootstrapPeers": null,
  "localRoots": [
    {{ "accessPoints": [ {{ "address": "{}", "port": {} }} ],
       "advertise": false, "trustable": true, "valency": 1 }}
  ],
  "publicRoots": [],
  "useLedgerAfterSlot": -1
}}"#,
        relay.ip(),
        relay.port()
    )
}

/// `systemStart` so that the wall clock is `slots` slots of 1 s past it.
fn started(slots: i64) -> impl FnOnce(String) -> String {
    let start = chrono::Utc::now() - chrono::Duration::seconds(slots);
    let start = start.format("%Y-%m-%dT%H:%M:%SZ").to_string();
    move |genesis| genesis.replace("2020-01-01T00:00:00Z", &start)
}

/// Give `h` the producer's topology and the Genesis-mode GSM (the harness
/// builds a Praos node), with or without the marker. Returns the marker's path.
fn genesis_producer(h: &mut Harness, marker: bool) -> std::path::PathBuf {
    h.node.has_forging_credentials = true;
    h.node.consensus_mode = "genesis".into();
    let parts = h.node.gsm_actor_parts.as_mut().expect("the GSM parts");
    parts.enabled = true;
    let marker_path = parts.config.marker_path.clone();
    if marker {
        std::fs::write(&marker_path, "caught_up").expect("write the marker");
    }
    let path = h.dir.path().join("topology.json");
    std::fs::write(&path, producer_topology()).expect("write topology");
    h.node.topology = Topology::load(&path).expect("a valid topology");
    h.node.topology_path = path;
    marker_path
}

/// Run the producer (on a chain of one block when `with_block`) in Genesis
/// mode, `system_age` seconds after the system start, with or without the
/// marker, until its GSM reaches `until`. Returns the states in order and
/// whether the marker is there at the end.
async fn states_until(
    system_age: i64,
    with_block: bool,
    marker: bool,
    until: GenesisSyncState,
) -> (Vec<GenesisSyncState>, bool) {
    let mut h = Harness::new_with_genesis(
        PV,
        40,
        dugite_storage::StorageConfig::default(),
        started(system_age),
    )
    .await;
    if with_block {
        h.bootstrap(Era::Conway, PV).await;
    }
    // No forging credentials are loaded: the tip's age is the test's.
    let marker_path = genesis_producer(&mut h, marker);

    let mut rx = h.node.gsm_snapshot_rx.clone();
    rx.borrow_and_update();
    let mut seen = Vec::new();
    let watch = async {
        while seen.last() != Some(&until) {
            rx.changed().await.expect("the GSM actor runs");
            let state = rx.borrow_and_update().state;
            if seen.last() != Some(&state) {
                seen.push(state);
            }
        }
    };
    tokio::select! {
        biased;
        r = h.node.run() => panic!("Node::run returned: {r:?}"),
        () = watch => {}
        () = tokio::time::sleep(WAIT) => {}
    }
    (seen, marker_path.exists())
}

/// A restart with the marker and a tip far too old: the marker is removed and
/// the node starts in PreSyncing.
#[test]
fn a_restart_with_the_marker_and_an_old_tip_starts_in_presyncing() {
    with_hang_guard("gsm_marker_old_tip", || async {
        let (seen, marker) = states_until(200_000, true, true, GenesisSyncState::Syncing).await;
        assert_eq!(
            seen,
            [GenesisSyncState::PreSyncing, GenesisSyncState::Syncing]
        );
        assert!(!marker, "the stale marker is removed");
    });
}

/// The marker with an empty chain: the ledger is at Origin, whose age is the
/// time since the system start.
///
/// Before: the age counted as unknown and the marker was trusted.
#[test]
fn a_restart_with_the_marker_and_no_chain_goes_by_the_system_start() {
    with_hang_guard("gsm_marker_origin", || async {
        let (seen, marker) = states_until(200_000, false, true, GenesisSyncState::Syncing).await;
        assert_eq!(
            seen,
            [GenesisSyncState::PreSyncing, GenesisSyncState::Syncing]
        );
        assert!(!marker, "the stale marker is removed");
    });
}

/// A restart with the marker and a recent tip starts in CaughtUp.
#[test]
fn a_restart_with_the_marker_and_a_recent_tip_starts_in_caught_up() {
    with_hang_guard("gsm_marker_recent_tip", || async {
        let (seen, marker) = states_until(100, true, true, GenesisSyncState::CaughtUp).await;
        assert_eq!(seen, [GenesisSyncState::CaughtUp]);
        assert!(marker);
    });
}

/// No marker, a recent tip and no reachable peer: PreSyncing, then Syncing (the
/// producer's HAA holds with no peer).
///
/// Before: a tip younger than 36 h started in Syncing.
#[test]
fn a_producer_with_a_recent_tip_and_no_reachable_peer_starts_in_presyncing() {
    with_hang_guard("gsm_no_marker_recent_tip", || async {
        let (seen, marker) = states_until(100, true, false, GenesisSyncState::Syncing).await;
        assert_eq!(
            seen,
            [GenesisSyncState::PreSyncing, GenesisSyncState::Syncing]
        );
        assert!(!marker);
    });
}

/// Blocks the LoE deferred in the last run are selected once the node runs in
/// CaughtUp. The GDD watcher fires at startup (`wInitial = Nothing`,
/// `Genesis/Governor.hs` L123) and in CaughtUp triggers chain selection
/// (L172-174), whose LoE is then disabled.
///
/// k = 3 and nothing is immutable, so with the LoE of a node not caught up
/// blocks 4 and 5 are stored and not selected.
///
/// Before: a node that started in CaughtUp saw no change of LoE and never
/// reprocessed; the two blocks waited for the next one.
#[test]
fn a_node_that_starts_in_caught_up_selects_the_blocks_the_loe_deferred() {
    use dugite_primitives::block::Point;
    use dugite_primitives::time::SlotNo;

    const K: u64 = 3;
    with_hang_guard("gsm_caught_up_reprocess", || async {
        let mut h = Harness::new_with_genesis(
            PV,
            K,
            dugite_storage::StorageConfig::default(),
            started(200),
        )
        .await;
        let (slot, mut prev) = h.bootstrap(Era::Conway, PV).await;
        h.node.loe_out.store(std::sync::Arc::new(
            dugite_consensus::loe::LoeState::Fragment {
                anchor: None,
                entries: Vec::new(),
                k: K,
            },
        ));
        let mut from = slot + 1;
        let mut blocks = vec![Point::Specific(SlotNo(slot), prev)];
        for block_no in 2..=5 {
            let (slot, cbor) = h
                .honest_leader_block(Era::Conway, PV, from, from + 6 * K, block_no, prev)
                .await;
            prev = *h.deliver(&cbor).await.hash();
            blocks.push(Point::Specific(SlotNo(slot), prev));
            from = slot + 1;
        }
        assert_eq!(
            h.ledger_tip_point().await,
            blocks[(K - 1) as usize],
            "the selection stops k blocks past the immutable tip"
        );
        genesis_producer(&mut h, true);

        let ledger = h.node.ledger_state.clone();
        let want = blocks.last().unwrap().clone();
        let adopted = async {
            while ledger.read().await.tip.point != want {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::select! {
            biased;
            r = h.node.run() => panic!("Node::run returned: {r:?}"),
            () = adopted => {}
            () = tokio::time::sleep(WAIT) => panic!(
                "the deferred blocks were not selected: the ledger is at {:?}",
                ledger.read().await.tip.point
            ),
        }
    });
}

/// `realDurationUntilTooOld` (`Node/GSM.hs` L484-502): the age counts from the
/// slot's onset, from the system start for Origin (L490-491), and a slot past
/// the horizon is too old whatever the limit (L496). So is a tip whose age
/// cannot be told for want of a system start.
#[tokio::test]
async fn a_tip_whose_age_cannot_be_told_is_too_old_for_any_limit() {
    use dugite_consensus::EraHistory;
    use dugite_primitives::time::{SlotNo, SystemStart};

    let params = dugite_consensus::EraParams {
        epoch_size: 100,
        slot_length_ms: 1_000,
        safe_zone: 10,
        genesis_window: 0,
    };
    let open = EraHistory::from_genesis(params.clone(), params, 0);
    // The same history with its last era closed where it starts, so that no
    // slot is known.
    let mut closed = serde_json::to_value(&open).unwrap();
    let start = closed["entries"][1]["start"].clone();
    closed["entries"][1]["end"] = start;
    let closed: EraHistory = serde_json::from_value(closed).unwrap();
    let (open, closed) = (
        tokio::sync::RwLock::new(open),
        tokio::sync::RwLock::new(closed),
    );
    let start = SystemStart {
        utc_time: chrono::Utc::now() - chrono::Duration::seconds(1_000),
    };
    let age = |history, start, slot: Option<u64>| {
        super::selection_age_secs(history, start, slot.map(SlotNo))
    };

    // Within 60 s, for a slow machine.
    assert!((900..960).contains(&age(&open, Some(&start), Some(100)).await));
    assert!((1_000..1_060).contains(&age(&open, Some(&start), None).await));
    assert_eq!(age(&open, Some(&start), Some(5_000)).await, 0, "the future");
    assert_eq!(
        age(&closed, Some(&start), Some(100)).await,
        u64::MAX,
        "past the horizon"
    );
    assert_eq!(age(&open, None, Some(100)).await, u64::MAX);
    assert_eq!(age(&open, None, None).await, u64::MAX);
}
