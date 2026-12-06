//! Byron's transaction lists are INDEFINITE-length on the wire, and the node's
//! block decoder refuses a definite one, as Haskell does.
//!
//! cardano-ledger-binary rev 95b369053fd3, `Decoding/Decoder.hs`:
//! L537-543 `decodeList` is `decodeListWith` below decoder version 2 (Byron's
//! is 1); L553-557 `decodeListWith = decodeListLenIndef >> ..`; L545-551
//! `decodeNonEmptyList` also refuses an empty list. cardano-ledger rev
//! 95b369053fd3, `eras/byron/ledger/impl/src/Cardano/Chain/`:
//! `UTxO/Tx.hs` L110-113 (`Tx` = `NonEmpty TxIn`, `NonEmpty TxOut`,
//! attributes, the first two through `DecCBOR (NonEmpty a)`
//! `DecCBOR.hs` L455-457) and `UTxO/TxPayload.hs` L70-71
//! (`ATxPayload <$> decCBOR`, `DecCBOR [a]` `DecCBOR.hs` L446-448).
//! The witness vector is the opposite: `DecCBOR (Vector a)` is `decodeVector`,
//! `decodeListLen`, DEFINITE only (`Decoder.hs` L1130-1136; refused the other
//! way by `dugite-ledger`'s `byron_witness`).
//!
//! Positive controls: every real mainnet Byron block of the corpus (provenance in
//! its README) decodes. Negative tests tamper a real block's WIRE bytes in the one
//! list, leaving every item as it was, and decode it through the same entry point
//! the node uses.

use dugite_serialization::decode_block;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/byron_blocks");

fn corpus() -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let text = std::fs::read_to_string(format!("{FIXTURES}/mainnet_tx_blocks.txt")).unwrap();
    for line in text.lines() {
        let (hash, hexblock) = line.split_once(' ').unwrap();
        out.push((hash.to_string(), hex::decode(hexblock).unwrap()));
    }
    for n in [2, 4, 5, 6] {
        let hexblock = std::fs::read_to_string(format!("{FIXTURES}/pallas_byron{n}.hex")).unwrap();
        out.push((
            format!("pallas_byron{n}"),
            hex::decode(hexblock.trim()).unwrap(),
        ));
    }
    out
}

fn find(hay: &[u8], needle: &[u8]) -> usize {
    hay.windows(needle.len())
        .position(|w| w == needle)
        .expect("span present")
}

/// Byte offset just past one CBOR item starting at `at`.
fn skip(bytes: &[u8], at: usize) -> usize {
    let mut d = minicbor::Decoder::new(bytes);
    d.set_position(at);
    d.skip().expect("a well-formed item");
    d.position()
}

/// `[0x9f, item*, 0xff]` at `at` rewritten as a definite list of the same items.
fn definite_list(bytes: &[u8], at: usize) -> Vec<u8> {
    assert_eq!(bytes[at], 0x9f, "an indefinite list");
    let (mut pos, mut items) = (at + 1, 0usize);
    while bytes[pos] != 0xff {
        pos = skip(bytes, pos);
        items += 1;
    }
    assert!((1..24).contains(&items));
    let mut out = bytes[..at].to_vec();
    out.push(0x80 | items as u8);
    out.extend_from_slice(&bytes[at + 1..pos]);
    out.extend_from_slice(&bytes[pos + 1..]);
    out
}

/// The first block of the corpus with a transaction, and that transaction's
/// `(offset of its inputs list, offset of its outputs list)` in the wire bytes.
fn first_tx(wire: &[u8]) -> Option<(usize, usize, usize)> {
    let block = decode_block(wire).ok()?;
    let tx = block.transactions.first()?;
    let raw = tx.raw_body_cbor.as_ref()?;
    let base = find(wire, raw);
    assert_eq!(raw[0], 0x83);
    let inputs = base + 1;
    let outputs = skip(wire, inputs);
    Some((base, inputs, outputs))
}

#[test]
fn every_real_mainnet_block_decodes_and_uses_indefinite_lists() {
    let mut txs = 0;
    for (name, wire) in corpus() {
        let block = decode_block(&wire).unwrap_or_else(|e| panic!("{name}: {e}"));
        for tx in &block.transactions {
            let raw = tx.raw_body_cbor.as_ref().unwrap();
            assert_eq!(raw[1], 0x9f, "{name}: real inputs are indefinite");
            txs += 1;
        }
    }
    assert!(txs >= 140, "{txs} transactions");
}

#[test]
fn a_definite_input_list_is_refused() {
    let mut tampered = 0;
    for (name, wire) in corpus() {
        let Some((_, inputs, _)) = first_tx(&wire) else {
            continue;
        };
        let bad = definite_list(&wire, inputs);
        let err = decode_block(&bad).expect_err(&format!("{name}: definite inputs"));
        assert!(err.to_string().contains("decodeListWith"), "{name}: {err}");
        tampered += 1;
    }
    assert!(tampered >= 40);
}

#[test]
fn a_definite_output_list_is_refused() {
    for (name, wire) in corpus() {
        let Some((_, _, outputs)) = first_tx(&wire) else {
            continue;
        };
        let bad = definite_list(&wire, outputs);
        let err = decode_block(&bad).expect_err(&format!("{name}: definite outputs"));
        assert!(err.to_string().contains("decodeListWith"), "{name}: {err}");
    }
}

/// The block's `tx payload` list: `9f [tx, wits]* ff`.
#[test]
fn a_definite_tx_payload_list_is_refused() {
    for (name, wire) in corpus() {
        let Ok(block) = decode_block(&wire) else {
            continue;
        };
        let Some(first) = block.transactions.first() else {
            continue;
        };
        // `9f 82 <tx> <witnesses> ..`: the payload head, the TxAux head, the Tx.
        let tx_at = find(&wire, first.raw_body_cbor.as_ref().unwrap());
        assert_eq!(wire[tx_at - 1], 0x82, "{name}: the TxAux head");
        assert_eq!(wire[tx_at - 2], 0x9f, "{name}: the payload list head");
        let bad = definite_list(&wire, tx_at - 2);
        let err = decode_block(&bad).expect_err(&format!("{name}: definite payload"));
        assert!(err.to_string().contains("decodeListWith"), "{name}: {err}");
    }
}
