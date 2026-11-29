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

/// The era whose output decoder reads a reply.  The Conway decoder accepts all three
/// output forms, and every era a node can answer in (Babbage onwards) writes one of them.
const REPLY_OUTPUT_ERA: u16 = 6;

/// One entry of a UTxO reply.
#[derive(Debug, Clone)]
pub(crate) struct UtxoEntry {
    pub input: TransactionInput,
    pub output: TransactionOutput,
}

/// Decode a full `MsgResult` UTxO reply as the N2C client returns it.
pub(crate) fn decode_utxo_reply(raw: &[u8]) -> Result<Vec<UtxoEntry>> {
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
        let value = item_span(&mut d, raw, "transaction output")?;
        let output = dugite_serialization::decode_transaction_output(REPLY_OUTPUT_ERA, value)
            .map_err(|e| anyhow!("UTxO reply: bad output for {input}: {e}"))?;
        entries.push(UtxoEntry { input, output });
    }
    Ok(entries)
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
