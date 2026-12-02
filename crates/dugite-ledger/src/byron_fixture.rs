//! A VALID Byron address and the witness that spends it, for tests.
//!
//! Many ledger tests need "some input the transaction can spend" and, until
//! the Byron decoder was made strict, used a Byron address with a made-up
//! payload (`vec![0u8; 32]`, `82 00 01`) because an input whose root could not
//! be read demanded no witness. That was the false accept this module's
//! existence closes: every Byron input needs the witness for its root, so a
//! fixture has to be a real Byron address and the transaction has to carry its
//! witness.
//!
//! The address is a real, CRC-valid, canonically-encoded Byron address whose
//! root is `blake2b_224(vkey)` of a fixed test key, so a vkey witness from that
//! key covers it (the preprod-synthetic-address shape, see
//! `check_byron_input_witnesses`).

use dugite_crypto::keys::PaymentSigningKey;
use dugite_primitives::address::byron::{ByronAddrType, ByronAddressPayload};
use dugite_primitives::address::{Address, ByronAddress};
use dugite_primitives::hash::Hash32;
use dugite_primitives::transaction::VKeyWitness;

/// Seed of the fixture key.
pub const SEED: [u8; 32] = [0xB7; 32];

fn key() -> PaymentSigningKey {
    PaymentSigningKey::from_bytes(&SEED).expect("fixed seed is a valid key")
}

/// The Byron address root the fixture key covers.
pub fn root() -> [u8; 28] {
    *key().verification_key().hash().as_bytes()
}

/// A valid mainnet-style Byron address (no attributes, `PubKey` type) with
/// the given 28-byte root.
pub fn address_with_root(root: [u8; 28]) -> ByronAddress {
    ByronAddress {
        payload: ByronAddressPayload {
            addr_type: ByronAddrType::PubKey,
            root,
            attributes: vec![0xa0],
        }
        .to_wire_bytes(),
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
