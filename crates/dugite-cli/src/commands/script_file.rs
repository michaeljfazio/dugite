//! Script files, as cardano-api reads them.
//!
//! A file holds a text envelope with a Plutus script or a native script, or a native script as
//! JSON.
//!
//! Plutus scripts travel with one or with two CBOR byte strings around the flat program: compilers
//! write one, older cardano-cli versions two. The script on chain has exactly one, and the script
//! hash covers it. cardano-api therefore takes one byte string off, but only if another one is
//! inside (`removePlutusScriptDoubleEncoding`).

use super::transaction::{parse_json_native_script, PlutusVersion};
use super::tx_file::TxEra;
use super::tx_metadata::{parse_json, with_nesting_stack, Json};
use anyhow::{bail, Context, Result};
use dugite_primitives::hash::{blake2b_224_tagged, Hash28};
use dugite_serialization::encode_native_script;
use dugite_uplc::eval_redeemer::validate_script_well_formed;
use dugite_uplc::redeemer_resolve::ScriptLanguage;
use std::path::Path;

/// The protocol version whose builtins a script of a transaction may use, in every language: the
/// last one of the era. cardano-cli 12.0.0.0 took 0 to 100 in Conway and 0 to 105 in Dijkstra.
pub(super) const fn era_version(era: TxEra) -> u32 {
    match era {
        TxEra::Conway => 11,
        TxEra::Dijkstra => 12,
    }
}

/// The same for the commands that only take a hash. cardano-cli 12.0.0.0 has one answer for them in
/// both eras.
pub(super) const NEWEST_VERSION: u32 = era_version(TxEra::Dijkstra);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Script {
    /// The CBOR of the script
    Native(Vec<u8>),
    /// The bytes as they are on chain: one CBOR byte string around the flat program
    Plutus(PlutusVersion, Vec<u8>),
}

impl Script {
    /// Read `path` without a look at the program inside a Plutus script. cardano-cli does the same
    /// for reference scripts and for the scripts of credentials.
    pub(crate) fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read the script file '{}'", path.display()))?;
        Self::parse(&text).with_context(|| format!("no script in '{}'", path.display()))
    }

    /// Read `path` and refuse a Plutus script that does not decode at `protocol_version`.
    pub(crate) fn read_checked(path: &Path, protocol_version: u32) -> Result<Self> {
        let script = Self::read(path)?;
        script
            .check(protocol_version)
            .with_context(|| format!("no script in '{}'", path.display()))?;
        Ok(script)
    }

    fn parse(text: &str) -> Result<Self> {
        with_nesting_stack(|| {
            let json = parse_json(text).map_err(|e| anyhow::anyhow!("not JSON: {e}"))?;
            if let Some((kind, bytes)) = envelope(&json) {
                return Self::from_envelope(kind, bytes);
            }
            let script = parse_json_native_script(&json).context(
                "neither a text envelope (type, description and cborHex) nor a native script",
            )?;
            Ok(Self::Native(encode_native_script(&script)))
        })?
    }

    fn from_envelope(kind: &str, bytes: Vec<u8>) -> Result<Self> {
        let version = match kind {
            "PlutusScriptV1" => PlutusVersion::V1,
            "PlutusScriptV2" => PlutusVersion::V2,
            "PlutusScriptV3" => PlutusVersion::V3,
            "PlutusScriptV4" => PlutusVersion::V4,
            "SimpleScript" => {
                let script = dugite_serialization::decode_native_script_cbor(&bytes)
                    .map_err(|e| anyhow::anyhow!("not a native script: {e}"))?;
                // Of other encodings of the same script cardano-cli takes the hash of the file's
                // bytes in one command and that of its own encoding in the next.
                if encode_native_script(&script) != bytes {
                    bail!("the native script is not encoded as the ledger encodes it");
                }
                return Ok(Self::Native(bytes));
            }
            other => bail!(
                "unsupported script type '{other}', expected PlutusScriptV1, PlutusScriptV2, \
                 PlutusScriptV3, PlutusScriptV4 or SimpleScript"
            ),
        };
        Ok(Self::Plutus(version, without_double_encoding(bytes)))
    }

    fn check(&self, protocol_version: u32) -> Result<()> {
        let Self::Plutus(version, bytes) = self else {
            return Ok(());
        };
        let language = match version {
            PlutusVersion::V1 => ScriptLanguage::PlutusV1,
            PlutusVersion::V2 => ScriptLanguage::PlutusV2,
            PlutusVersion::V3 => ScriptLanguage::PlutusV3,
            PlutusVersion::V4 => ScriptLanguage::PlutusV4,
        };
        validate_script_well_formed(bytes, language, protocol_version)
            .map_err(|e| anyhow::anyhow!("the Plutus script does not decode: {e}"))
    }

    pub(crate) fn hash(&self) -> Hash28 {
        match self {
            Self::Native(cbor) => blake2b_224_tagged(0, cbor),
            Self::Plutus(version, bytes) => blake2b_224_tagged(version.tag(), bytes),
        }
    }

    /// `[language, script]`, what a reference script is on chain.
    pub(crate) fn reference_cbor(&self) -> Vec<u8> {
        let (tag, script) = match self {
            Self::Native(cbor) => (0, cbor.clone()),
            Self::Plutus(version, bytes) => (
                version.tag(),
                dugite_serialization::cbor::encode_bytes(bytes),
            ),
        };
        [&[0x82, tag][..], &script].concat()
    }
}

/// The type and the bytes of a text envelope. A file that lacks one of the three fields, or whose
/// `cborHex` is not hex, is no envelope: cardano-api then reads it as a native script, which may
/// have any other field.
fn envelope(json: &Json) -> Option<(&str, Vec<u8>)> {
    let Json::Object(fields) = json else {
        return None;
    };
    let text = |name| match fields.get(name)? {
        Json::String(text) => Some(text.as_str()),
        _ => None,
    };
    text("description")?;
    Some((text("type")?, hex::decode(text("cborHex")?).ok()?))
}

/// The content of the outer byte string, if that is itself a byte string.
fn without_double_encoding(bytes: Vec<u8>) -> Vec<u8> {
    let content = |cbor: &[u8]| {
        let content = minicbor::Decoder::new(cbor).bytes().ok()?;
        Some(content.to_vec())
    };
    match content(&bytes) {
        Some(inner) if content(&inner).is_some() => inner,
        _ => bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The default stack of a thread does not hold this many levels.
    #[test]
    fn a_deeply_nested_script_is_read() {
        let depth = 20_000;
        let text = [
            r#"{"type":"all","scripts":["#.repeat(depth).as_str(),
            r#"{"type":"after","slot":5}"#,
            "]}".repeat(depth).as_str(),
        ]
        .concat();
        let expected = ["820181".repeat(depth).as_str(), "820405"].concat();
        assert_eq!(
            Script::parse(&text).unwrap(),
            Script::Native(hex::decode(expected).unwrap())
        );
    }

    /// A flat program of `version` with the 4-bit term tag and the bits after it.
    fn plutus(version: PlutusVersion, minor: u8, term: &str) -> Script {
        let mut bits = format!("00000001{minor:08b}00000000{term}");
        while bits.len() % 8 != 7 {
            bits.push('0');
        }
        bits.push('1');
        let flat: Vec<u8> = (0..bits.len())
            .step_by(8)
            .map(|i| u8::from_str_radix(&bits[i..i + 8], 2).unwrap())
            .collect();
        let bytes = dugite_serialization::cbor::encode_bytes(&flat);
        Script::Plutus(version, bytes)
    }

    /// cardano-cli 12.0.0.0 took the builtins 0 to 100 in a Conway transaction and 0 to 105 in a
    /// Dijkstra one, for each language, and PlutusV4 only in Dijkstra.
    #[test]
    fn every_builtin_of_plutus_is_taken_in_every_language() {
        for (era, last) in [(TxEra::Conway, 100), (TxEra::Dijkstra, 105)] {
            for version in PlutusVersion::ALL {
                for minor in [0, 1] {
                    for builtin in 0..128 {
                        let script = plutus(version, minor, &format!("0111{builtin:07b}"));
                        let taken = script.check(era_version(era)).is_ok();
                        let has = version != PlutusVersion::V4 || era == TxEra::Dijkstra;
                        assert_eq!(
                            taken,
                            has && builtin <= last,
                            "{era:?} {version:?} 1.{minor} {builtin}"
                        );
                    }
                }
            }
        }
    }
}
