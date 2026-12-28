use dugite_primitives::hash::{blake2b_256, TransactionHash};

/// Compute the transaction hash (hash of the serialized transaction body)
pub fn hash_transaction(tx_body_cbor: &[u8]) -> TransactionHash {
    blake2b_256(tx_body_cbor)
}
