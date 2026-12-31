//! The header-size and `ObsoleteNode` envelope checks on a peer block (#1331).
//!
//! Haskell's `envelopeCheck` (`Shelley/Protocol/EnvelopeChecks.hs:82-91`, ouroboros-
//! consensus 5.4.0.1) is, in this order: `ehvProtVer <= maxpv` (`ObsoleteNode`),
//! `ehvHeaderSize <= ccMaxBHSize` (`HeaderSizeTooLarge`), `ehvBodySize <=
//! ccMaxBBSize` (`BlockSizeTooLarge`). `ehvHeaderSize` is `originalBytesSize hdr`
//! (the received header bytes, never a re-encoding), `ccMaxBHSize` comes from the
//! ticked ledger view of the block's slot, and `maxpv` is a node-configuration
//! constant (the major of `cardanoProtocolVersion`).
//!
//! All of these drive the real path `apply_fetched_block` -> header validation
//! (the envelope) -> ChainDB -> ledger apply with `ValidateAll`.

use dugite_consensus::ConsensusError;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;

use super::body_size_tick_tests::{candidate_block, node_in_epoch_one, refill_mark};
use super::era_tag_tests::{Harness, EPOCH_LENGTH};

const PV: u64 = 10;

/// The envelope's header-size refusal, by kind: `validate_peer_header_full`
/// wraps the envelope's `BlockHeaderTooLarge` as `InvalidBlock("envelope check: ..")`.
fn assert_header_too_large(err: &ConsensusError, size: u64, limit: u64) {
    let expected = ConsensusError::BlockHeaderTooLarge {
        header_size: size,
        max_block_header_size: limit,
    }
    .to_string();
    match err {
        ConsensusError::InvalidBlock(m) if m.contains(&expected) => {}
        other => panic!("expected HeaderSizeTooLarge ({expected}), got {other:?}"),
    }
}

fn header_failures(h: &Harness) -> u64 {
    h.node
        .metrics
        .header_validation_failures_total
        .load(std::sync::atomic::Ordering::Relaxed)
}

/// Make the next boundary enact `new_header_limit` (a `ParameterChange`) or, when it differs
/// from the current one, protocol version `new_pv` (a `HardForkInitiation`), with the current
/// header limit `current_header_limit`. The first block of the next epoch is judged against the
/// result (Haskell's `nextEpochPParams`), and the ledger it applies to adopts it.
async fn schedule(h: &Harness, current_header_limit: u64, new_header_limit: u64, new_pv: u64) {
    use dugite_primitives::transaction::{GovAction, ProtocolParamUpdate};
    let pv = {
        let mut ls = h.node.ledger_state.write().await;
        ls.epochs.protocol_params.max_block_header_size = current_header_limit;
        ls.epochs.protocol_params.protocol_version_major
    };
    let action = if new_pv == pv {
        GovAction::ParameterChange {
            prev_action_id: None,
            protocol_param_update: Box::new(ProtocolParamUpdate {
                max_block_header_size: Some(new_header_limit),
                ..Default::default()
            }),
            policy_hash: None,
        }
    } else {
        assert_eq!(current_header_limit, new_header_limit, "one action");
        GovAction::HardForkInitiation {
            prev_action_id: None,
            protocol_version: (new_pv, 0),
        }
    };
    super::forge_era_tests::enact_at_the_next_boundary(h, action, |next| {
        next.max_block_header_size = new_header_limit;
        if new_pv != pv {
            next.protocol_version_major = new_pv;
            next.protocol_version_minor = 0;
        }
    })
    .await;
}

/// The header limit the ledger holds now.
async fn header_limit(h: &Harness) -> u64 {
    let ls = h.node.ledger_state.read().await;
    ls.epochs.protocol_params.max_block_header_size
}

/// The header bytes of `cbor` as the envelope counts them.
fn wire_size(h: &Harness, cbor: &[u8]) -> u64 {
    super::block_header_wire_size(&h.decode(cbor).expect("decodes"))
        .expect("measurable")
        .expect("a Shelley+ header")
}

/// A header over the NEW limit (the boundary shrinks it) is refused, though the
/// current limit has room: `HeaderSizeTooLarge`, judged by the ticked ledger.
#[tokio::test(flavor = "multi_thread")]
async fn a_header_over_the_ticked_limit_is_refused() {
    let (mut h, tip) = node_in_epoch_one().await;
    refill_mark(&h).await;
    let (_slot, cbor, _) = candidate_block(&mut h, tip.1, 2 * EPOCH_LENGTH).await;
    let size = wire_size(&h, &cbor);
    schedule(&h, size + 100, size - 1, PV).await;

    let block = h.decode(&cbor).unwrap();
    let err = h
        .node
        .validate_peer_header_full(&block)
        .await
        .expect_err("the envelope refuses it");
    assert_header_too_large(&err, size, size - 1);

    let before = header_failures(&h);
    h.deliver(&cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(tip.0), tip.1),
        "a block whose header is over the ticked limit does not apply"
    );
    assert_eq!(header_failures(&h), before + 1, "the envelope refused it");
}

/// A header exactly AT the new limit applies (`<=`), though the current limit
/// is one byte too small.
#[tokio::test(flavor = "multi_thread")]
async fn a_header_at_the_ticked_limit_is_admitted() {
    let (mut h, tip) = node_in_epoch_one().await;
    refill_mark(&h).await;
    let (slot, cbor, _) = candidate_block(&mut h, tip.1, 2 * EPOCH_LENGTH).await;
    let size = wire_size(&h, &cbor);
    schedule(&h, size - 1, size, PV).await;

    let b = h.deliver(&cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(slot), *b.hash()),
        "judged by the NEW limit, which the header exactly meets"
    );
    assert_eq!(header_limit(&h).await, size, "the boundary enacted it");
}

/// What is counted is the header as RECEIVED, not a re-encoding. The same
/// header with its outer array head written non-canonically (`98 02` for
/// `82`) is one byte longer on the wire; the KES signature covers only the
/// header body, so the copy is otherwise valid. At a limit equal to the
/// canonical size the canonical block is admitted and the longer copy is not.
#[tokio::test(flavor = "multi_thread")]
async fn the_header_size_is_the_original_bytes_not_a_re_encoding() {
    let (mut h, tip) = node_in_epoch_one().await;
    refill_mark(&h).await;
    let (slot, canonical, _) = candidate_block(&mut h, tip.1, 2 * EPOCH_LENGTH).await;
    let size = wire_size(&h, &canonical);
    let (start, end) =
        dugite_serialization::block_header_span(&canonical).expect("the header span");
    assert_eq!(end - start, size as usize);
    assert_eq!(canonical[start], 0x82, "the header is array(2)");
    let mut longer = canonical[..start].to_vec();
    longer.extend_from_slice(&[0x98, 0x02]);
    longer.extend_from_slice(&canonical[start + 1..]);
    assert_eq!(longer.len(), canonical.len() + 1);
    assert_eq!(
        wire_size(&h, &longer),
        size + 1,
        "one byte longer on the wire"
    );

    schedule(&h, size, size, PV).await;
    let err = h
        .node
        .validate_peer_header_full(&h.decode(&longer).unwrap())
        .await
        .expect_err("the envelope refuses the longer copy");
    assert_header_too_large(&err, size + 1, size);
    let before = header_failures(&h);
    h.deliver(&longer).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(tip.0), tip.1),
        "the non-canonical copy is over the limit by the byte it carries"
    );
    assert_eq!(header_failures(&h), before + 1);

    let b = h.deliver(&canonical).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(slot), *b.hash()),
        "the canonical block at the limit applies"
    );
    assert_eq!(header_limit(&h).await, size);
}

/// `ObsoleteNode` (Praos): the ledger view's protocol version is the TICKED
/// ledger's. The node's maximum is 10 here; the boundary adopts 11, so the first
/// block of the new epoch is judged by 11 and refused, as Haskell does (the node
/// must be upgraded). A block inside the current epoch (major 10) is not.
#[tokio::test(flavor = "multi_thread")]
async fn a_ticked_protocol_major_past_the_node_maximum_is_refused() {
    let (mut h, tip) = node_in_epoch_one().await;
    refill_mark(&h).await;
    h.node.consensus.max_major_prot_ver = 10;
    // A block inside the ledger's own epoch (1): not obsolete (major 10).
    let (slot1, in_epoch) = h
        .honest_leader_block(Era::Conway, PV, tip.0 + 1, 2 * EPOCH_LENGTH - 1, 3, tip.1)
        .await;
    let (slot2, cbor, _) = candidate_block(&mut h, tip.1, 2 * EPOCH_LENGTH).await;
    assert!(slot1 < 2 * EPOCH_LENGTH && slot2 >= 2 * EPOCH_LENGTH);
    let header = h.decode(&cbor).unwrap().header;
    {
        let ls = h.node.ledger_state.read().await;
        assert_eq!(ls.envelope_protocol_major(&header), 10, "before arming");
    }
    schedule(&h, 1100, 1100, 11).await;
    {
        let ls = h.node.ledger_state.read().await;
        assert_eq!(
            ls.envelope_protocol_major(&header),
            11,
            "the ledger view of the next epoch's first slot is major 11"
        );
    }

    let err = h
        .node
        .validate_peer_header_full(&h.decode(&cbor).unwrap())
        .await
        .expect_err("ObsoleteNode");
    assert!(
        matches!(
            err,
            ConsensusError::ObsoleteNode {
                chain_pv: 11,
                node_max_pv: 10
            }
        ),
        "expected ObsoleteNode {{ 11, 10 }}, got {err:?}"
    );
    let before = header_failures(&h);
    h.deliver(&cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(tip.0), tip.1),
        "the first block of the epoch that adopts major 11 is refused by a node whose maximum is 10"
    );
    assert_eq!(header_failures(&h), before + 1);

    let b = h.deliver(&in_epoch).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(slot1), *b.hash()),
        "a block under the current major 10 is accepted"
    );
}

/// GUARD, green before and after: a Praos header may declare a protocol version
/// AHEAD of the ledger and of the node's maximum (an honest node announcing a
/// fork), and Haskell does not compare it in Praos, so neither may we. A rule
/// that compared it would halt the node exactly when a fork is announced.
#[tokio::test(flavor = "multi_thread")]
async fn a_praos_header_declaring_a_higher_version_is_admitted() {
    let (mut h, tip) = node_in_epoch_one().await;
    refill_mark(&h).await;
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, 13, tip.0 + 1, 2 * EPOCH_LENGTH - 1, 3, tip.1)
        .await;
    let block = h.decode(&cbor).unwrap();
    assert_eq!(
        block.header.protocol_version.major, 13,
        "declares 13 (above the node maximum 11 and the ledger's 10)"
    );
    let b = h.deliver(&cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(slot), *b.hash()),
        "admitted: the ledger's own version is what is compared"
    );
    let _: Hash32 = tip.1;
}

/// TPraos (Shelley to Alonzo): the version compared is the header's own declared
/// one. The test forger cannot write a TPraos header, so this pins the choice
/// of operand: a TPraos header's envelope major is its declared major, a Praos
/// header's is the ledger's.
#[tokio::test(flavor = "multi_thread")]
async fn the_envelope_major_is_the_headers_in_tpraos_and_the_ledgers_in_praos() {
    let (mut h, tip) = node_in_epoch_one().await;
    let (_, cbor) = h
        .honest_leader_block(Era::Conway, 13, tip.0 + 1, 2 * EPOCH_LENGTH - 1, 3, tip.1)
        .await;
    let mut header = h.decode(&cbor).unwrap().header;
    let ls = h.node.ledger_state.read().await;
    assert_eq!(header.protocol_version.major, 13);
    assert_eq!(
        ls.envelope_protocol_major(&header),
        10,
        "Praos: the ledger's"
    );
    header.header_protocol = dugite_primitives::block::HeaderProtocol::TPraos;
    assert_eq!(
        ls.envelope_protocol_major(&header),
        13,
        "TPraos: the header's own"
    );
}

/// FAIL CLOSED: a Shelley-or-later block that HAS bytes but whose header cannot be
/// measured is an error, not a pass. Byron and a block with no bytes at all (built
/// in memory, never received) are not measured.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_whose_header_cannot_be_measured_is_refused() {
    let (mut h, tip) = node_in_epoch_one().await;
    refill_mark(&h).await;
    let (_slot, cbor, _) = candidate_block(&mut h, tip.1, 2 * EPOCH_LENGTH).await;
    let mut block = h.decode(&cbor).unwrap();
    assert!(matches!(super::block_header_wire_size(&block), Ok(Some(_))));

    // Bytes with no header span.
    block.raw_cbor = Some(vec![0x82, 0x07]);
    let err = super::block_header_wire_size(&block).expect_err("cannot be measured");
    assert!(err.contains("cannot be measured"), "{err}");
    let err = h
        .node
        .validate_peer_header_full(&block)
        .await
        .expect_err("a block whose header cannot be measured is refused");
    assert!(
        matches!(&err, ConsensusError::HeaderUnmeasurable(m) if m.contains("cannot be measured")),
        "{err:?}"
    );
    assert!(
        !super::refused::by_the_header_rules(&err),
        "no verdict on the block: it stays stored"
    );

    // Through the real path: the same block arrives on the fetch channel.
    let before = header_failures(&h);
    let fetched = super::connection_lifecycle::FetchedBlock {
        peer: "127.0.0.1:3001".parse().unwrap(),
        connection: super::peer_connection::ConnectionNumber::NONE,
        tip_slot: block.slot().0,
        tip_hash: *block.hash().as_bytes(),
        tip_block_number: block.block_number().0,
        on_its_way: Default::default(),
        block,
    };
    h.tx.send(super::forge_task::ToApply::Fetched(fetched))
        .await
        .expect("channel open");
    let received = h
        .node
        .fetched_blocks_rx
        .as_mut()
        .expect("rx")
        .recv()
        .await
        .expect("block on channel");
    h.node.apply_fetched_block(received.fetched()).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(tip.0), tip.1),
        "the block does not apply"
    );
    let _ = before; // another check on the apply path may also refuse these bytes

    // Byron and an unmeasurable-because-unreceived block are not measured.
    let mut none = h.decode(&cbor).unwrap();
    none.raw_cbor = None;
    assert!(matches!(super::block_header_wire_size(&none), Ok(None)));
    let mut byron = h.decode(&cbor).unwrap();
    byron.header.header_protocol = dugite_primitives::block::HeaderProtocol::Byron;
    assert!(matches!(super::block_header_wire_size(&byron), Ok(None)));
}

/// THE FORK-SWITCH CALL SITE. A competing branch A -> B -> E, whose B is a valid
/// block under the limit in force when it ARRIVES; before E triggers the switch
/// the limit comes down (a `ParameterChange` took effect), so replaying B on the
/// fork switch must refuse it. The replay path (`apply_fork_switch_plan`) calls
/// `validate_peer_header_full` with the stored bytes, so the original header bytes
/// are what is measured there too.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_replay_refuses_a_stored_header_over_the_limit() {
    // The honest headers of this harness measure within a few bytes of each other
    // (the width of the slot and block number varints). Probe that band, then
    // start the real node with the genesis `maxBlockHeaderSize` at the band's
    // top: a genesis value is in every ledger state a rollback restores.
    let (band_min, band_max) = {
        let mut probe = Harness::new(PV).await;
        let mut sizes = Vec::new();
        for (slot, block_no) in [(3u64, 2u64), (30, 3), (60, 2), (99, 3), (150, 2)] {
            let cbor = probe
                .forge_at(Era::Conway, PV, slot, block_no, Hash32::from_bytes([9; 32]))
                .await;
            sizes.push(wire_size(&probe, &cbor));
        }
        (*sizes.iter().min().unwrap(), *sizes.iter().max().unwrap())
    };
    assert!(band_max - band_min < 8, "{band_min}..{band_max}");
    let limit = band_max;
    let mut h = Harness::new_with_genesis(PV, 40, dugite_storage::StorageConfig::default(), |g| {
        let old = "\"maxBlockHeaderSize\": 1100";
        assert!(g.contains(old));
        g.replace(old, &format!("\"maxBlockHeaderSize\": {limit}"))
    })
    .await;
    assert_eq!(
        h.node
            .ledger_state
            .read()
            .await
            .epochs
            .protocol_params
            .max_block_header_size,
        limit
    );
    let a = h.bootstrap(Era::Conway, PV).await;

    // Chain A -> X applied; ledger tip X.
    let (x_slot, x_cbor) = h
        .honest_leader_block(Era::Conway, PV, a.0 + 1, 99, 2, a.1)
        .await;
    let x = h.deliver(&x_cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(x_slot), *x.hash())
    );

    // The competing branch A -> B' -> E. B' is B with its array head written
    // 9 bytes wide (`9b` + 8 bytes): 8 bytes longer than canonical, KES-valid.
    let (b_slot, b_cbor) = h
        .honest_leader_block(Era::Conway, PV, x_slot + 1, 99, 2, a.1)
        .await;
    let (start, _) = dugite_serialization::block_header_span(&b_cbor).expect("span");
    assert_eq!(b_cbor[start], 0x82);
    let mut b_long = b_cbor[..start].to_vec();
    b_long.extend_from_slice(&[0x9b, 0, 0, 0, 0, 0, 0, 0, 2]);
    b_long.extend_from_slice(&b_cbor[start + 1..]);
    let b_size = wire_size(&h, &b_cbor);
    assert!(b_size <= limit, "B is within the limit");
    assert_eq!(wire_size(&h, &b_long), b_size + 8);
    assert!(b_size + 8 > limit, "B' is over it");
    let b_long_block = h.decode(&b_long).unwrap();
    let (_, e_cbor) = h
        .honest_leader_block(
            Era::Conway,
            PV,
            b_slot + 1,
            b_slot + 100,
            3,
            *b_long_block.hash(),
        )
        .await;
    assert!(wire_size(&h, &e_cbor) <= limit, "E is within the limit");

    let before = header_failures(&h);
    // B' (same height as X) and then E (which makes the branch longer and
    // triggers the switch, replaying B' from the stored bytes).
    h.deliver(&b_long).await;
    h.deliver(&e_cbor).await;

    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(x_slot), *x.hash()),
        "the fork through B' is not adopted"
    );
    assert!(
        header_failures(&h) > before,
        "the oversize header was refused"
    );
    assert!(
        h.is_marked_invalid(b_long_block.hash()).await,
        "a header refusal on the fork marks B' invalid"
    );

    // Before the node halts it removes what was refused, and the blocks after it.
    let e = h.decode(&e_cbor).unwrap();
    assert!(h.node.chain_db.read().await.has_block(b_long_block.hash()));
    assert!(h.node.drop_refused_blocks().await);
    let db = h.node.chain_db.read().await;
    assert!(!db.has_block(b_long_block.hash()), "B' is still stored");
    assert!(!db.has_block(e.hash()), "E is still stored");
    assert!(db.has_block(x.hash()), "X stays");
}

/// TPraos through the real path: a REAL Mary block (a TPraos header declaring
/// its own major) reaches `apply_fetched_block`'s header validation. The version
/// compared with the node's maximum is the header's declared major, not the
/// ledger's. The harness ledger is at major 10, so the reported `chain_pv` tells
/// the two operands apart.
#[tokio::test(flavor = "multi_thread")]
async fn a_tpraos_header_is_judged_by_its_own_declared_major() {
    let hex_str = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../dugite-serialization/tests/test_vectors/mary.hex"
    ))
    .expect("the Mary vector");
    let cbor = hex::decode(hex_str.trim()).expect("hex");
    // Its parent stands in for genesis: a block that follows nothing we have is
    // stored but not selected, and only a selected one is applied.
    let parent = dugite_serialization::decode_block_minimal(&cbor)
        .expect("decodes")
        .header
        .prev_hash;
    // The chain starts in Mary: the era is matched before the version
    // (`HardFork/Combinator/Ledger.hs` L395-428).
    let config = crate::config::NodeConfig {
        shelley_genesis_file: Some("shelley-genesis.json".into()),
        network_magic: Some(42),
        byron_genesis_hash: Some(parent.to_hex()),
        test_shelley_hard_fork_at_epoch: Some(0),
        test_allegra_hard_fork_at_epoch: Some(0),
        test_mary_hard_fork_at_epoch: Some(0),
        ..Default::default()
    };
    let storage = dugite_storage::StorageConfig::default();
    let mut h = Harness::new_with_config(PV, 40, storage, |g| g, |_| config).await;
    // A real mid-chain Mary block offered to a fresh node (ledger at `Origin`)
    // fails the envelope's block-number check first (`validateEnvelope` runs
    // `UnexpectedBlockNo` before anything else, so the order is Haskell's).
    // This test is about the protocol-version operand, so it steps past that
    // check, as `era_tag_tests` does.
    h.node.skip_block_no_check_for_test = true;
    let block = h.decode(&cbor).expect("decodes");
    assert_eq!(
        block.header.header_protocol,
        dugite_primitives::block::HeaderProtocol::TPraos
    );
    let declared = block.header.protocol_version.major;
    assert!(declared < 10, "declares {declared}, the ledger is at 10");

    // The node's maximum is below the declared major: ObsoleteNode on the
    // HEADER's version.
    h.node.consensus.max_major_prot_ver = declared - 1;
    let err = h
        .node
        .validate_peer_header_full(&block)
        .await
        .expect_err("a header above the node maximum");
    assert!(
        matches!(
            err,
            ConsensusError::ObsoleteNode { chain_pv, node_max_pv }
                if chain_pv == declared && node_max_pv == declared - 1
        ),
        "expected ObsoleteNode {{ {declared}, {} }}, got {err:?}",
        declared - 1
    );

    // Through apply_fetched_block: refused, not applied.
    let before = header_failures(&h);
    let fetched = super::connection_lifecycle::FetchedBlock {
        peer: "127.0.0.1:3001".parse().unwrap(),
        connection: super::peer_connection::ConnectionNumber::NONE,
        tip_slot: block.slot().0,
        tip_hash: *block.hash().as_bytes(),
        tip_block_number: block.block_number().0,
        on_its_way: Default::default(),
        block: block.clone(),
    };
    h.tx.send(super::forge_task::ToApply::Fetched(fetched))
        .await
        .expect("channel open");
    let received = h
        .node
        .fetched_blocks_rx
        .as_mut()
        .expect("rx")
        .recv()
        .await
        .expect("block on channel");
    h.node.apply_fetched_block(received.fetched()).await;
    assert_eq!(header_failures(&h), before + 1);
    assert_eq!(h.ledger_tip_point().await, Point::Origin, "nothing applied");

    // Control: with the node's maximum at the declared major the same real
    // header passes (its declared major is not above the maximum).
    h.node.consensus.max_major_prot_ver = declared;
    h.node
        .validate_peer_header_full(&block)
        .await
        .expect("a real header whose major equals the node maximum");
}
