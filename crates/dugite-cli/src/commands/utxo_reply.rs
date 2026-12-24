//! Decoding of a LocalStateQuery UTxO reply (`GetUTxOByTxIn`, `GetUTxOByAddress`,
//! `GetUTxOWhole`).
//!
//! The reply is `MsgResult [4, result]`, with `result` wrapped in the HFC success form
//! `[utxo]`, and `utxo` is Haskell's `UTxO era` = `Map TxIn (TxOut era)` (cardano-ledger
//! f649f975 `libs/cardano-ledger-core/src/Cardano/Ledger/State/UTxO.hs:92`, `:112`). Every
//! consumer in the CLI reads it through [`decode_utxo_reply`], so they all accept what a
//! node actually sends:
//!
//! * the map is definite, or indefinite above 23 entries (`encodeMap`,
//!   `libs/cardano-ledger-binary/src/Cardano/Ledger/Binary/Encoding/Encoder.hs:397-407`);
//! * each output is in whichever of the three forms `EncCBOR (BabbageTxOut era)` chooses
//!   (`eras/babbage/impl/src/Cardano/Ledger/Babbage/TxOut.hs:501-506`): the Shelley
//!   `[address, value]`, the Alonzo `[address, value, datum_hash]`, or the Babbage map
//!   `{0: address, 1: value, 2?: datum_option, 3?: script_ref}`.
//!
//! Outputs are decoded by the serialization crate's own output decoder, not by a second
//! hand-written one here.

use anyhow::{anyhow, bail, Result};
use dugite_primitives::transaction::{ScriptRef, TransactionInput, TransactionOutput};

/// The output-decoder era of Shelley and Allegra
const LOVELACE_ONLY: u16 = 2;

/// The output-decoder era (`decode_transaction_output`'s era id) for a reply from a node whose
/// current era has hard-fork index `hfc_era_index` (`GetCurrentEra`).
///
/// cardano-cli asks the node for its current era first and decodes the UTxO reply as
/// `UTxO era`, so each output goes through that era's own `TxOut` decoder. The decoders
/// differ: a Dijkstra output may carry a PlutusV4 reference script, which the Conway decoder
/// refuses (cardano-ledger 95b369053fd3 `eras/conway/impl/src/Cardano/Ledger/Conway/Scripts.hs:100-105`),
/// and a Babbage output cannot carry PlutusV3. Conway refuses a policy without tokens, which Mary to
/// Babbage leave out. The ids are the hard-fork indices, but Shelley (1) has the outputs of
/// Allegra (2): an address and lovelace. cardano-cli 11.7.0.0 refuses Byron (0) and an era after
/// Dijkstra (7), which it does not know.
pub(crate) fn reply_output_era(hfc_era_index: u32) -> Result<u16> {
    match hfc_era_index {
        1 | 2 => Ok(LOVELACE_ONLY),
        3..=7 => Ok(hfc_era_index as u16),
        0 => bail!("the node is in the Byron era, which has no UTxO query"),
        era => bail!("the node is in era {era}, which this dugite-cli does not know"),
    }
}

/// Ask the node for its current era and return the output-decoder era for its UTxO replies.
pub(crate) async fn query_reply_output_era(client: &mut dugite_network::N2CClient) -> Result<u16> {
    let era = client
        .query_era()
        .await
        .map_err(|e| anyhow!("Failed to query the current era: {e}"))?;
    reply_output_era(era)
}

/// One entry of a UTxO reply.
#[derive(Debug, Clone)]
pub(crate) struct UtxoEntry {
    pub input: TransactionInput,
    pub output: TransactionOutput,
}

/// Decode a full `MsgResult` UTxO reply as the N2C client returns it, reading each output
/// with the decoder of `output_era` (see [`reply_output_era`]).
pub(crate) fn decode_utxo_reply(raw: &[u8], output_era: u16) -> Result<Vec<UtxoEntry>> {
    let mut d = minicbor::Decoder::new(raw);
    match d.array() {
        Ok(Some(2)) => {}
        Ok(other) => bail!("Expected MsgResult array(2), got array({other:?})"),
        Err(e) => bail!("Expected MsgResult array(2): {e}"),
    }
    let tag = d
        .u32()
        .map_err(|e| anyhow!("Expected MsgResult tag: {e}"))?;
    if tag != 4 {
        bail!("Expected MsgResult tag 4, got {tag}");
    }

    // HFC `EitherMismatch` success is `[result]`; a mismatch is `[era1, era2]`.  The result
    // itself is a map, so a leading array can only be a wrapper.  `[1, result]` is the older
    // success form the CLI's other decoders also accept (`enter_msg_result`).
    let pos = d.position();
    match d.array() {
        Ok(Some(1)) => {}
        Ok(Some(2)) => {
            if d.datatype().map_err(|e| anyhow!("UTxO reply: {e}"))? != minicbor::data::Type::U8
                || d.u8().ok() != Some(1)
            {
                bail!("The node answered with an era mismatch, not a UTxO set");
            }
        }
        _ => d.set_position(pos),
    }

    let mut entries = Vec::new();
    let len = d
        .map()
        .map_err(|e| anyhow!("UTxO reply: expected a map: {e}"))?;
    let mut remaining = len;
    loop {
        match remaining {
            Some(0) => break,
            Some(ref mut n) => *n -= 1,
            None => {
                if d.datatype().map_err(|e| anyhow!("UTxO reply: {e}"))?
                    == minicbor::data::Type::Break
                {
                    d.skip().map_err(|e| anyhow!("UTxO reply: {e}"))?;
                    break;
                }
            }
        }
        let key = item_span(&mut d, raw, "transaction input")?;
        let input = dugite_serialization::decode_transaction_input(key)
            .map_err(|e| anyhow!("UTxO reply: bad transaction input: {e}"))?;
        // `TxIx` is a `Word16` in cardano-ledger; the decoder above takes 32 bits.
        if input.index > u32::from(u16::MAX) {
            bail!("UTxO reply: the output index of {input} does not fit 16 bits");
        }
        let value = item_span(&mut d, raw, "transaction output")?;
        let output = dugite_serialization::decode_transaction_output(output_era, value)
            .map_err(|e| anyhow!("UTxO reply: bad output for {input}: {e}"))?;
        if output_era == LOVELACE_ONLY && value_is_a_list(value)? {
            bail!(
                "UTxO reply: {input} has native tokens or an empty map of them, which the era of \
                 the node does not have"
            );
        }
        entries.push(UtxoEntry { input, output });
    }
    if d.position() != raw.len() {
        bail!("UTxO reply: bytes after its end");
    }
    // A `Map` is in the order of its keys, whatever the order in the reply; the ledger's decoder
    // refuses a key that is there twice.
    entries.sort_by(|a, b| a.input.cmp(&b.input));
    if let Some(twice) = entries
        .windows(2)
        .find(|pair| pair[0].input == pair[1].input)
    {
        bail!("UTxO reply: {} is there twice", twice[0].input);
    }
    Ok(entries)
}

/// Whether an output `[address, value, ..]` has `[lovelace, tokens]` for its value. The decoder
/// above gives the same output for an empty map of tokens as for lovelace alone.
fn value_is_a_list(output: &[u8]) -> Result<bool> {
    use minicbor::data::Type;
    let mut d = minicbor::Decoder::new(output);
    d.array()?;
    d.skip()?;
    Ok(matches!(d.datatype()?, Type::Array | Type::ArrayIndef))
}

/// The bytes of the next CBOR item, consumed.
fn item_span<'a>(d: &mut minicbor::Decoder<'a>, raw: &'a [u8], what: &str) -> Result<&'a [u8]> {
    let start = d.position();
    d.skip()
        .map_err(|e| anyhow!("UTxO reply: truncated {what}: {e}"))?;
    Ok(&raw[start..d.position()])
}

/// A reference script's size as the ledger counts it for the reference-script fee and limits:
/// a native script's original bytes (`originalBytesSize`, `eras/conway/impl/src/Cardano/
/// Ledger/Conway/UTxO.hs:166-170`), or a Plutus script's program bytes.
pub(crate) fn script_ref_size(script_ref: &ScriptRef) -> u64 {
    match script_ref {
        ScriptRef::NativeScript { script, raw_cbor } => match raw_cbor {
            Some(bytes) => bytes.len() as u64,
            None => dugite_serialization::encode_native_script(script).len() as u64,
        },
        ScriptRef::PlutusV1(bytes)
        | ScriptRef::PlutusV2(bytes)
        | ScriptRef::PlutusV3(bytes)
        | ScriptRef::PlutusV4(bytes) => bytes.len() as u64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `[4, [{txin: output}]]` with one output carrying `#6.24(bytes [lang, bytes(de ad be ef)])`.
    fn reply_with_reference_script(lang: u8) -> Vec<u8> {
        let mut v = vec![0x82, 0x04, 0x81, 0xa1, 0x82, 0x58, 0x20];
        v.extend_from_slice(&[0xa1; 32]);
        v.push(0x00);
        v.extend_from_slice(&[0xa3, 0x00, 0x58, 0x1d, 0x61]);
        v.extend_from_slice(&[0xbb; 28]);
        v.extend_from_slice(&[0x01, 0x00, 0x03, 0xd8, 0x18, 0x47, 0x82, lang]);
        v.extend_from_slice(&[0x44, 0xde, 0xad, 0xbe, 0xef]);
        v
    }

    /// For the same two replies cardano-cli 11.7.0.0 prints `..#65535` and ends with
    /// `DeserialiseFailure 39 "expected word16"`.
    #[test]
    fn an_output_index_has_16_bits() {
        let reply = |index: u32| {
            let mut v = vec![0x82, 0x04, 0x81, 0xa1, 0x82, 0x58, 0x20];
            v.extend_from_slice(&[0x31; 32]);
            v.push(0x1a);
            v.extend_from_slice(&index.to_be_bytes());
            v.extend_from_slice(&[0x82, 0x58, 0x1d, 0x60]);
            v.extend_from_slice(&[0x11; 28]);
            v.push(0x01);
            v
        };
        let read = decode_utxo_reply(&reply(65_535), 6).expect("the last index");
        assert_eq!(read[0].input.index, 65_535);
        let refused = decode_utxo_reply(&reply(65_536), 6).unwrap_err();
        assert!(refused.to_string().contains("16 bits"), "{refused}");
    }

    #[test]
    fn the_reply_era_follows_the_nodes_current_era() {
        let known = [1, 2, 3, 4, 5, 6, 7].map(|era| reply_output_era(era).unwrap());
        assert_eq!(known, [2, 2, 3, 4, 5, 6, 7]);
        for era in [0, 8, 9, u32::MAX] {
            assert!(reply_output_era(era).is_err(), "{era}");
        }
    }

    /// A Dijkstra node's reply may hold a PlutusV4 reference script: it decodes under the
    /// Dijkstra decoder and is refused by the Conway one (cardano-ledger 95b369053fd3
    /// `eras/conway/impl/src/Cardano/Ledger/Conway/Scripts.hs:100-105`).
    #[test]
    fn a_dijkstra_reply_with_a_plutus_v4_reference_script_decodes_in_its_era() {
        let raw = reply_with_reference_script(4);
        let entries =
            decode_utxo_reply(&raw, reply_output_era(7).unwrap()).expect("Dijkstra reply");
        assert!(matches!(
            entries[0].output.script_ref,
            Some(ScriptRef::PlutusV4(_))
        ));
        assert_eq!(
            script_ref_size(entries[0].output.script_ref.as_ref().unwrap()),
            4
        );
        assert!(decode_utxo_reply(&raw, reply_output_era(6).unwrap()).is_err());
        // A Conway reply with a V3 script reads as before.
        assert!(decode_utxo_reply(&reply_with_reference_script(3), 6).is_ok());
    }
}
