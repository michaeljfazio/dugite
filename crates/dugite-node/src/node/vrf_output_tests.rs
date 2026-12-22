//! A header whose certified VRF output does not come from its own proof is
//! refused, whatever the length of the output, at every place a header is
//! judged (#1914).
//!
//! The VRF output is the one fixed-size crypto field of a header whose length
//! the decoder does not check (Haskell reads a plain `ByteString`,
//! `OutputVRF <$> decCBOR`), so a pool can sign a header with an EMPTY one. It
//! is refused by `verifyCertified`, `output == certifiedOutput`
//! (cardano-crypto-class `VRF/Class.hs` L359-369): `VRFKeyBadProof` in Praos
//! (ouroboros-consensus 5.5.0.0 `Protocol/Praos.hs` L593-598), and
//! `VRFKeyBadNonce` / `VRFKeyBadLeaderValue` in TPraos (cardano-ledger
//! 95b369053f `TPraos/Rules/Overlay.hs`, `vrfChecks`).
//!
//! Every block here is signed with the harness pool's real cold, VRF and KES
//! keys and has valid VRF proofs; only the certified output is not the proof's.

use dugite_consensus::praos::{ConsensusError, OuroborosPraos, ValidationMode};
use dugite_primitives::block::{
    Block, BlockHeader, HeaderProtocol, OperationalCert, Point, ProtocolVersion, VrfOutput,
};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use minicbor::data::Tag;

use super::connection_lifecycle::PeerFailureKind;
use super::era_tag_tests::{wire_block_no, Harness, EPOCH_LENGTH};

/// Every Shelley+ era on a public network: era, protocol major, storage tag.
const TPRAOS: [(Era, u64, u8); 4] = [
    (Era::Shelley, 2, 2),
    (Era::Allegra, 3, 3),
    (Era::Mary, 4, 4),
    (Era::Alonzo, 6, 5),
];
const PRAOS: [(Era, u64, u8); 2] = [(Era::Babbage, 8, 6), (Era::Conway, 10, 7)];

fn eras() -> impl Iterator<Item = (Era, u64, u8)> {
    TPRAOS.into_iter().chain(PRAOS)
}

fn point(p: (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(p.0), p.1)
}

/// The storage bytes of an empty block at `slot`, its header changed by `edit`
/// and THEN signed with the pool's KES key, so the signature covers the edit.
pub(super) async fn signed_block(
    h: &Harness,
    (era, pv, tag): (Era, u64, u8),
    slot: u64,
    block_no: u64,
    prev_hash: Hash32,
    edit: impl FnOnce(&mut BlockHeader),
) -> Vec<u8> {
    let nonce = h.node.ledger_state.read().await.epoch_nonce_for_slot(slot);
    let tpraos = era < Era::Babbage;
    let prove = |seed: &[u8]| {
        let (proof, output) =
            dugite_crypto::vrf::generate_vrf_proof(&h.creds.vrf_skey, seed).expect("vrf");
        (proof.to_vec(), output.to_vec())
    };
    let at = SlotNo(slot);
    let (proof, output) = if tpraos {
        prove(&dugite_consensus::slot_leader::tpraos_leader_vrf_input(
            &nonce, at,
        ))
    } else {
        prove(&dugite_consensus::slot_leader::vrf_input(&nonce, at))
    };
    let (nonce_vrf_proof, nonce_vrf_output) = if tpraos {
        prove(&dugite_consensus::slot_leader::tpraos_nonce_vrf_input(
            &nonce, at,
        ))
    } else {
        (vec![], vec![])
    };

    // The empty body's segments: transactions, witnesses, auxiliary data, and
    // from Alonzo on the invalid-transaction indices.
    let segments: &[&[u8]] = if era < Era::Alonzo {
        &[&[0x80], &[0x80], &[0xa0]]
    } else {
        &[&[0x80], &[0x80], &[0xa0], &[0x80]]
    };
    let mut header = BlockHeader {
        header_hash: Hash32::ZERO,
        prev_hash,
        issuer_vkey: h.creds.cold_vkey.clone(),
        vrf_vkey: h.creds.vrf_vkey.to_vec(),
        vrf_result: VrfOutput { output, proof },
        block_number: wire_block_no(block_no),
        slot: at,
        epoch_nonce: nonce,
        body_size: segments.len() as u64,
        body_hash: dugite_consensus::praos::compute_block_body_hash(segments),
        operational_cert: OperationalCert {
            hot_vkey: h.creds.kes_vkey.clone(),
            sequence_number: h.creds.opcert_sequence,
            kes_period: h.creds.opcert_kes_period,
            sigma: h.creds.opcert_sigma.clone(),
        },
        protocol_version: ProtocolVersion {
            major: pv,
            minor: 0,
        },
        kes_signature: vec![],
        nonce_vrf_output,
        nonce_vrf_proof,
        header_protocol: if tpraos {
            HeaderProtocol::TPraos
        } else {
            HeaderProtocol::Praos
        },
        prev_nonce: None,
    };
    edit(&mut header);

    let body = dugite_serialization::encode_header_body_for_kes(&header);
    let (signature, period) =
        dugite_crypto::kes::kes_sign_bytes(&h.creds.kes_skey, &body).expect("kes");
    assert_eq!(period, 0, "the harness slots are all in KES period 0");

    let mut out = vec![0x82, tag, 0x81 + segments.len() as u8, 0x82];
    out.extend(body);
    let mut sig = minicbor::Encoder::new(Vec::new());
    sig.bytes(&signature).unwrap();
    out.extend(sig.into_writer());
    for segment in segments {
        out.extend_from_slice(segment);
    }
    out
}

/// The first slot after `after` where the pool did (`won`) or did not win, as a
/// STRICT node judges the honest header; the losing one must be refused for the
/// leader threshold and nothing else.
async fn slot_where(
    h: &mut Harness,
    era: (Era, u64, u8),
    after: u64,
    block_no: u64,
    prev: Hash32,
    won: bool,
) -> u64 {
    for slot in after + 1..after + 400 {
        let cbor = signed_block(h, era, slot, block_no, prev, |_| {}).await;
        let block = h.decode(&cbor).expect("the honest block decodes");
        match h.validate_strict(&block).await {
            Ok(()) if won => return slot,
            Ok(()) => {}
            Err(e) => {
                let e = e.to_string();
                assert!(e.contains("VRF leader eligibility"), "{era:?} {slot}: {e}");
                if !won {
                    return slot;
                }
            }
        }
    }
    panic!("no such slot");
}

/// A strict node of `era` whose ledger and chain are at one honest block.
async fn strict_node(era: (Era, u64, u8)) -> (Harness, (u64, Hash32)) {
    let mut h = Harness::new(era.1).await;
    h.node.consensus.set_strict_verification(true);
    let slot = slot_where(&mut h, era, 0, 1, Hash32::ZERO, true).await;
    let cbor = signed_block(&h, era, slot, 1, Hash32::ZERO, |_| {}).await;
    let first = h.deliver(&cbor).await;
    let tip = (slot, *first.hash());
    assert_eq!(h.ledger_tip_point().await, point(tip), "{era:?}: bootstrap");
    assert_eq!(h.ledger_era().await, era.0);
    (h, tip)
}

/// What a certified output that is not the proof's can look like.
const BAD_LENGTHS: [usize; 6] = [0, 1, 32, 63, 64, 65];

/// Every case that was accepted, so one run lists them all.
#[derive(Default)]
struct Accepted(Vec<String>);

impl Accepted {
    /// `result` must be a refusal, and one that is about the VRF output.
    fn judge(&mut self, what: String, result: Result<(), ConsensusError>) {
        match result {
            Ok(()) => self.0.push(what),
            Err(ConsensusError::MalformedHeaderField { field, .. })
                if ["vrf_result.output", "nonce_vrf_output"].contains(&field) => {}
            Err(ConsensusError::InvalidBlock(m)) if m.contains("VRF output mismatch") => {}
            Err(e) => panic!("{what}: refused for another reason: {e}"),
        }
    }

    fn assert_none(self) {
        assert!(self.0.is_empty(), "ACCEPTED:\n{}", self.0.join("\n"));
    }
}

/// Deliver `cbor` as a fetched peer block and require what cardano-node does
/// with it: not applied, not selected, its hash recorded invalid, the peer that
/// served it punished. A block that was applied goes on `accepted`.
async fn judge_apply(
    h: &mut Harness,
    accepted: &mut Accepted,
    what: String,
    tip: (u64, Hash32),
    cbor: &[u8],
) {
    let bad = h.deliver(cbor).await;
    if h.ledger_tip_point().await == Point::Specific(bad.slot(), *bad.hash()) {
        accepted.0.push(format!("{what}: applied to the ledger"));
        return;
    }
    assert_eq!(h.ledger_tip_point().await, point(tip), "{what}");
    assert_eq!(h.chain_db_tip_point().await, point(tip), "{what}: selected");
    assert!(h.is_marked_invalid(bad.hash()).await, "{what}: not invalid");
    let (_, kind) = h.peer_rx.try_recv().expect("the peer is reported");
    assert_eq!(
        kind,
        PeerFailureKind::ProtocolFault(super::peer_connection::ConnectionNumber::NONE),
        "{what}"
    );
}

/// The attack: a registered pool signs a block for a slot it did NOT win, with
/// an empty leader output, in every era, through block apply.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_for_a_lost_slot_with_an_empty_leader_output_is_not_applied() {
    let mut accepted = Accepted::default();
    for era in eras() {
        let (mut h, tip) = strict_node(era).await;
        let lost = slot_where(&mut h, era, tip.0, 2, tip.1, false).await;
        let cbor = signed_block(&h, era, lost, 2, tip.1, |hd| {
            hd.vrf_result.output = vec![];
        })
        .await;
        let what = format!("{:?} slot {lost}", era.0);
        judge_apply(&mut h, &mut accepted, what, tip, &cbor).await;
    }
    accepted.assert_none();
}

/// The same for the TPraos nonce certificate, on a slot the pool DID win: its
/// output feeds the epoch nonce, so it must be the proof's.
#[tokio::test(flavor = "multi_thread")]
async fn a_tpraos_block_with_an_empty_nonce_output_is_not_applied() {
    let mut accepted = Accepted::default();
    for era in TPRAOS {
        let (mut h, tip) = strict_node(era).await;
        let won = slot_where(&mut h, era, tip.0, 2, tip.1, true).await;
        let cbor = signed_block(&h, era, won, 2, tip.1, |hd| {
            hd.nonce_vrf_output = vec![];
        })
        .await;
        let what = format!("{:?} slot {won}", era.0);
        judge_apply(&mut h, &mut accepted, what, tip, &cbor).await;
    }
    accepted.assert_none();
}

/// `block`'s header with the epoch nonce the node injects.
async fn header_with_nonce(h: &Harness, block: &Block) -> BlockHeader {
    let mut header = block.header.clone();
    header.epoch_nonce = h
        .node
        .ledger_state
        .read()
        .await
        .epoch_nonce_for_slot(block.slot().0);
    header
}

/// Every validation entry point, every era, both certificates, every length.
#[tokio::test(flavor = "multi_thread")]
async fn no_entry_point_accepts_an_output_that_is_not_the_proofs() {
    type Edit = fn(&mut BlockHeader, Vec<u8>);
    let leader: Edit = |hd, out| hd.vrf_result.output = out;
    let nonce: Edit = |hd, out| hd.nonce_vrf_output = out;
    let mut accepted = Accepted::default();
    for era in eras() {
        let (mut h, tip) = strict_node(era).await;
        let slot = slot_where(&mut h, era, tip.0, 2, tip.1, true).await;
        let mut edits = vec![("leader", leader)];
        if era.0 < Era::Babbage {
            edits.push(("nonce", nonce));
        }
        for (cert, edit) in edits {
            for len in BAD_LENGTHS {
                let cbor = signed_block(&h, era, slot, 2, tip.1, |hd| edit(hd, vec![7; len])).await;
                let block = h.decode(&cbor).expect("decodes, as in Haskell");
                let what = |entry: &str| format!("{:?} {cert} output of {len}: {entry}", era.0);

                accepted.judge(what("live"), h.validate_strict(&block).await);
                {
                    let ls = h.node.ledger_state.read().await;
                    accepted.judge(
                        what("stored"),
                        h.node.validate_stored_header(&ls, &block, false),
                    );
                }
                let header = header_with_nonce(&h, &block).await;
                accepted.judge(
                    what("validate_header"),
                    h.node.consensus.validate_header(
                        &header,
                        header.slot,
                        ValidationMode::Full,
                        None,
                    ),
                );
                accepted.judge(
                    what("static"),
                    OuroborosPraos::verify_header_crypto(
                        &h.node.consensus.crypto_params(),
                        &header,
                    ),
                );
            }
        }
    }
    accepted.assert_none();
}

/// The honest header passes each of those entry points: the refusals above are
/// about the output and not about how the test calls them.
#[tokio::test(flavor = "multi_thread")]
async fn every_entry_point_accepts_the_honest_header() {
    for era in eras() {
        let (mut h, tip) = strict_node(era).await;
        let slot = slot_where(&mut h, era, tip.0, 2, tip.1, true).await;
        let cbor = signed_block(&h, era, slot, 2, tip.1, |_| {}).await;
        let block = h.decode(&cbor).expect("decodes");
        h.validate_strict(&block).await.expect("live");
        {
            let ls = h.node.ledger_state.read().await;
            h.node
                .validate_stored_header(&ls, &block, false)
                .expect("stored");
        }
        let header = header_with_nonce(&h, &block).await;
        h.node
            .consensus
            .validate_header(&header, header.slot, ValidationMode::Full, None)
            .expect("validate_header");
        OuroborosPraos::verify_header_crypto(&h.node.consensus.crypto_params(), &header)
            .expect("static");
        h.deliver(&cbor).await;
        assert_eq!(h.ledger_tip_point().await, point((slot, *block.hash())));
    }
}

/// The header of a storage block as ChainSync carries it: `[6, #6.24(bytes)]`.
pub(super) fn conway_wire_header(cbor: &[u8]) -> Vec<u8> {
    let mut d = minicbor::Decoder::new(cbor);
    d.array().unwrap();
    d.u8().unwrap();
    d.array().unwrap();
    let start = d.position();
    d.skip().unwrap();
    let mut wire = minicbor::Encoder::new(Vec::new());
    wire.array(2).unwrap().u8(6).unwrap();
    wire.tag(Tag::new(24)).unwrap();
    wire.bytes(&cbor[start..d.position()]).unwrap();
    wire.into_writer()
}

/// The ChainSync client's own check (`eager_validate_header`), which runs from
/// Conway on: the header of a lost slot with an output of any wrong length ends
/// the session (an `Err` disconnects the peer) instead of being fetched.
///
/// The slots are in epoch 1: the hook skips a header no captured snapshot
/// describes (`Ok(false)`), which is every header of epoch 0. A skip is not an
/// answer here, so it fails the test.
#[tokio::test(flavor = "multi_thread")]
async fn chainsync_refuses_a_header_for_a_lost_slot_with_a_wrong_sized_output() {
    let era = PRAOS[1];
    let (mut h, tip) = strict_node(era).await;
    let end_of_epoch_0 = EPOCH_LENGTH - 1;
    let won = slot_where(&mut h, era, end_of_epoch_0, 2, tip.1, true).await;
    let lost = slot_where(&mut h, era, end_of_epoch_0, 2, tip.1, false).await;
    let view = super::ledger_view::LedgerView::from_state(&*h.node.ledger_state.read().await);
    let judge = |slot: u64, cbor: &[u8]| -> Result<(), ConsensusError> {
        let judged = super::sync::eager_validate_header(
            &"127.0.0.1:3001".parse().unwrap(),
            &conway_wire_header(cbor),
            slot,
            &h.node.consensus,
            &view,
            &mut Default::default(),
        )?;
        assert!(judged, "slot {slot}: the hook skipped the header");
        Ok(())
    };

    let honest = signed_block(&h, era, won, 2, tip.1, |_| {}).await;
    judge(won, &honest).expect("control: the honest header of a won slot passes");
    let honest = signed_block(&h, era, lost, 2, tip.1, |_| {}).await;
    let refused = judge(lost, &honest).expect_err("control: a lost slot is refused");
    assert!(refused.to_string().contains("VRF leader eligibility"));

    let mut accepted = Accepted::default();
    for len in [0, 1, 32, 63, 65] {
        let cbor = signed_block(&h, era, lost, 2, tip.1, |hd| {
            hd.vrf_result.output = vec![7; len];
        })
        .await;
        accepted.judge(format!("ChainSync, output of {len}"), judge(lost, &cbor));
    }
    accepted.assert_none();
}

/// Haskell's order of errors for a header with several faults. Praos judges the
/// KES signature before the VRF certificate (`updateChainDepState`), TPraos the
/// VRF certificates before the operational certificate (`overlayTransition`),
/// the nonce certificate before the leader's (`vrfChecks`), and both the
/// certificates before the leader threshold.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_error_is_haskells() {
    for era in eras() {
        let tpraos = era.0 < Era::Babbage;
        let (mut h, tip) = strict_node(era).await;
        let lost = slot_where(&mut h, era, tip.0, 2, tip.1, false).await;
        let empty_output = |hd: &mut BlockHeader| hd.vrf_result.output.clear();

        // The certificate, then the threshold.
        let cbor = signed_block(&h, era, lost, 2, tip.1, empty_output).await;
        let mut block = h.decode(&cbor).unwrap();
        let field_of = |r: Result<(), ConsensusError>| match r {
            Err(ConsensusError::MalformedHeaderField { field, .. }) => field.to_string(),
            other => format!("{other:?}"),
        };
        let first = h.validate_strict(&block).await;
        assert_eq!(field_of(first), "vrf_result.output", "{era:?}");

        // With a broken KES signature as well.
        block.header.kes_signature[100] ^= 1;
        let first = h.validate_strict(&block).await;
        if tpraos {
            assert_eq!(field_of(first), "vrf_result.output", "{era:?}");
        } else {
            assert!(
                matches!(first, Err(ConsensusError::InvalidKesSignature)),
                "{era:?}: {first:?}"
            );
        }

        if tpraos {
            let cbor = signed_block(&h, era, lost, 2, tip.1, |hd| {
                hd.vrf_result.output.clear();
                hd.nonce_vrf_output.clear();
            })
            .await;
            let block = h.decode(&cbor).unwrap();
            let first = h.validate_strict(&block).await;
            assert_eq!(field_of(first), "nonce_vrf_output", "{era:?}");
        }
    }
}
