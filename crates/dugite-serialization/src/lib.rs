pub mod byron_genesis;
pub mod cbor;
pub mod decode;
pub mod decode_bounded;
pub mod encode;
pub mod error;
pub mod haskell_snapshot;
pub mod leios;
pub mod mempack;
pub mod supported;

pub use cbor::*;
pub use decode_bounded::*;
pub use encode::*;
pub use error::*;
pub use leios::{
    decode_endorser_block, decode_leios_vote, encode_endorser_block, encode_leios_vote,
};

// Public block / transaction decode API — routes through the in-house
// multi-era decoder under `decode/`.
pub use decode::cbor_helpers::{
    block_header_span, compute_block_body_size_from_cbor, extract_block_body_cbor,
    extract_block_body_components,
};
pub use decode::era_dijkstra::{
    dijkstra_header_hash, header_hash, header_size, split_block, DijkstraBlockParts, TxSpans,
};
pub use decode::{
    decode_block, decode_block_minimal, decode_block_minimal_with_byron_epoch_length,
    decode_block_with_byron_epoch_length, decode_byron_ebb_block, decode_byron_header,
    decode_byron_main_block, decode_native_script_cbor, decode_native_script_cbor_for_era,
    decode_plutus_data_cbor, decode_transaction, decode_transaction_for_era,
    decode_transaction_input, decode_transaction_output, decode_wire_wrapped_block_header,
    decode_wrapped_block_header, plutus_data_element_spans, reference_native_script_original_bytes,
    unwrap_wire_header, witness_native_script_original_bytes, ByronHeaderFields,
};

// Helper exposed by the existing in-house pipeline; used by mithril chunk-file
// import to probe block identity without a full decode.
pub use cbor::extract_block_identity;
