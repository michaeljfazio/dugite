//! A well-formed Byron address and the vkey witness that spends it, for
//! integration tests.
//!
//! Include it from a test file with
//! `#[path = "common/byron_fixture.rs"] mod byron_fixture;`.
//!
//! A test that needs "some UTxO the transaction can spend" must not use a
//! made-up Byron payload (`82 00 01`, 32 zero bytes): the strict Byron decoder
//! rejects it, as cardano-ledger's `decodeBootstrapAddress` does. This is a
//! real, CRC-valid, canonically-encoded Byron address (`PubKey` type, empty
//! attributes) whose root is `blake2b_224(vkey)` of a fixed test key, so a vkey
//! witness from that key covers every input at this address (cardano-ledger
//! `bootstrapKeyHash` is the raw Byron `addrRoot`). A transaction that spends
//! such an input carries [`witness`] for its own hash.
//!
//! The bytes are built here rather than taken from the `dugite-primitives`
//! encoder so the fixture does not depend on the decoder it is meant to satisfy.
#![allow(dead_code)]

use dugite_crypto::keys::PaymentSigningKey;
use dugite_primitives::address::{Address, ByronAddress};
use dugite_primitives::hash::{blake2b_224, Hash32};
use dugite_primitives::transaction::VKeyWitness;

/// Seed of the fixture key.
pub const SEED: [u8; 32] = [0xB7; 32];

fn key() -> PaymentSigningKey {
    PaymentSigningKey::from_bytes(&SEED).expect("fixed seed is a valid key")
}

/// The Byron address root the fixture key covers.
pub fn root() -> [u8; 28] {
    *blake2b_224(&key().verification_key().to_bytes()).as_bytes()
}

/// CRC-32/ISO-HDLC, the checksum of a Byron address body.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// The wire bytes of a valid Byron address with the given 28-byte root:
/// `[tag24(bytes([root, {}, 0])), crc32]`.
pub fn payload_with_root(root: [u8; 28]) -> Vec<u8> {
    let mut inner = vec![0x83, 0x58, 0x1c]; // array(3), bytes(28)
    inner.extend_from_slice(&root);
    inner.push(0xa0); // attributes: empty map
    inner.push(0x00); // address type: PubKey
    let mut out = vec![0x82, 0xd8, 0x18]; // array(2), tag(24)
    out.push(0x58); // bytes, one-byte length
    out.push(u8::try_from(inner.len()).expect("inner body is short"));
    out.extend_from_slice(&inner);
    out.push(0x1a); // u32
    out.extend_from_slice(&crc32(&inner).to_be_bytes());
    out
}

/// A valid Byron address with the given root.
pub fn address_with_root(root: [u8; 28]) -> ByronAddress {
    ByronAddress {
        payload: payload_with_root(root),
    }
}

/// The fixture Byron address, covered by [`witness`].
pub fn address() -> Address {
    Address::Byron(address_with_root(root()))
}

/// The vkey witness that covers [`address`], signing `tx_hash`.
pub fn witness(tx_hash: &Hash32) -> VKeyWitness {
    let sk = key();
    VKeyWitness {
        vkey: sk.verification_key().to_bytes().to_vec(),
        signature: sk.sign(tx_hash.as_bytes()),
    }
}
