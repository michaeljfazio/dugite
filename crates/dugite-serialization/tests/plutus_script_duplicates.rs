//! A witness set's Plutus scripts may repeat below decoder version 9, and may not from it.
//!
//! cardano-ledger `95b369053fd3`, `eras/alonzo/impl/src/Cardano/Ledger/Alonzo/TxWits.hs`
//! (Babbage reuses `AlonzoTxWits`; `Babbage/Tx.hs` only imports its instances):
//!
//! ```text
//! 748 alonzoPlutusScriptDecoder slang = ifDecoderVersionAtLeast (natVersion @9)
//!       (scriptDecoderV9 ...)                                   -- allowTag setTag; decodeMapLikeEnforceNoDuplicates;
//!       (scriptDecoder ...)                                     --   "Empty list of scripts is not allowed" (L759-769)
//! 771 scriptDecoder decodeScript = fmap Map.fromList $ decodeList $ asHashedScriptPair <$> decodeScript
//! ```
//!
//! So at Alonzo (version 5) and Babbage (7) a repeated script is read into the hash-keyed `Map`
//! and silently collapses; from Conway (9) `decodeMapLikeEnforceNoDuplicates` fails the decode.
//! A false reject of the repeat below 9 would halt a genesis replay on a block cardano-node
//! accepts. dugite's Alonzo and Babbage witness-set decoders read these scripts as plain arrays
//! (`read_array`), which is what this pins, through `decode_block`; the Conway control keeps the
//! V9 refusal.

use dugite_serialization::{decode_block, decode_block_minimal};

fn header_of(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/test_vectors/{name}.hex",
        env!("CARGO_MANIFEST_DIR")
    );
    let full = hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap();
    let mut d = minicbor::Decoder::new(&full);
    assert_eq!(d.array().unwrap(), Some(2));
    d.u64().unwrap();
    assert!(d.array().unwrap().is_some());
    let start = d.position();
    d.skip().unwrap();
    full[start..d.position()].to_vec()
}

/// `[script, script]` of one script repeated `n` times (a byte string).
fn scripts(n: usize, tagged: bool) -> Vec<u8> {
    let mut v = Vec::new();
    if tagged {
        v.extend([0xd9, 0x01, 0x02]);
    }
    v.push(0x80 | n as u8);
    for _ in 0..n {
        v.extend([0x44, 0x01, 0x02, 0x03, 0x04]);
    }
    v
}

/// A one-tx block of `era` (fixture header, era index) whose witness set is `{key: scripts}`.
fn block(fixture: &str, era_index: u8, key: u8, scripts: &[u8]) -> Vec<u8> {
    let mut input = vec![0x82, 0x58, 0x20];
    input.extend([0xAA; 32]);
    input.push(0x00);
    let mut body = vec![0xa3, 0x00, 0x81];
    body.extend(input);
    body.extend([0x01, 0x80, 0x02, 0x1a, 0x00, 0x02, 0x00, 0x00]);
    let mut ws = vec![0xa1, key];
    ws.extend_from_slice(scripts);
    let mut inner = vec![0x85];
    inner.extend(header_of(fixture));
    inner.push(0x81);
    inner.extend(body);
    inner.push(0x81);
    inner.extend(ws);
    inner.extend([0xa0, 0x80]); // aux {}, invalid []
    let mut full = vec![0x82, era_index];
    full.extend(inner);
    full
}

fn decodes(cbor: &[u8]) -> Result<(), String> {
    let b = decode_block(cbor).map_err(|e| e.to_string())?;
    assert_eq!(b.transactions.len(), 1);
    decode_block_minimal(cbor).map_err(|e| format!("minimal: {e}"))?;
    Ok(())
}

#[test]
fn a_repeated_plutus_script_decodes_in_alonzo() {
    decodes(&block("alonzo", 5, 3, &scripts(1, false))).expect("a single script (control)");
    decodes(&block("alonzo", 5, 3, &scripts(2, false)))
        .expect("Alonzo: `scriptDecoder` is `Map.fromList`, a repeat collapses");
    decodes(&block("alonzo", 5, 3, &scripts(5, false))).expect("Alonzo: five copies");
}

#[test]
fn a_repeated_plutus_script_decodes_in_babbage() {
    for key in [3u8, 6] {
        decodes(&block("babbage", 6, key, &scripts(1, false))).expect("a single script (control)");
        decodes(&block("babbage", 6, key, &scripts(2, false)))
            .unwrap_or_else(|e| panic!("Babbage key {key}: a repeat collapses: {e}"));
    }
}

#[test]
fn a_repeated_plutus_script_is_refused_from_conway() {
    for key in [3u8, 6, 7] {
        decodes(&block("conway", 7, key, &scripts(1, true))).expect("a single script (control)");
        assert!(
            decodes(&block("conway", 7, key, &scripts(2, true))).is_err(),
            "Conway key {key}: `decodeMapLikeEnforceNoDuplicates` refuses a repeat"
        );
        assert!(
            decodes(&block("conway", 7, key, &scripts(2, false))).is_err(),
            "Conway key {key}: untagged, too"
        );
    }
}
