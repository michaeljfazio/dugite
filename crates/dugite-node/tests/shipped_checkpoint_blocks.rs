//! Real blocks at checkpointed heights, through dugite's own decoders.
//!
//! The node compares a checkpoint with the block number and header hash it
//! derives itself. If a decoder got either wrong for an era, the node would
//! refuse the real chain at the first checkpoint there. These are the blocks at
//! six shipped checkpoints: the first mainnet one, the last in Byron, one each
//! in Shelley, Allegra and Mary (the era of the last mainnet checkpoint), and the
//! first of preview's, in Conway. No epoch boundary block has a checkpointed
//! number: none of the 176 in Byron mainnet does.
//!
//! The files are `[era, block]` as the ImmutableDB stores them. The Byron ones
//! are from a mainnet database, the others from the immutable files Mithril
//! publishes (mainnet 211, 874 and 1188, preview 22475).

use std::path::Path;

use dugite_primitives::era::Era;
use dugite_serialization::{
    block_header_span, decode_block_with_byron_epoch_length, decode_wire_wrapped_block_header,
};

const BLOCKS: [(&str, u64, Era); 6] = [
    ("mainnet", 2_000, Era::Byron),
    ("mainnet", 4_490_000, Era::Byron),
    ("mainnet", 4_494_000, Era::Shelley),
    ("mainnet", 5_200_000, Era::Allegra),
    ("mainnet", 5_534_000, Era::Mary),
    ("preview", 3_788_847, Era::Conway),
];

#[test]
fn dugite_derives_the_number_and_hash_of_real_checkpointed_blocks() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for (net, height, era) in BLOCKS {
        let checkpoints = dugite_node::checkpoints::load_checkpoints(
            &root.join(format!("../../config/{net}/checkpoints.json")),
            None,
        )
        .unwrap();
        let file = root.join(format!(
            "tests/fixtures/checkpoint-blocks/{net}-{height}.cbor"
        ));
        let cbor = std::fs::read(file).unwrap();

        // As a block is applied.
        let block = decode_block_with_byron_epoch_length(&cbor, 21_600).unwrap();
        assert_eq!((block.block_number().0, block.era), (height, era), "{net}");
        assert_eq!(checkpoints[&height], *block.hash(), "{net} {height}");

        // As its header arrives over ChainSync: `[hfc index, #6.24(header)]`.
        // (Byron's has its own envelope, which the ChainSync client reads.)
        if era != Era::Byron {
            let (start, end) = block_header_span(&cbor).unwrap();
            let mut wire = Vec::new();
            minicbor::Encoder::new(&mut wire)
                .array(2)
                .and_then(|e| e.u8(cbor[1] - 1))
                .and_then(|e| e.tag(minicbor::data::Tag::new(24)))
                .and_then(|e| e.bytes(&cbor[start..end]))
                .unwrap();
            let header = decode_wire_wrapped_block_header(&wire).unwrap();
            assert_eq!(header.block_number.0, height, "{net}");
            assert_eq!(checkpoints[&height], header.header_hash, "{net} {height}");
        }
    }
}
