//! `query utxo` in the forms of cardano-cli 11.7.0.0.
//!
//! What is printed for an output depends on the era of the node, given as its hard-fork index
//! (Shelley 1, Allegra 2, Mary 3, Alonzo 4, Babbage 5): no datum before Alonzo, and no inline datum
//! or reference script before Babbage.

use super::ledger_json::{object, or_null, string};
use super::tx_metadata::Json;
use super::utxo_reply::UtxoEntry;
use anyhow::{bail, Result};
use dugite_primitives::address::Address;
use dugite_primitives::hash::blake2b_256;
use dugite_primitives::haskell_show::haskell_show_str;
use dugite_primitives::transaction::{OutputDatum, PlutusData, ScriptRef, TransactionOutput};
use dugite_primitives::value::Value;
use std::fmt::Write as _;

const MARY: u32 = 3;
const ALONZO: u32 = 4;
const BABBAGE: u32 = 5;

/// An output that the era cannot have is an error, as in cardano-cli, and not printed without the
/// part that has no place in the era's form.
pub(super) fn check_era(entries: &[UtxoEntry], era: u32) -> Result<()> {
    for UtxoEntry { input, output } in entries {
        let foreign = if era < BABBAGE && !output.is_legacy {
            "an output in the form of Babbage"
        } else if era < ALONZO && !matches!(output.datum, OutputDatum::None) {
            "a datum hash"
        } else if era < MARY && !output.value.multi_asset.is_empty() {
            "native tokens"
        } else {
            continue;
        };
        bail!("UTxO reply: {input} has {foreign}, which the era of the node does not have");
    }
    Ok(())
}

/// An object with a field for each output, `<transaction id>#<index>`. The keys are in the order of
/// their text: `#10` before `#9`.
pub(super) fn json(entries: &[UtxoEntry], era: u32) -> Result<Json> {
    let outputs = entries
        .iter()
        .map(|entry| Ok((entry.input.to_string(), output_json(&entry.output, era)?)))
        .collect::<Result<_>>()?;
    Ok(Json::Object(outputs))
}

fn output_json(output: &TransactionOutput, era: u32) -> Result<Json> {
    let inline = match &output.datum {
        OutputDatum::InlineDatum { data, raw_cbor } => Some((data, datum_bytes(data, raw_cbor))),
        OutputDatum::None | OutputDatum::DatumHash(_) => None,
    };
    let mut fields = vec![
        ("address", string(address_text(&output.address)?)),
        ("value", value_json(&output.value)),
    ];
    if era >= ALONZO {
        // The datum of a hash, which a node does not have.
        fields.push(("datum", Json::Null));
    }
    if era >= BABBAGE {
        let script = output.script_ref.as_ref().map(script_json);
        fields.push(("referenceScript", or_null(script)));
    }
    match inline {
        Some((data, bytes)) => fields.extend([
            ("inlineDatum", datum_json(data)),
            ("inlineDatumRaw", string(hex::encode(&bytes))),
            ("inlineDatumhash", string(blake2b_256(&bytes).to_hex())),
        ]),
        None => {
            if era >= BABBAGE {
                fields.extend([("inlineDatum", Json::Null), ("inlineDatumRaw", Json::Null)]);
            }
            if era >= ALONZO {
                let hash = match &output.datum {
                    OutputDatum::DatumHash(hash) => string(hash.to_hex()),
                    _ => Json::Null,
                };
                fields.push(("datumhash", hash));
            }
        }
    }
    Ok(Json::Object(
        fields
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .collect(),
    ))
}

fn address_text(address: &Address) -> Result<String> {
    let bytes = address.to_bytes();
    let Some(network) = address
        .network_id()
        .filter(|_| !matches!(address, Address::Byron(_)))
    else {
        return Ok(bs58::encode(bytes).into_string());
    };
    let prefix = bech32::Hrp::parse(network.bech32_hrp_addr())?;
    Ok(bech32::encode::<bech32::Bech32>(prefix, &bytes)?)
}

/// The datum as the output has it: its hash is that of these bytes.
fn datum_bytes(data: &PlutusData, raw: &Option<Vec<u8>>) -> Vec<u8> {
    raw.clone()
        .unwrap_or_else(|| dugite_serialization::encode_plutus_data(data))
}

/// A datum in the detailed schema (`ScriptDataJsonDetailedSchema`).
fn datum_json(data: &PlutusData) -> Json {
    let list = |items: &[PlutusData]| Json::Array(items.iter().map(datum_json).collect());
    match data {
        PlutusData::Integer(n) => object([("int", Json::Number(n.to_string()))]),
        PlutusData::Bytes(bytes) => object([("bytes", string(hex::encode(bytes)))]),
        PlutusData::List(items) => object([("list", list(items))]),
        PlutusData::Map(entries) => {
            let entries = entries
                .iter()
                .map(|(k, v)| object([("k", datum_json(k)), ("v", datum_json(v))]));
            object([("map", Json::Array(entries.collect()))])
        }
        PlutusData::Constr(constructor, fields) => object([
            ("constructor", Json::Number(constructor.to_string())),
            ("fields", list(fields)),
        ]),
    }
}

/// `ScriptInAnyLang`: the script as a text envelope. cardano-cli writes a native script anew, not
/// with the bytes it was read from.
fn script_json(script: &ScriptRef) -> Json {
    let plutus = |version: u8, bytes: &[u8]| {
        (
            format!("PlutusScriptV{version}"),
            format!("PlutusScriptLanguage PlutusScriptV{version}"),
            hex::encode(bytes),
        )
    };
    let (kind, language, bytes) = match script {
        ScriptRef::NativeScript { script, .. } => (
            "SimpleScript".to_string(),
            "SimpleScriptLanguage".to_string(),
            hex::encode(dugite_serialization::encode_native_script(script)),
        ),
        ScriptRef::PlutusV1(bytes) => plutus(1, bytes),
        ScriptRef::PlutusV2(bytes) => plutus(2, bytes),
        ScriptRef::PlutusV3(bytes) => plutus(3, bytes),
        ScriptRef::PlutusV4(bytes) => plutus(4, bytes),
    };
    object([
        (
            "script",
            object([
                ("cborHex", string(bytes)),
                ("description", string("")),
                ("type", string(kind)),
            ]),
        ),
        ("scriptLanguage", string(language)),
    ])
}

fn value_json(value: &Value) -> Json {
    let number = |n: u64| Json::Number(n.to_string());
    let policies = value.multi_asset.iter().map(|(policy, assets)| {
        let assets = assets
            .iter()
            .map(|(name, quantity)| (hex::encode(&name.0), number(*quantity)))
            .collect();
        (policy.to_hex(), Json::Object(assets))
    });
    let lovelace = ("lovelace".to_string(), number(value.coin.0));
    Json::Object(std::iter::once(lovelace).chain(policies).collect())
}

/// The table of `--output-text`, in the ledger's order.
pub(super) fn text(entries: &[UtxoEntry], era: u32) -> String {
    let mut out = format!(
        "{:27}TxHash{:33}TxIx        Amount\n{}\n",
        "",
        "",
        "-".repeat(86)
    );
    for UtxoEntry { input, output } in entries {
        let mut row = format!(
            "{}{:>6}        {} lovelace",
            input.transaction_id.to_hex(),
            input.index,
            output.value.coin.0
        );
        for (policy, assets) in &output.value.multi_asset {
            for (name, quantity) in assets {
                // Writing to a string cannot fail.
                let _ = write!(row, " + {quantity} {}", policy.to_hex());
                if !name.0.is_empty() {
                    let _ = write!(row, ".{}", hex::encode(&name.0));
                }
            }
        }
        match &output.datum {
            OutputDatum::None if era < ALONZO => {}
            OutputDatum::None => row.push_str(" + NoDatum"),
            OutputDatum::DatumHash(hash) => {
                let _ = write!(row, " + DatumHash (SafeHash \"{}\")", hash.to_hex());
            }
            OutputDatum::InlineDatum { data, raw_cbor } => {
                let bytes = datum_bytes(data, raw_cbor);
                row.push_str(" + Datum ");
                row.push_str(&haskell_show_str(bytes.into_iter().map(char::from)));
            }
        }
        out.push_str(&row);
        out.push('\n');
    }
    out
}

/// The outputs as the ledger writes a `UTxO`: a map, without a length above 23 entries.
pub(super) fn cbor(entries: &[UtxoEntry]) -> Vec<u8> {
    let (mut out, end): (Vec<u8>, &[u8]) = match u8::try_from(entries.len()) {
        Ok(len) if len < 24 => (vec![0xa0 | len], &[]),
        _ => (vec![0xbf], &[0xff]),
    };
    for UtxoEntry { input, output } in entries {
        let mut output = output.clone();
        if let Some(ScriptRef::NativeScript { raw_cbor, .. }) = &mut output.script_ref {
            *raw_cbor = None;
        }
        out.extend(dugite_serialization::encode_tx_input(input));
        out.extend(dugite_serialization::encode_ledger_transaction_output(
            &output,
        ));
    }
    out.extend(end);
    out
}
