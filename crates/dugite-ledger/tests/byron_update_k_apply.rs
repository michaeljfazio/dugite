//! Byron's delegation activation delay, endorsement stability and epoch
//! adoption take `k` from the BYRON genesis, through `LedgerState::apply_block`.
//!
//! cardano-ledger rev 95b369053fd3, `Cardano/Chain/Block/Validation.hs`:
//! `BodyEnvironment { k :: BlockCount }` (L342-349) feeds
//! `DI.Environment { k }` (L419-426, the `2k` activation delay of
//! `Delegation/Validation/Scheduling.hs`) and `UPI.Environment { k }`
//! (L435-442: `kSlotSecurityParam` in `Endorsement.hs` L198 and
//! `kUpdateStabilityParam = 4k` in `ProtocolVersionBump.hs` L62). That `k` is
//! `Genesis.configK`, the Byron genesis `protocolConsts.k`; the Shelley genesis
//! `securityParam` is a different field of a different file.
//!
//! The ledger below has Byron `k = 10` and Shelley `k = 2160`.

use dugite_ledger::eras::byron::{
    byron_key_hash, network_magic_cbor, ByronCandidate, ByronProtocolParameters,
};
use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_primitives::block::{
    Block, BlockHeader, ByronBlockAux, ByronBodyProof, ByronDlgCert, OperationalCert,
    ProtocolVersion, VrfOutput,
};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use ed25519_dalek::Signer as _;

const BYRON_K: u64 = 10;
const SHELLEY_K: u64 = 2160;
const MAGIC: u64 = 42;

fn block(slot: u64, byron: Option<ByronBlockAux>) -> Block {
    Block {
        header: BlockHeader {
            header_hash: Hash32::from_bytes([1u8; 32]),
            prev_hash: Hash32::ZERO,
            issuer_vkey: vec![],
            vrf_vkey: vec![],
            vrf_result: VrfOutput {
                output: vec![],
                proof: vec![],
            },
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: dugite_primitives::block::HeaderProtocol::Praos,
            leios: None,
            block_number: BlockNo(1),
            slot: SlotNo(slot),
            epoch_nonce: Hash32::ZERO,
            body_size: 0,
            body_hash: Hash32::ZERO,
            operational_cert: OperationalCert {
                hot_vkey: vec![],
                sequence_number: 0,
                kes_period: 0,
                sigma: vec![],
            },
            protocol_version: ProtocolVersion { major: 1, minor: 0 },
            kes_signature: vec![],
        },
        transactions: vec![],
        era: Era::Byron,
        raw_cbor: None,
        byron: byron.map(Box::new),
        dijkstra: None,
    }
}

fn ledger() -> LedgerState {
    let mut l = LedgerState::new(ProtocolParameters::mainnet_defaults());
    l.network_magic = MAGIC;
    l.security_param = SHELLEY_K;
    l.byron.pbft.k = BYRON_K;
    l.byron_epoch_length = 100;
    l
}

fn params(max_tx_size: u64) -> ByronProtocolParameters {
    let mut p = ledger().byron.update.adopted_protocol_parameters;
    p.max_tx_size = max_tx_size;
    p
}

/// `epochFirstSlot >= cpuSlot + 4 * k`: a candidate created at slot 0 is
/// adopted at the first block of epoch 1 (slot 100) iff `4k <= 100`.
#[test]
fn a_candidate_is_adopted_after_four_byron_k_slots() {
    let mut l = ledger();
    l.byron.update.adopted_protocol_version = (1, 0, 0);
    l.byron.update.candidate_protocol_updates = vec![ByronCandidate {
        slot: 0,
        protocol_version: (2, 0, 0),
        protocol_parameters: params(8_192),
    }];
    l.apply_block(&block(100, None), BlockValidationMode::ApplyOnly)
        .expect("applies");
    assert_eq!(l.byron.update.adopted_protocol_version, (2, 0, 0));
    assert_eq!(
        l.byron.update.adopted_protocol_parameters.max_tx_size,
        8_192
    );
}

/// A certificate scheduled at slot `s` activates at `s + 2 * k`.
#[test]
fn a_delegation_certificate_activates_after_two_byron_k_slots() {
    use ed25519_dalek::SigningKey;
    let xpub = |sk: &SigningKey| {
        let mut x = [0u8; 64];
        x[..32].copy_from_slice(sk.verifying_key().as_bytes());
        x[32..].copy_from_slice(&[0xCC; 32]);
        x
    };
    let issuer = SigningKey::from_bytes(&[1; 32]);
    let delegate = SigningKey::from_bytes(&[2; 32]);
    let (issuer_vk, delegate_vk) = (xpub(&issuer), xpub(&delegate));

    // `Certificate.hs::isValid`: the signed message is the certificate tag, the
    // network magic, and `"00" ‖ delegate vk ‖ epoch` as a byte string.
    let epoch_raw = vec![0x00u8]; // epoch 0
    let mut payload = b"00".to_vec();
    payload.extend_from_slice(&delegate_vk);
    payload.extend_from_slice(&epoch_raw);
    let mut msg = dugite_crypto::byron::sign_tag_certificate(&network_magic_cbor(MAGIC));
    msg.extend_from_slice(&[0x58, payload.len() as u8]);
    msg.extend_from_slice(&payload);
    let cert = ByronDlgCert {
        epoch: 0,
        issuer_vk: issuer_vk.to_vec(),
        delegate_vk: delegate_vk.to_vec(),
        signature: issuer.sign(&msg).to_bytes().to_vec(),
        epoch_raw,
    };
    let zero = Hash32::ZERO;
    let aux = ByronBlockAux {
        protocol_version: (1, 0, 0),
        issuer_pubkey: vec![],
        delegate_pubkey: vec![],
        block_signature: vec![],
        block_signed_bytes: vec![],
        dlg_certs: vec![cert],
        upd_proposal: None,
        upd_votes: vec![],
        claimed_body_proof: None,
        recovered_body_proof: ByronBodyProof {
            tx_count: 0,
            tx_root: zero,
            witnesses_hash: zero,
            dlg_hash: zero,
            upd_hash: zero,
        },
    };

    let mut l = ledger();
    l.byron_epoch_length = 21_600;
    l.byron
        .allowed_delegators
        .insert(byron_key_hash(&issuer_vk));
    l.apply_block(&block(50, Some(aux)), BlockValidationMode::ApplyOnly)
        .expect("applies");
    let scheduled = &l.byron.delegation.scheduled;
    assert_eq!(scheduled.len(), 1, "the certificate was scheduled");
    assert_eq!(scheduled[0].slot, 50 + 2 * BYRON_K);
}

fn plain_aux(protocol_version: (u16, u16, u8)) -> ByronBlockAux {
    let zero = Hash32::ZERO;
    ByronBlockAux {
        protocol_version,
        issuer_pubkey: vec![],
        delegate_pubkey: vec![],
        block_signature: vec![],
        block_signed_bytes: vec![],
        dlg_certs: vec![],
        upd_proposal: None,
        upd_votes: vec![],
        claimed_body_proof: None,
        recovered_body_proof: ByronBodyProof {
            tx_count: 0,
            tx_root: zero,
            witnesses_hash: zero,
            dlg_hash: zero,
            upd_hash: zero,
        },
    }
}

/// `isConfirmedAndStable`: `confirmedSlot + 2 * k <= currentSlot`. A proposal
/// confirmed at slot 0 is endorsable at slot 50 iff `2k <= 50`.
#[test]
fn an_endorsement_is_stable_after_two_byron_k_slots() {
    let mut l = ledger();
    l.byron_epoch_length = 21_600;
    l.byron.update.adopted_protocol_version = (1, 0, 0);
    let up_id = Hash32::from_bytes([0x11; 32]);
    l.byron
        .update
        .registered_protocol_update_proposals
        .insert(up_id, ((1, 1, 0), params(8_192)));
    l.byron.update.confirmed_proposals.insert(up_id, 0);
    l.byron.update.proposal_registration_slot.insert(up_id, 0);
    l.byron.update.adopted_protocol_parameters.update_implicit = 1_000_000;
    // No genesis keys: the adoption threshold `floor(srMinThd * 0)` is 0.
    l.apply_block(
        &block(50, Some(plain_aux((1, 1, 0)))),
        BlockValidationMode::ApplyOnly,
    )
    .expect("applies");
    assert_eq!(l.byron.update.candidate_protocol_updates.len(), 1);
}
