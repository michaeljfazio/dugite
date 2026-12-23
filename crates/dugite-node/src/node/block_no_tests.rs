//! A peer block's number must be its predecessor's plus one.
//!
//! Chain selection prefers the longer chain by block number, so a header that
//! inflates its number would win selection over the honest chain. Haskell
//! refuses it in the header envelope (`validateEnvelope`,
//! `UnexpectedBlockNo`); the node does the same before the block reaches the
//! ledger, on the live path and on fork replay. These tests drive the real
//! node as `body_binding_tests` does: a block is pushed through the fetched-
//! block channel and `apply_fetched_block`.

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;

use super::body_binding_tests::restarted_with_stored_copy;
use super::clock_and_genesis_wiring_tests::PREPROD_BYRON_GENESIS_HASH;
use super::connection_lifecycle::PeerFailureKind;
use super::era_tag_tests::Harness;
use super::startup_replay_tests::extend;

const PV: u64 = 10;

fn point(p: (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(p.0), p.1)
}

/// The output that decides between two chains of the same length.
fn vrf_output(h: &Harness, cbor: &[u8]) -> Vec<u8> {
    let block = h.decode(cbor).expect("decodes");
    block.header.vrf_result.output.clone()
}

fn assert_peer_reported_once(h: &mut Harness) {
    let (_, kind) = h.peer_rx.try_recv().expect("the serving peer is reported");
    assert_eq!(
        kind,
        PeerFailureKind::ProtocolFault(super::peer_connection::ConnectionNumber::NONE)
    );
    assert!(h.peer_rx.try_recv().is_err(), "reported exactly once");
}

/// A block that extends the ledger tip with the wrong number (positions count
/// from 1: the honest successor of the bootstrap block is position 2) is
/// refused, its hash is cached invalid, the peer is faulted and the chain does
/// not move; the honest block at the same slot then applies and the chain
/// goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_with_the_wrong_number_extending_the_tip_is_rejected() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let parent = h.bootstrap(Era::Conway, PV).await;
    let (slot, honest) = h
        .honest_leader_block(Era::Conway, PV, parent.0 + 1, parent.0 + 200, 2, parent.1)
        .await;

    // 1: repeats the parent's number; 3: skips one; 9: a large inflation.
    for wrong in [1u64, 3, 9] {
        let bad = h.forge_at(Era::Conway, PV, slot, wrong, parent.1).await;
        let b = h.deliver(&bad).await;
        assert_eq!(
            h.ledger_tip_point().await,
            point(parent),
            "position {wrong}"
        );
        assert_eq!(
            h.chain_db_tip_point().await,
            point(parent),
            "position {wrong}"
        );
        assert!(
            h.is_marked_invalid(b.hash()).await,
            "the header names its number, so the hash is invalid (position {wrong})"
        );
        assert_peer_reported_once(&mut h);
    }

    let ok = h.deliver(&honest).await;
    assert_eq!(h.ledger_tip_point().await, point((slot, *ok.hash())));
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
    let next = extend(&mut h, slot + 1, 3, *ok.hash()).await;
    assert_eq!(h.ledger_tip_point().await, point(next), "the chain goes on");
}

/// The attack the check exists for: a competing block whose inflated number
/// makes chain selection prefer it over the honest tip. Selection switches to
/// it, the fork replay refuses it, and the node is back on the honest chain,
/// which then continues.
#[tokio::test(flavor = "multi_thread")]
async fn an_inflated_competing_block_does_not_win_chain_selection() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let x = extend(&mut h, a.0 + 1, 2, a.1).await;

    // A sibling of x, 8 numbers ahead of where it belongs: strictly "longer".
    let (slot, _) = h
        .honest_leader_block(Era::Conway, PV, x.0 + 1, x.0 + 200, 10, a.1)
        .await;
    let bad = h.forge_at(Era::Conway, PV, slot, 10, a.1).await;
    let b = h.deliver(&bad).await;

    // The abandoned fork is rolled back to its intersection with the honest
    // chain (a); the honest block x is still stored, and the next block on it
    // brings selection back. What must never happen is the node sitting on the
    // inflated block.
    let tip = h.ledger_tip_point().await;
    assert_ne!(
        tip,
        point((slot, *b.hash())),
        "the inflated block is not the tip"
    );
    assert!(
        tip == point(a) || tip == point(x),
        "the ledger is on the honest chain, got {tip:?}"
    );
    assert_eq!(h.chain_db_tip_point().await, tip);
    assert!(h.is_marked_invalid(b.hash()).await);

    let y = extend(&mut h, x.0 + 1, 3, x.1).await;
    assert_eq!(
        h.ledger_tip_point().await,
        point(y),
        "the honest chain wins on its next block"
    );
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
}

/// The first block of a chain is number 0 (`expectedFirstBlockNo`).
#[tokio::test(flavor = "multi_thread")]
async fn the_first_block_must_be_number_zero() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    // Position 2 is wire number 1: wrong for a first block.
    let (slot, bad) = h
        .honest_leader_block(Era::Conway, PV, 1, 200, 2, Hash32::ZERO)
        .await;
    let b = h.deliver(&bad).await;
    assert_eq!(h.ledger_tip_point().await, Point::Origin);
    assert!(h.is_marked_invalid(b.hash()).await);
    assert_peer_reported_once(&mut h);

    // Position 1 (wire number 0) at the same slot is the honest first block.
    let ok = h.forge_at(Era::Conway, PV, slot, 1, Hash32::ZERO).await;
    let b = h.deliver(&ok).await;
    assert_eq!(h.ledger_tip_point().await, point((slot, *b.hash())));
}

/// Startup replay: a stored VolatileDB block whose number is inflated (stored
/// before the check existed, or kept after a rejection: the invalid-block
/// cache does not survive a restart) is refused when the replay validates the
/// VolatileDB, the chain is kept at its parent, and the honest block then
/// applies.
#[tokio::test(flavor = "multi_thread")]
async fn startup_replay_refuses_a_stored_block_with_an_inflated_number() {
    let (mut h, tip, honest, stored) =
        restarted_with_stored_copy(false, |honest, _| honest.to_vec()).await;
    // The same slot and parent with the number 5 too high (positions count
    // from 1: the wire number is one less than the position).
    let inflated_position = stored.block_number().0 + 1 + 5;
    let bad_cbor = h
        .forge_at(
            Era::Conway,
            PV,
            stored.slot().0,
            inflated_position,
            *stored.prev_hash(),
        )
        .await;
    let bad = h.decode(&bad_cbor).expect("decodes");
    assert_eq!(bad.block_number().0, stored.block_number().0 + 5);
    {
        let mut db = h.node.chain_db.write().await;
        db.remove_volatile_blocks_durable(&[*stored.hash()])
            .unwrap();
        db.add_block(
            *bad.hash(),
            bad.slot(),
            bad.block_number(),
            *bad.prev_hash(),
            bad_cbor,
        )
        .expect("store the inflated block");
    }
    assert_eq!(
        h.chain_db_tip_point().await,
        point((bad.slot().0, *bad.hash()))
    );

    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    h.node.replay_ledger_from_storage(shutdown_rx).await;

    assert_eq!(h.ledger_tip_point().await, point(tip), "the ledger stays");
    assert_eq!(
        h.chain_db_tip_point().await,
        point(tip),
        "the chain is cut back"
    );
    assert!(h.is_marked_invalid(bad.hash()).await, "its hash is invalid");

    let ok = h.deliver(&honest).await;
    assert_eq!(h.ledger_tip_point().await, point((ok.slot().0, *ok.hash())));
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
}

// ── Real preprod Byron blocks ────────────────────────────────────────────────
//
// The whole preprod Byron era (genesis EBB + 45 main blocks), through the real
// `apply_fetched_block`. Provenance: `tests/fixtures/preprod_byron_era/README.md`.

const PREPROD_MAGIC: u64 = 1;

pub(super) fn preprod_byron_era() -> Vec<Vec<u8>> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/preprod_byron_era/preprod_byron_era.hex");
    std::fs::read_to_string(&p)
        .unwrap_or_else(|e| panic!("{}: {e}", p.display()))
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| hex::decode(l.trim()).expect("hex"))
        .collect()
}

/// A ledger at preprod genesis, seeded through the production
/// `init_fresh_ledger` path as a from-genesis node start seeds it.
fn genesis_ledger(network: &str, magic: u64) -> dugite_ledger::LedgerState {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../config")
        .join(network)
        .join("byron-genesis.json");
    let (genesis, _hash) =
        crate::genesis::ByronGenesis::load_with_hash(&path).expect("byron genesis");
    let utxos: Vec<(Vec<u8>, u64)> = genesis
        .initial_utxos()
        .into_iter()
        .map(|e| (e.address, e.lovelace))
        .collect();
    let k = genesis.security_param();
    let params = dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
    let config = super::Node::build_genesis_config(
        None,
        None,
        magic,
        10 * k,
        genesis.slot_duration_ms(),
        None,
        std::collections::BTreeMap::new(),
    )
    .unwrap();
    super::Node::init_fresh_ledger(
        &params,
        &params,
        None,
        &config,
        &utxos,
        Some(&genesis),
        &Default::default(),
    )
}

pub(super) async fn preprod_harness() -> Harness {
    let genesis = Hash32::from_hex(PREPROD_BYRON_GENESIS_HASH).unwrap();
    let mut h = Harness::new_with_byron_genesis(PV, genesis).await;
    h.node.byron_epoch_length = 21_600;
    *h.node.ledger_state.write().await = genesis_ledger("preprod", PREPROD_MAGIC);
    h
}

/// GREEN, the Byron surface the check newly gates: the genesis EBB at `Origin`
/// (number 0), the first main block after it (1), every main block through
/// number 45, each delivered through `apply_fetched_block` with the check on and
/// applied in `ValidateAll`. Then the Byron-to-Shelley step: with the real
/// ledger tip at number 45, the first Shelley block must be 46.
#[tokio::test(flavor = "multi_thread")]
async fn the_whole_preprod_byron_era_passes_through_the_node_with_the_check_on() {
    let mut h = preprod_harness().await;
    let raw = preprod_byron_era();
    assert_eq!(raw.len(), 46);
    let mut last = Hash32::ZERO;
    for (i, cbor) in raw.iter().enumerate() {
        let block = h.decode(cbor).expect("decodes");
        assert_eq!(block.block_number().0, i as u64);
        assert_eq!(block.is_byron_ebb(), i == 0, "only block 0 is an EBB");
        // The check itself, as the live path runs it, accepts the honest block.
        h.node
            .validate_peer_header_full(&block)
            .await
            .unwrap_or_else(|e| panic!("honest block {i} refused: {e}"));
        let b = h.deliver(cbor).await;
        assert_eq!(
            h.ledger_tip_point().await,
            Point::Specific(b.slot(), *b.hash()),
            "block {i} applied"
        );
        last = *b.hash();
    }
    let tip_block_no = h.node.ledger_state.read().await.tip.block_number.0;
    assert_eq!(tip_block_no, 45);

    // Byron -> Shelley: HFC `succ` across the era change. Position p is wire
    // number p - 1, so 47 is the successor 46.
    let mut shelley = Vec::new();
    for position in [47u64, 46, 48] {
        let cbor = h.forge_at(Era::Conway, PV, 84_243, position, last).await;
        shelley.push(h.decode(&cbor).expect("decodes"));
    }
    let ls = h.node.ledger_state.read().await;
    ls.check_block_no(&shelley[0], false)
        .expect("46 follows 45");
    for (bad, actual) in [(&shelley[1], 45), (&shelley[2], 47)] {
        match ls.check_block_no(bad, false) {
            Err(dugite_ledger::state::LedgerError::UnexpectedBlockNo {
                expected,
                actual: a,
            }) => {
                assert_eq!((expected, a), (46, actual));
            }
            other => panic!("expected UnexpectedBlockNo, got {other:?}"),
        }
    }
}

/// RED when the check is off: real Byron blocks whose number is wrong are
/// refused by the node's header validation, with the exact expectation Haskell
/// derives: the genesis EBB must be 0, a main block after the tip main block
/// +1, and the main block after the EBB the EBB's number + 1.
#[tokio::test(flavor = "multi_thread")]
async fn real_byron_blocks_with_the_wrong_number_are_refused() {
    let mut h = preprod_harness().await;
    let raw = preprod_byron_era();
    let refused = |r: Result<(), dugite_consensus::ConsensusError>| match r {
        Err(dugite_consensus::ConsensusError::UnexpectedBlockNo { expected, actual }) => {
            (expected, actual)
        }
        other => panic!("expected UnexpectedBlockNo, got {other:?}"),
    };

    // The genesis EBB at Origin must be 0.
    let mut ebb = h.decode(&raw[0]).expect("decodes");
    ebb.header.block_number = dugite_primitives::time::BlockNo(1);
    assert_eq!(
        refused(h.node.validate_peer_header_full(&ebb).await),
        (0, 1)
    );
    let first = h.deliver(&raw[0]).await;

    // An EBB after an EBB is the successor, not a repeat (`(IsEBB, IsEBB) ->
    // succ b`): the node looks the tip block up to learn that it is an EBB.
    let mut second_ebb = h.decode(&raw[0]).expect("decodes");
    second_ebb.header.prev_hash = *first.hash();
    second_ebb.header.block_number = dugite_primitives::time::BlockNo(1);
    h.node
        .validate_peer_header_full(&second_ebb)
        .await
        .expect("the successor of an EBB, even an EBB");
    for wrong in [0, 2] {
        second_ebb.header.block_number = dugite_primitives::time::BlockNo(wrong);
        assert_eq!(
            refused(h.node.validate_peer_header_full(&second_ebb).await),
            (1, wrong)
        );
    }

    // The first main block after the EBB must be 1: not a repeat, not a skip.
    for wrong in [0, 2, 9] {
        let mut b = h.decode(&raw[1]).expect("decodes");
        b.header.block_number = dugite_primitives::time::BlockNo(wrong);
        assert_eq!(
            refused(h.node.validate_peer_header_full(&b).await),
            (1, wrong)
        );
    }
    h.deliver(&raw[1]).await;

    // Main after main: +1.
    for wrong in [1, 3, 20] {
        let mut b = h.decode(&raw[2]).expect("decodes");
        b.header.block_number = dugite_primitives::time::BlockNo(wrong);
        assert_eq!(
            refused(h.node.validate_peer_header_full(&b).await),
            (2, wrong)
        );
    }
    // The honest block is still accepted.
    h.deliver(&raw[2]).await;
    assert_eq!(h.node.ledger_state.read().await.tip.block_number.0, 2);
}

/// Fork replay and the startup replay can leave the ledger tip elsewhere than a
/// block's parent (a rollback that did not land on the intersection, a skipped
/// block). A block that does not extend the ledger tip is not judged against it:
/// judging it would blame (and blacklist) an honest block.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_that_does_not_extend_the_ledger_tip_is_not_judged_against_it() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let _x = extend(&mut h, a.0 + 1, 2, a.1).await;
    // An honest branch off a: a sibling of x, its child and its grandchild. None
    // extends the ledger tip x, and the grandchild's number (position 4) is wrong
    // for x's successor (position 3) though right for its own parent.
    let (slot, sibling) = h
        .honest_leader_block(Era::Conway, PV, a.0 + 1, a.0 + 200, 2, a.1)
        .await;
    let sibling = h.decode(&sibling).expect("decodes");
    let (_, grandchild) = h
        .honest_leader_block(Era::Conway, PV, slot + 1, slot + 200, 3, *sibling.hash())
        .await;
    let grandchild = h.decode(&grandchild).expect("decodes");
    let (_, great) = h
        .honest_leader_block(Era::Conway, PV, slot + 1, slot + 300, 4, *grandchild.hash())
        .await;
    let great = h.decode(&great).expect("decodes");
    for b in [&sibling, &grandchild, &great] {
        h.node
            .validate_peer_header_full(b)
            .await
            .unwrap_or_else(|e| panic!("a block off the tip must not be judged: {e}"));
    }
}

// ── Mainnet epoch 0 / epoch 1 boundary: the first mid-chain EBB ─────────────────
//
// Provenance: `tests/fixtures/mainnet_byron_epoch_boundary/README.md`. A false reject
// at this boundary would stop every mainnet from-genesis sync at slot 21600.

const MAINNET_MAGIC: u64 = 764_824_073;

fn mainnet_boundary() -> Vec<Vec<u8>> {
    let d = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mainnet_byron_epoch_boundary");
    [
        "1_last_main_block_of_epoch0.cbor",
        "2_epoch1_ebb.cbor",
        "3_first_main_block_of_epoch1.cbor",
    ]
    .iter()
    .map(|n| std::fs::read(d.join(n)).unwrap_or_else(|e| panic!("{n}: {e}")))
    .collect()
}

/// The node's header validation (`validate_peer_header_full`, the live and fork
/// replay path) with the real mainnet ledger positioned at the tip each block
/// extends: block 21586 (a main block), then the EBB (number 21586 again), then
/// the first main block of epoch 1 (21587). The ledger is the genesis ledger
/// seeded by `init_fresh_ledger` with only its tip moved, so the full apply of
/// these blocks (which needs the real delegation and UTxO state of 21586
/// blocks) is not exercised: this drives the node's check, not the apply.
#[tokio::test(flavor = "multi_thread")]
async fn the_mainnet_ebb_passes_the_nodes_header_validation_at_its_tip() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    h.node.byron_epoch_length = 21_600;
    let raw = mainnet_boundary();
    let blocks: Vec<_> = raw.iter().map(|b| h.decode(b).expect("decodes")).collect();
    let tip_block_nos = [21_585u64, 21_586, 21_586];
    let expected_nos = [21_586u64, 21_586, 21_587];
    for i in 0..3 {
        let mut ledger = genesis_ledger("mainnet", MAINNET_MAGIC);
        // A genesis ledger carries a placeholder era until its first block; at
        // block 21586 it has long been Byron.
        ledger.era = Era::Byron;
        // The tip each block extends: its parent's slot, hash and number.
        let (parent_slot, parent_hash) = match i {
            0 => (21_598, Hash32::from_bytes([0x11; 32])),
            _ => (blocks[i - 1].slot().0, *blocks[i - 1].hash()),
        };
        ledger.tip = dugite_primitives::block::Tip {
            point: Point::Specific(SlotNo(parent_slot), parent_hash),
            block_number: dugite_primitives::time::BlockNo(tip_block_nos[i]),
        };
        let mut block = blocks[i].clone();
        if i == 0 {
            block.header.prev_hash = parent_hash; // the fixture's parent is not in it
        }
        assert_eq!(block.block_number().0, expected_nos[i]);
        *h.node.ledger_state.write().await = ledger;
        h.node
            .validate_peer_header_full(&block)
            .await
            .unwrap_or_else(|e| panic!("honest mainnet block {i} refused: {e}"));

        // The same block with a wrong number is refused, with Haskell's expectation.
        for wrong in [
            expected_nos[i] - 1,
            expected_nos[i] + 1,
            expected_nos[i] + 9,
        ] {
            let mut bad = block.clone();
            bad.header.block_number = dugite_primitives::time::BlockNo(wrong);
            match h.node.validate_peer_header_full(&bad).await {
                Err(dugite_consensus::ConsensusError::UnexpectedBlockNo { expected, actual }) => {
                    assert_eq!((expected, actual), (expected_nos[i], wrong), "block {i}");
                }
                other => panic!("block {i} wrong number {wrong}: {other:?}"),
            }
        }
    }
}

// ── The intersection gap ─────────────────────────────────────────────────────────

/// `seed_peer_headers` anchors the ChainSync client's view of a peer at OUR OWN
/// stored block, read back from the ChainDB with its real number and EBB flag, so
/// the first header after an intersection or a rollback is judged.
#[tokio::test(flavor = "multi_thread")]
async fn the_chainsync_client_is_seeded_from_our_stored_block() {
    use super::sync::{
        roll_back_peer_headers, seed_peer_headers, HeaderFacts, HeaderOrderError, PeerHeaderChain,
    };
    use dugite_network::codec::Point as CodecPoint;

    let mut h = preprod_harness().await;
    let raw = preprod_byron_era();
    let mut stored = Vec::new();
    for cbor in &raw[..5] {
        stored.push(h.deliver(cbor).await);
    }
    let facts = |prev: &dugite_primitives::block::Block, no: u64| HeaderFacts {
        slot: prev.slot().0 + 1,
        hash: [0xCD; 32],
        prev_hash: *prev.hash().as_bytes(),
        block_no: no,
        byron: true,
        byron_ebb: false,
    };
    let point = |b: &dugite_primitives::block::Block| {
        CodecPoint::Specific(b.slot().0, *b.hash().as_bytes())
    };
    let refused = |r: Result<(), HeaderOrderError>| match r {
        Err(HeaderOrderError::BlockNo { expected, actual }) => (expected, actual),
        other => panic!("expected a wrong block number, got {other:?}"),
    };

    // Intersection at our block 3: the peer's first header must be 4. An inflated
    // one disconnects the peer.
    for wrong in [3u64, 5, 99] {
        let mut chain = PeerHeaderChain::new(&[]);
        seed_peer_headers(&mut chain, &h.node.chain_db, &[point(&stored[3])], 21_600).await;
        assert_eq!(
            refused(chain.roll_forward(&facts(&stored[3], wrong))),
            (4, wrong)
        );
        chain
            .roll_forward(&facts(&stored[3], 4))
            .expect("the honest first header");
    }
    // One that extends another block of ours, without a rollback to it.
    let mut chain = PeerHeaderChain::new(&[]);
    let ours: Vec<_> = stored[1..4].iter().map(point).collect();
    seed_peer_headers(&mut chain, &h.node.chain_db, &ours, 21_600).await;
    assert_eq!(
        chain.roll_forward(&HeaderFacts {
            slot: stored[3].slot().0 + 1,
            ..facts(&stored[2], 4)
        }),
        Err(HeaderOrderError::PrevHash {
            expected: Some(*stored[3].hash().as_bytes()),
            actual: *stored[2].hash().as_bytes(),
        })
    );
    // Our block there is read too: a wrong number is refused.
    let db = &h.node.chain_db;
    for not_theirs in [&stored[0], &stored[4]] {
        assert!(!roll_back_peer_headers(&mut chain, db, &point(not_theirs), 21_600).await);
    }
    assert!(roll_back_peer_headers(&mut chain, db, &point(&stored[2]), 21_600).await);
    assert_eq!(refused(chain.roll_forward(&facts(&stored[2], 9))), (3, 9));
    chain
        .roll_forward(&facts(&stored[2], 3))
        .expect("after a rollback to it");

    // The stored genesis EBB seeds as an EBB (flag read from the stored block):
    // a header repeating its number after it is a main block `succ`.
    let mut chain = PeerHeaderChain::new(&[]);
    seed_peer_headers(&mut chain, &h.node.chain_db, &[point(&stored[0])], 21_600).await;
    assert_eq!(refused(chain.roll_forward(&facts(&stored[0], 0))), (1, 0));

    // A point we do not hold: the number of the next header is left unjudged.
    let mut chain = PeerHeaderChain::new(&[]);
    seed_peer_headers(
        &mut chain,
        &h.node.chain_db,
        &[CodecPoint::Specific(77, [0x77; 32])],
        21_600,
    )
    .await;
    let mut f = facts(&stored[3], 99);
    f.prev_hash = [0x77; 32];
    f.slot = 78;
    chain
        .roll_forward(&f)
        .expect("lookup failed: left unjudged");

    // Origin: the first header must be 0.
    let mut chain = PeerHeaderChain::new(&[]);
    seed_peer_headers(&mut chain, &h.node.chain_db, &[CodecPoint::Origin], 21_600).await;
    let mut first = facts(&stored[0], 1);
    first.prev_hash = [0u8; 32];
    assert_eq!(refused(chain.roll_forward(&first)), (0, 1));
}

/// The block-number check reads the ledger tip's number, so every path that
/// moves the ledger tip must leave there the number of the tip block's own
/// header (Haskell's `annTipBlockNo` is `blockNo hdr`, `getAnnTip`). A wrong
/// number there refuses the next honest block as `UnexpectedBlockNo` and the
/// node stops following the chain.
///
/// The path here: a fork switch that rolls the ledger back through the
/// LedgerSeq (the ledger is AHEAD of the intersection), replays a valid block
/// and then fails on a ledger-invalid one. Chain A-X1-X2-X3 is applied; the
/// fork X2-P-B (B spends a missing input) is longer, so B's arrival switches
/// to it. Wherever the node settles, the tip's number is its block's, and the
/// honest successor of that tip applies.
#[tokio::test(flavor = "multi_thread")]
async fn after_a_failed_fork_replay_the_tip_keeps_its_blocks_number_and_the_chain_goes_on() {
    use super::body_binding_tests::{forge_with, missing_input_spend};

    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let x1 = extend(&mut h, a.0 + 1, 2, a.1).await;
    let x2 = extend(&mut h, x1.0 + 1, 3, x1.1).await;
    let x3 = extend(&mut h, x2.0 + 1, 4, x2.1).await;
    assert_eq!(h.node.ledger_state.read().await.tip.block_number.0, 3);

    // P: a sibling of x3 (position 4), as long as the selected chain: stored
    // only, so one whose VRF output loses the tiebreak (the lower output wins).
    let x3_cbor = h.node.chain_db.read().await.get_block(&x3.1).unwrap();
    let x3_vrf = vrf_output(&h, &x3_cbor.expect("x3 is stored"));
    let mut from = x3.0 + 1;
    let (p_slot, p_cbor) = loop {
        let (slot, cbor) = h
            .honest_leader_block(Era::Conway, PV, from, x3.0 + 200, 4, x2.1)
            .await;
        if vrf_output(&h, &cbor) > x3_vrf {
            break (slot, cbor);
        }
        from = slot + 1;
    };
    let p = h.deliver(&p_cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        point(x3),
        "P alone does not win"
    );

    // B: P's child (position 5), longer than x3, and invalid for the ledger.
    let (b_slot, _) = h
        .honest_leader_block(Era::Conway, PV, p_slot + 1, p_slot + 200, 5, *p.hash())
        .await;
    let b_cbor = forge_with(&mut h, b_slot, 5, *p.hash(), vec![missing_input_spend()]).await;
    let b = h.deliver(&b_cbor).await;
    assert!(h.is_marked_invalid(b.hash()).await, "B is rejected");

    let tip = h.ledger_tip_point().await;
    assert_ne!(tip, point((b_slot, *b.hash())), "the node is not on B");
    assert_eq!(h.chain_db_tip_point().await, tip);
    let tip_hash = *tip.hash().expect("a block tip");
    let tip_slot = tip.slot().expect("a block tip").0;
    let ledger_no = h.node.ledger_state.read().await.tip.block_number.0;
    let stored = h
        .node
        .chain_db
        .read()
        .await
        .get_block(&tip_hash)
        .unwrap()
        .expect("the tip block is stored");
    assert_eq!(
        h.decode(&stored).unwrap().block_number().0,
        ledger_no,
        "the ledger tip's number is its block's own"
    );

    // The honest successor of wherever it settled applies: wire number
    // `ledger_no + 1`, harness position `ledger_no + 2`.
    let next = extend(&mut h, b_slot + 1, ledger_no + 2, tip_hash).await;
    assert_eq!(h.ledger_tip_point().await, point(next));
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
    assert!(tip_slot < next.0);
}
