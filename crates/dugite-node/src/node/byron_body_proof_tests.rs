//! The Byron header <-> body proof, on REAL chain blocks, through the real
//! block-apply path.
//!
//! cardano-ledger `Cardano.Chain.Block.Validation::validateHeaderMatchesBody`
//! (reached from `updateBody` under `whenBlockValidation`) and, at BlockFetch
//! time, `Cardano.Chain.Byron.API.Common::abobMatchesBody` (ouroboros-consensus
//! `Byron.Ledger.Block`'s `blockMatchesHeader`).
//!
//! `dugite-serialization/tests/fixtures/byron_blocks/preprod_byron_era.hex` is
//! the ENTIRE preprod Byron era: the epoch-0 boundary block (EBB) plus 45
//! signed main blocks, fetched from a public preprod relay (provenance in the
//! README beside it). The ledger is seeded from
//! `config/preprod/byron-genesis.json` through `Node::init_fresh_ledger`, as a
//! from-genesis node start seeds it, and every block is applied in
//! `ValidateAll` mode: block signature, delegation, update and UTxO rules all
//! live.

use dugite_ledger::state::LedgerError;
use dugite_ledger::{BlockValidationMode, LedgerState};
use dugite_primitives::block::Block;
use dugite_primitives::protocol_params::ProtocolParameters;

use crate::genesis::ByronGenesis;

pub(super) const PREPROD_MAGIC: u64 = 1;
const MAINNET_MAGIC: u64 = 764_824_073;

fn fixture(name: &str) -> String {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../dugite-serialization/tests/fixtures/byron_blocks")
        .join(name);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// The whole preprod Byron era as raw CBOR, in chain order.
pub(super) fn preprod_byron_era() -> Vec<Vec<u8>> {
    fixture("preprod_byron_era.hex")
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| hex::decode(l.trim()).expect("hex"))
        .collect()
}

/// A ledger at genesis for `network` ("preprod" / "mainnet"), seeded through
/// the production `init_fresh_ledger` path.
pub(super) fn genesis_ledger(network: &str, magic: u64) -> LedgerState {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../config")
        .join(network)
        .join("byron-genesis.json");
    let (genesis, _hash) = ByronGenesis::load_with_hash(&path).expect("byron genesis");
    let utxos: Vec<(Vec<u8>, u64)> = genesis
        .initial_utxos()
        .into_iter()
        .map(|e| (e.address, e.lovelace))
        .collect();
    let k = genesis.security_param();
    let params = ProtocolParameters::mainnet_defaults();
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

pub(super) fn decode(raw: &[u8]) -> Block {
    dugite_serialization::decode_block_with_byron_epoch_length(raw, 21_600)
        .expect("Byron block decodes")
}

/// First occurrence of `needle` in `hay`.
fn find(hay: &[u8], needle: &[u8]) -> usize {
    hay.windows(needle.len())
        .position(|w| w == needle)
        .expect("span present")
}

/// Apply `blocks[..idx]` honestly, then `last`, all in `ValidateAll`.
fn apply_prefix_then(blocks: &[Block], idx: usize, last: &Block) -> Result<(), LedgerError> {
    let mut ledger = genesis_ledger("preprod", PREPROD_MAGIC);
    for (i, b) in blocks[..idx].iter().enumerate() {
        ledger
            .apply_block(b, BlockValidationMode::ValidateAll)
            .unwrap_or_else(|e| panic!("honest block {i} rejected: {e}"));
    }
    ledger.apply_block(last, BlockValidationMode::ValidateAll)
}

/// GREEN: the entire real preprod Byron era, EBB first, applies from genesis in
/// `ValidateAll` with the body-proof check live, and every main block's header
/// proof equals the proof recovered from its body.
#[test]
fn whole_preprod_byron_era_applies_validate_all_from_genesis() {
    let raw = preprod_byron_era();
    assert_eq!(raw.len(), 46, "fixture is the whole preprod Byron era");
    let blocks: Vec<Block> = raw.iter().map(|b| decode(b)).collect();
    assert!(
        blocks[0].byron.is_none(),
        "block 0 is the epoch-0 boundary block: no body, no proof"
    );
    let mut ledger = genesis_ledger("preprod", PREPROD_MAGIC);
    let mut main = 0;
    for (i, block) in blocks.iter().enumerate() {
        if let Some(aux) = block.byron.as_ref() {
            main += 1;
            assert_eq!(
                aux.claimed_body_proof.as_ref(),
                Some(&aux.recovered_body_proof),
                "block {i}: header proof must equal the proof recovered from its body"
            );
        }
        ledger
            .apply_block(block, BlockValidationMode::ValidateAll)
            .unwrap_or_else(|e| panic!("block {i} (slot {}) rejected: {e}", block.slot().0));
    }
    assert_eq!(main, 45);
}

/// RED when the delegation payload under an honest header is changed: block 1's
/// empty `dlgPayload` becomes a one-certificate payload that decodes fine.
#[test]
fn changed_delegation_payload_is_rejected_at_apply() {
    let raw = preprod_byron_era();
    let blocks: Vec<Block> = raw.iter().map(|b| decode(b)).collect();
    let honest = &raw[1];

    // The body ends `... 9f ff | 82 80 9f ff | 81 a0`: the empty indefinite
    // dlg payload, the empty update payload `[[], []]`, then `extra`.
    let tail = [0x9fu8, 0xff, 0x82, 0x80, 0x9f, 0xff, 0x81, 0xa0];
    assert_eq!(&honest[honest.len() - tail.len()..], &tail);
    let at = honest.len() - 6; // start of the update payload
    let mut cert = vec![0x9f, 0x84, 0x00]; // 9f [ [epoch 0,
    for _ in 0..3 {
        cert.extend([0x58, 0x40]); // bytes(64) x3: issuer, delegate, sig
        cert.extend([0x11u8; 64]);
    }
    cert.push(0xff); // the payload list is indefinite (`decodeListWith`)
    let mut tampered = honest[..at - 2].to_vec();
    tampered.extend(cert);
    tampered.extend_from_slice(&honest[at..]);
    let bad = decode(&tampered);
    assert_eq!(bad.byron.as_ref().unwrap().dlg_certs.len(), 1);

    match apply_prefix_then(&blocks, 1, &bad) {
        Err(LedgerError::ByronBodyProofMismatch { part, .. }) => {
            assert_eq!(part, "DelegationProofValidationError")
        }
        other => panic!("expected the delegation proof error, got {other:?}"),
    }
    // The honest block is accepted by the same path.
    apply_prefix_then(&blocks, 1, &blocks[1]).expect("honest block 1 applies");
}

/// RED when the update payload under an honest header is changed: one byte of
/// block 2's first vote signature.
#[test]
fn changed_update_payload_is_rejected_at_apply() {
    let raw = preprod_byron_era();
    let blocks: Vec<Block> = raw.iter().map(|b| decode(b)).collect();
    let honest = &raw[2];
    let sig = &blocks[2].byron.as_ref().unwrap().upd_votes[0].signature;
    let at = find(honest, sig);
    let mut tampered = honest.clone();
    tampered[at] ^= 0x01;
    let bad = decode(&tampered);

    match apply_prefix_then(&blocks, 2, &bad) {
        Err(LedgerError::ByronBodyProofMismatch { part, .. }) => {
            assert_eq!(part, "UpdateProofValidationError")
        }
        other => panic!("expected the update proof error, got {other:?}"),
    }
    apply_prefix_then(&blocks, 2, &blocks[2]).expect("honest block 2 applies");
}

/// RED when a transaction is swapped under an honest header. Real mainnet
/// Byron blocks (pallas test data, provenance in the README): the same block
/// with one byte of its first input's transaction id changed. The proof check
/// runs before any state rule, so against the mainnet genesis ledger the
/// honest block fails LATER (its inputs are not in the genesis UTxO) while the
/// tampered one fails on the proof.
#[test]
fn swapped_transaction_is_rejected_at_apply() {
    for name in [
        "pallas_byron2.hex",
        "pallas_byron4.hex",
        "pallas_byron7.hex",
    ] {
        let honest = hex::decode(fixture(name).trim()).unwrap();
        let block = dugite_serialization::decode_block(&honest).expect("decodes");
        let tx = &block.transactions[0];
        let at = find(&honest, tx.body.inputs[0].transaction_id.as_bytes());
        let mut tampered = honest.clone();
        tampered[at] ^= 0x01;
        let bad = dugite_serialization::decode_block(&tampered).expect("still decodes");

        let mut ledger = genesis_ledger("mainnet", MAINNET_MAGIC);
        let honest_result = ledger.apply_block(&block, BlockValidationMode::ValidateAll);
        assert!(
            !matches!(
                honest_result,
                Err(LedgerError::ByronBodyProofMismatch { .. })
            ),
            "{name}: an unmodified real block must pass the proof check, got {honest_result:?}"
        );
        let mut ledger = genesis_ledger("mainnet", MAINNET_MAGIC);
        match ledger.apply_block(&bad, BlockValidationMode::ValidateAll) {
            Err(LedgerError::ByronBodyProofMismatch { part, .. }) => {
                assert_eq!(part, "UTxOProofValidationError", "{name}")
            }
            other => panic!("{name}: expected the UTxO proof error, got {other:?}"),
        }
    }
}

/// Real preprod block 2 with one byte of its first vote signature changed:
/// the same header, a different update payload.
fn tampered_block_2() -> (Block, Block) {
    let raw = preprod_byron_era();
    let honest = decode(&raw[2]);
    let sig = honest.byron.as_ref().unwrap().upd_votes[0]
        .signature
        .clone();
    let mut bytes = raw[2].clone();
    let at = find(&bytes, &sig);
    bytes[at] ^= 0x01;
    (honest, decode(&bytes))
}

/// The BlockFetch / bound-to-header predicates: a Byron main block is bound
/// iff its recomputed body proof equals its header's; an EBB (no body proof
/// exists upstream) is never bound and never refused.
#[test]
fn byron_binding_predicates_follow_the_body_proof() {
    use super::{body_bound_to_header, byron_body_proof_check, stored_body_bound_to_header};
    let raw = preprod_byron_era();
    let ebb = decode(&raw[0]);
    assert!(
        byron_body_proof_check(&ebb).is_none(),
        "an EBB has no proof"
    );
    assert!(!body_bound_to_header(&ebb));

    for (i, r) in raw.iter().enumerate().skip(1) {
        let b = decode(r);
        assert!(
            matches!(byron_body_proof_check(&b), Some(Ok(()))),
            "block {i}"
        );
        assert!(body_bound_to_header(&b), "block {i}");
        assert!(stored_body_bound_to_header(&b, r), "block {i}");
    }

    let (_honest, bad) = tampered_block_2();
    assert!(matches!(byron_body_proof_check(&bad), Some(Err(_))));
    assert!(!body_bound_to_header(&bad));
    assert!(!stored_body_bound_to_header(
        &bad,
        bad.raw_cbor.as_ref().unwrap()
    ));
}

/// The live chain-acceptance path (`apply_fetched_block`, the BlockFetch
/// consumer): a Byron block with a substituted body is refused BEFORE
/// storage, its hash is not blacklisted (the header is honest, the hash stays
/// adoptable), and the serving peer is faulted once.
#[tokio::test(flavor = "multi_thread")]
async fn live_byron_substituted_body_is_refused_before_storage() {
    use super::connection_lifecycle::{FetchedBlock, PeerFailureKind};
    use super::era_tag_tests::Harness;
    use dugite_primitives::era::Era;

    async fn deliver_block(h: &mut Harness, block: Block) {
        let fetched = FetchedBlock {
            peer: "127.0.0.1:3001".parse().unwrap(),
            connection: crate::node::peer_connection::ConnectionNumber::NONE,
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
            .expect("block");
        h.node.apply_fetched_block(received.fetched()).await;
    }
    fn peer_faulted_once(h: &mut Harness) {
        let (_, kind) = h.peer_rx.try_recv().expect("the serving peer is reported");
        assert_eq!(
            kind,
            PeerFailureKind::ProtocolFault(crate::node::peer_connection::ConnectionNumber::NONE)
        );
        assert!(h.peer_rx.try_recv().is_err(), "reported exactly once");
    }

    let mut h = Harness::new_with(10, 40, dugite_storage::StorageConfig::default()).await;
    let _ = h.bootstrap(Era::Conway, 10).await;
    let (_honest, bad) = tampered_block_2();
    let hash = *bad.hash();

    deliver_block(&mut h, bad).await;
    assert!(
        !h.node.chain_db.read().await.has_block(&hash),
        "the substituted body never reaches storage"
    );
    assert!(!h.is_marked_invalid(&hash).await, "hash not blacklisted");
    peer_faulted_once(&mut h);
}

/// `ApplyOnly` (replay of already-validated blocks) never runs the check:
/// upstream's `whenBlockValidation` skips it under `NoBlockValidation`.
#[test]
fn replay_mode_does_not_check_the_proof() {
    let raw = preprod_byron_era();
    let blocks: Vec<Block> = raw.iter().map(|b| decode(b)).collect();
    let honest = &raw[2];
    let sig = &blocks[2].byron.as_ref().unwrap().upd_votes[0].signature;
    let mut tampered = honest.clone();
    tampered[find(honest, sig)] ^= 0x01;
    let bad = decode(&tampered);

    let mut ledger = genesis_ledger("preprod", PREPROD_MAGIC);
    for b in &blocks[..2] {
        ledger
            .apply_block(b, BlockValidationMode::ApplyOnly)
            .expect("replay");
    }
    let r = ledger.apply_block(&bad, BlockValidationMode::ApplyOnly);
    assert!(
        !matches!(r, Err(LedgerError::ByronBodyProofMismatch { .. })),
        "ApplyOnly must not run validateHeaderMatchesBody, got {r:?}"
    );
}
