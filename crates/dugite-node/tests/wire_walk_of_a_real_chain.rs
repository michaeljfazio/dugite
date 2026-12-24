//! The search for the end of a message ends the connection if it finds a form that is no CBOR
//! to it. No message about a block of a real chain may have one: an honest peer would be
//! disconnected for it.
//!
//! Blocks, headers and transactions cross the wire in a byte string (tag 24), so what is in them
//! is not walked. Byron transactions are the exception, and for those the whole block is walked.
//!
//! This needs an ImmutableDB, which is not in the repository, so the test is `#[ignore]`d. The
//! database is only read:
//!
//! ```text
//! DUGITE_PREPROD_DB=<dir with immutable/> cargo test --release -p dugite-node \
//!   --test wire_walk_of_a_real_chain -- --ignored --nocapture
//! ```

use std::collections::BTreeMap;
use std::path::PathBuf;

use dugite_network::codec::try_decode_cbor_boundary;
use dugite_network::protocol::blockfetch::{self, BlockFetchMessage};
use dugite_network::protocol::chainsync::server::extract_header_for_chainsync;
use dugite_network::protocol::chainsync::{self, ChainSyncMessage};

#[derive(Default, Debug)]
struct Count {
    blocks: u64,
    /// `MsgBlock` and `MsgRollForward` whose end was not found where it is.
    messages_not_taken: u64,
    /// Blocks whose own bytes are not taken. They matter only in Byron.
    inner_bytes_not_taken: u64,
}

#[test]
#[ignore = "needs a preprod ImmutableDB in DUGITE_PREPROD_DB"]
fn no_message_about_a_block_of_the_chain_is_malformed() {
    let dir = std::env::var_os("DUGITE_PREPROD_DB").expect("NOT RUN: set DUGITE_PREPROD_DB");
    let mut chunks: Vec<PathBuf> = std::fs::read_dir(PathBuf::from(dir).join("immutable"))
        .expect("NOT RUN: DUGITE_PREPROD_DB has no immutable/")
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "chunk"))
        .collect();
    chunks.sort();

    let taken = |message: &[u8]| try_decode_cbor_boundary(message) == Some(message.len());
    // By the era tag of the stored block, `[tag, block]`: 0 and 1 are Byron.
    let mut counts = BTreeMap::<u8, Count>::new();
    for chunk in &chunks {
        let bytes = std::fs::read(chunk).unwrap();
        let mut at = 0;
        while at < bytes.len() {
            let mut decoder = minicbor::Decoder::new(&bytes[at..]);
            decoder
                .skip()
                .unwrap_or_else(|e| panic!("{} at byte {at}: {e}", chunk.display()));
            let block = &bytes[at..at + decoder.position()];
            at += block.len();

            let mut head = minicbor::Decoder::new(block);
            assert_eq!(head.array().unwrap(), Some(2), "{}", chunk.display());
            let count = counts.entry(head.u8().unwrap()).or_default();
            count.blocks += 1;
            let header = extract_header_for_chainsync(block).expect("the header of a block");
            for message in [
                blockfetch::encode_message(&BlockFetchMessage::MsgBlock(block.to_vec())),
                chainsync::encode_message(&ChainSyncMessage::MsgRollForward {
                    header,
                    tip_slot: u64::MAX,
                    tip_hash: [0xff; 32],
                    tip_block_number: u64::MAX,
                }),
            ] {
                count.messages_not_taken += u64::from(!taken(&message));
            }
            count.inner_bytes_not_taken += u64::from(!taken(block));
        }
    }
    println!("{} chunks", chunks.len());
    for (era, count) in &counts {
        println!("era tag {era}: {count:?}");
    }
    let blocks: u64 = counts.values().map(|count| count.blocks).sum();
    assert!(
        blocks > 100_000,
        "a real chain has more than {blocks} blocks"
    );
    for (era, count) in counts {
        assert_eq!(count.messages_not_taken, 0, "era tag {era}");
        assert!(era > 1 || count.inner_bytes_not_taken == 0, "era tag {era}");
    }
}
