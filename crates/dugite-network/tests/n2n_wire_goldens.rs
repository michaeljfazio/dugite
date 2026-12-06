//! ChainSync and BlockFetch decode the values cardano-node itself writes, and refuse the bare
//! byte string that `unwrapCBORinCBOR` (ouroboros-network `Block.hs` L465-485) refuses.
//!
//! The fixtures are ouroboros-consensus's own golden files (see the README beside them), so a
//! decoder that was too strict for a real peer would fail here before it disconnected anyone.

use dugite_network::protocol::blockfetch::{self, BlockFetchMessage};
use dugite_network::protocol::chainsync::{self, ChainSyncMessage};

const ERAS: [&str; 9] = [
    "Byron_EBB",
    "Byron_regular",
    "Shelley",
    "Allegra",
    "Mary",
    "Alonzo",
    "Babbage",
    "Conway",
    "Dijkstra",
];

fn golden(kind: &str, era: &str) -> Option<Vec<u8>> {
    let path = format!(
        "{}/tests/fixtures/consensus-golden-n2n/{kind}_{era}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(path).ok()
}

/// `[2, header, tip]` around `header` bytes written inline.
fn roll_forward(header: &[u8]) -> Vec<u8> {
    let mut buf = vec![0x83, 0x02];
    buf.extend_from_slice(header);
    // tip = [[slot, hash], block_no]
    buf.extend_from_slice(&[0x82, 0x82, 0x01, 0x58, 0x20]);
    buf.extend_from_slice(&[0xab; 32]);
    buf.push(0x01);
    buf
}

#[test]
fn chainsync_decodes_every_header_cardano_node_writes() {
    for era in ERAS {
        let header = golden("Header", era).unwrap_or_else(|| panic!("fixture Header_{era}"));
        match chainsync::decode_message(&roll_forward(&header))
            .unwrap_or_else(|e| panic!("{era}: {e}"))
        {
            ChainSyncMessage::MsgRollForward { header: got, .. } => {
                assert_eq!(got, header, "{era}: the header is kept verbatim")
            }
            other => panic!("{era}: {other:?}"),
        }
    }
}

#[test]
fn chainsync_refuses_a_header_that_is_not_an_hfc_wrapped_tag24() {
    let conway = golden("Header", "Conway").unwrap();
    // `[6, #6.24(bstr)]` -> inner bytes
    let mut d = minicbor::Decoder::new(&conway);
    d.array().unwrap();
    d.u8().unwrap();
    d.tag().unwrap();
    let inner = d.bytes().unwrap().to_vec();

    let mut bare_bstr = Vec::new();
    minicbor::Encoder::new(&mut bare_bstr)
        .bytes(&inner)
        .unwrap();
    let mut bare_tag = Vec::new();
    {
        let mut e = minicbor::Encoder::new(&mut bare_tag);
        e.tag(minicbor::data::Tag::new(24)).unwrap();
        e.bytes(&inner).unwrap();
    }
    let mut wrapped_bare = Vec::new();
    {
        let mut e = minicbor::Encoder::new(&mut wrapped_bare);
        e.array(2).unwrap();
        e.u8(6).unwrap();
        e.bytes(&inner).unwrap(); // no tag 24
    }
    let mut wrong_tag = Vec::new();
    {
        let mut e = minicbor::Encoder::new(&mut wrong_tag);
        e.array(2).unwrap();
        e.u8(6).unwrap();
        e.tag(minicbor::data::Tag::new(25)).unwrap();
        e.bytes(&inner).unwrap();
    }
    for (name, header) in [
        ("a bare byte string", bare_bstr),
        ("a bare #6.24(bstr) with no era", bare_tag),
        ("[era, bstr] with no tag 24", wrapped_bare),
        ("[era, #6.25(bstr)]", wrong_tag),
    ] {
        assert!(
            chainsync::decode_message(&roll_forward(&header)).is_err(),
            "{name} must not decode"
        );
    }
}

#[test]
fn blockfetch_decodes_every_block_cardano_node_writes() {
    let mut seen = 0;
    for era in ERAS {
        let Some(block) = golden("Block", era) else {
            continue; // the golden set has no Dijkstra block
        };
        seen += 1;
        let mut msg = vec![0x82, 0x04];
        msg.extend_from_slice(&block);
        match blockfetch::decode_message(&msg).unwrap_or_else(|e| panic!("{era}: {e}")) {
            BlockFetchMessage::MsgBlock(inner) => {
                // The payload is what sits inside the `#6.24(bstr)`.
                let mut d = minicbor::Decoder::new(&block);
                d.tag().unwrap();
                assert_eq!(inner, d.bytes().unwrap(), "{era}");
                // And is the encoder's output too.
                assert_eq!(
                    blockfetch::encode_message(&BlockFetchMessage::MsgBlock(inner)),
                    msg,
                    "{era}: our MsgBlock is byte-identical to cardano-node's"
                );
            }
            other => panic!("{era}: {other:?}"),
        }
    }
    assert!(seen >= 8, "{seen} golden blocks");
}

#[test]
fn blockfetch_refuses_a_block_without_the_tag24_wrapper() {
    let block = golden("Block", "Conway").unwrap();
    let mut d = minicbor::Decoder::new(&block);
    d.tag().unwrap();
    let inner = d.bytes().unwrap();
    let mut msg = Vec::new();
    {
        let mut e = minicbor::Encoder::new(&mut msg);
        e.array(2).unwrap();
        e.u64(4).unwrap();
        e.bytes(inner).unwrap();
    }
    assert!(
        blockfetch::decode_message(&msg).is_err(),
        "a bare byte string is not a Serialised block"
    );
}
