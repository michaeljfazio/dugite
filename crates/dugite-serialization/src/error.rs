use thiserror::Error;

#[derive(Error, Debug)]
pub enum SerializationError {
    #[error("CBOR encoding error: {0}")]
    CborEncode(String),
    #[error("CBOR decoding error: {0}")]
    CborDecode(String),
    #[error("Invalid data: {0}")]
    InvalidData(String),
    #[error("Unexpected CBOR tag: {0}")]
    UnexpectedTag(u64),
    #[error("Missing required field: {0}")]
    MissingField(String),
    #[error("Invalid length: expected {expected}, got {got}")]
    InvalidLength { expected: usize, got: usize },
    /// Bytes remain after a complete top-level CBOR item (a block, a header or a
    /// transaction). This is `cardano-ledger-binary`'s `DecoderErrorLeftover` and
    /// ouroboros-network's "trailing bytes in CBOR-in-CBOR".
    #[error("{what}: {bytes} trailing byte(s) after the CBOR item (DecoderErrorLeftover)")]
    Leftover { what: String, bytes: usize },
}

impl SerializationError {
    /// `true` when the decode failed only because bytes follow a complete item.
    pub fn is_leftover(&self) -> bool {
        matches!(self, SerializationError::Leftover { .. })
    }
}

impl From<minicbor::decode::Error> for SerializationError {
    fn from(e: minicbor::decode::Error) -> Self {
        SerializationError::CborDecode(e.to_string())
    }
}
