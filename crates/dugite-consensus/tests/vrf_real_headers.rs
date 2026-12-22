//! VRF checks of the header validator on REAL headers.
//!
//! Each fixture block is decoded, given its real epoch nonce, and run through
//! `validate_header` in `Full` mode with strict verification, so an `Ok` means the VRF,
//! opcert and KES checks all passed. Then the VRF response `s` of a certificate is
//! replaced by `s + L`. That satisfies the same curve equation and proves the same
//! output, but `crypto_vrf_ietfdraft03_verify` refuses it (cardano-crypto-praos 2.2.4.0,
//! `cbits/vrf03/verify.c:68-71`), so cardano-node rejects such a block.

use dugite_consensus::praos::{ConsensusError, OuroborosPraos};
use dugite_consensus::slot_leader::vrf_input;
use dugite_consensus::ValidationMode;
use dugite_crypto::vrf::verify_vrf_proof;
use dugite_primitives::block::BlockHeader;
use dugite_primitives::hash::Hash32;
use dugite_serialization::decode_block;

/// `(fixture, epoch nonce)`. Nonces are the `nonce` column of Koios `epoch_params` for
/// mainnet epoch 223, preview epochs 7, 68 and 205, and preprod epoch 167.
const REAL: [(&str, &str); 5] = [
    (
        "shelley_indef_txbodies_block.cbor",
        "fa2cd68857d74b32d704c86ac94ad40c2d7b5d7143ace3ea4e1fa798794059c0",
    ),
    (
        "babbage_indef_tx_bodies_block33760.cbor",
        "6fb5b6e40407309a0caa45507bb7c9f32f9e0212ef8c8f175ec55bdd0332bd2e",
    ),
    (
        "babbage_indef_aux_data_block_5940834.cbor",
        "8235052e40be86a3425c94d1a7b92073838607c8c229c37a2666e9d6607895bd",
    ),
    (
        "babbage_indef_bignum_bytes_block_17764772.cbor",
        "8e5507b5ef20ca52267964c2e993c9c117396645dc34dca97a1b569f4846a34d",
    ),
    (
        "conway_indef_bignum_via_read_bigint_block_70806465.cbor",
        "db73cafa9410526009cb790ff5d08015c647d9ce312575bc98f28fc85a5c608d",
    ),
];

fn real_header(fixture: &str, nonce: &str) -> BlockHeader {
    let path = format!(
        "{}/../dugite-serialization/tests/fixtures/{fixture}",
        env!("CARGO_MANIFEST_DIR")
    );
    let mut header = decode_block(&std::fs::read(path).unwrap()).unwrap().header;
    header.epoch_nonce = Hash32::from_bytes(hex::decode(nonce).unwrap().try_into().unwrap());
    header
}

fn validate(header: &BlockHeader) -> Result<(), ConsensusError> {
    let mut praos = OuroborosPraos::new(11);
    praos.set_strict_verification(true);
    praos.validate_header(header, header.slot, ValidationMode::Full, None)
}

/// `s -> s + L` in an 80-byte proof.
fn add_group_order(proof: &mut [u8]) {
    const L: [u8; 32] = [
        0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde,
        0x14, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10,
    ];
    let mut carry = 0;
    for (s, l) in proof[48..].iter_mut().zip(L) {
        let sum = u16::from(*s) + u16::from(l) + carry;
        *s = sum as u8;
        carry = sum >> 8;
    }
    assert_eq!(carry, 0);
}

#[test]
fn real_headers_pass_full_validation() {
    for (fixture, nonce) in REAL {
        let header = real_header(fixture, nonce);
        validate(&header).unwrap_or_else(|e| panic!("{fixture}: {e}"));
    }
}

#[test]
fn a_response_of_l_or_more_is_refused_in_every_certificate() {
    let mut nonce_certs = 0;
    for (fixture, nonce) in REAL {
        let mut header = real_header(fixture, nonce);
        assert!(validate(&header).is_ok(), "{fixture}: control");
        add_group_order(&mut header.vrf_result.proof);
        let result = validate(&header);
        if header.is_tpraos() {
            assert!(
                matches!(result, Err(ConsensusError::VrfVerification(_))),
                "{fixture}: s + L in the leader proof gave {result:?}"
            );
        } else {
            // Praos judges the KES signature, which covers the proof, before the
            // certificate, so the certificate is also judged by itself.
            assert!(
                matches!(result, Err(ConsensusError::InvalidKesSignature)),
                "{fixture}: s + L in the leader proof gave {result:?}"
            );
            let seed = vrf_input(&header.epoch_nonce, header.slot);
            let judge = |proof: &[u8]| verify_vrf_proof(&header.vrf_vkey, proof, &seed);
            let honest = real_header(fixture, nonce).vrf_result.proof;
            assert!(judge(&honest).is_ok(), "{fixture}: control");
            assert!(judge(&header.vrf_result.proof).is_err(), "{fixture}");
        }
        let mut header = real_header(fixture, nonce);
        if !header.nonce_vrf_proof.is_empty() {
            nonce_certs += 1;
            add_group_order(&mut header.nonce_vrf_proof);
            let result = validate(&header);
            assert!(
                matches!(result, Err(ConsensusError::VrfVerification(_))),
                "{fixture}: s + L in the nonce proof gave {result:?}"
            );
        }
    }
    assert_eq!(nonce_certs, 1);
}
