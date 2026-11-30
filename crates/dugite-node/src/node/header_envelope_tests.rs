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

use dugite_ledger::state::FuturePParams;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;

use super::body_size_tick_tests::{candidate_block, node_in_epoch_one, refill_mark};
use super::era_tag_tests::{Harness, EPOCH_LENGTH};

const PV: u64 = 10;

fn header_failures(h: &Harness) -> u64 {
    h.node
        .metrics
        .header_validation_failures_total
        .load(std::sync::atomic::Ordering::Relaxed)
}

/// Make the first block of the NEXT epoch be judged against `new_header_limit`
/// and `new_pv` (what Haskell's `nextEpochPParams` holds), with the current
/// header limit `current_header_limit`.
async fn schedule(h: &Harness, current_header_limit: u64, new_header_limit: u64, new_pv: u64) {
    let mut ls = h.node.ledger_state.write().await;
    ls.epochs.protocol_params.max_block_header_size = current_header_limit;
    let mut next = ls.epochs.protocol_params.clone();
    next.max_block_header_size = new_header_limit;
    next.protocol_version_major = new_pv;
    std::sync::Arc::make_mut(&mut ls.gov.governance).future_pparams =
        FuturePParams::DefinitePParamsUpdate(Box::new(next));
}

/// The header bytes of `cbor` as the envelope counts them.
fn wire_size(h: &Harness, cbor: &[u8]) -> u64 {
    super::block_header_wire_size(&h.decode(cbor).expect("decodes")).expect("a Shelley+ header")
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
