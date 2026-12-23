//! The files that `transaction build`, `build-raw`, `sign`, `witness` and `assemble` exchange: a
//! whole Conway transaction in a text envelope, as cardano-cli 11.7 writes it, signed or not.

use super::min_fee::{check_type, elements, entries};
use super::transaction::{write_tagged_set, write_vkey_witness_set};
use anyhow::{bail, ensure, Context, Result};
use dugite_primitives::hash::{blake2b_224_tagged, Hash28};
use minicbor::Decoder;
use serde_json::Value;
use std::path::Path;

/// `null`: no auxiliary data
const NONE: [u8; 1] = [0xf6];
const EMPTY: &str = "the witness set has an empty list of signatures or scripts";

pub(super) struct TxFile {
    /// The bytes of the body, which the transaction id and the signatures are over
    pub body: Vec<u8>,
    /// Verification key and signature
    pub signatures: Vec<(Vec<u8>, Vec<u8>)>,
    /// The other entries of the witness set, key and value
    witnesses: Vec<(u64, Vec<u8>)>,
    valid: bool,
    auxiliary_data: Vec<u8>,
}

impl TxFile {
    /// A transaction that nobody has signed. `witnesses` is a witness set.
    pub fn new(body: Vec<u8>, witnesses: &[u8], auxiliary_data: Option<Vec<u8>>) -> Result<Self> {
        let mut file = Self {
            body,
            signatures: Vec::new(),
            witnesses: Vec::new(),
            valid: true,
            auxiliary_data: auxiliary_data.unwrap_or(NONE.to_vec()),
        };
        for (key, value) in entries(witnesses)? {
            if key == 0 {
                let signatures = elements(value)?;
                ensure!(!signatures.is_empty(), "{EMPTY}");
                for signature in signatures {
                    file.signatures.push(read_signature(signature)?);
                }
                continue;
            }
            ensure!(
                file.witnesses.iter().all(|(other, _)| *other != key),
                "the witness set has the key {key} twice"
            );
            file.witnesses.push((key, tagged(key, value)?));
        }
        Ok(file)
    }

    /// Also reads the files of earlier versions of dugite-cli: only the body, with the scripts and
    /// the auxiliary data in fields of their own.
    pub fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("no transaction in {}", path.display()))
    }

    fn parse(text: &str) -> Result<Self> {
        let envelope: Value = serde_json::from_str(text)?;
        check_type(envelope["type"].as_str())?;
        let field = |name: &str| envelope[name].as_str().map(hex::decode).transpose();
        let cbor = field("cborHex")?.context("cborHex is missing")?;
        if envelope["type"] == "TxBodyConway" {
            ensure!(
                Decoder::new(&cbor).map().is_ok(),
                "a transaction body is a map"
            );
            let witnesses = field("plutusWitnessesCborHex")?;
            let witnesses = witnesses.filter(|witnesses| !witnesses.is_empty());
            return Self::new(
                cbor,
                witnesses.as_deref().unwrap_or(&[0xa0]),
                field("auxiliaryDataCborHex")?,
            );
        }
        let (body, witnesses, valid, auxiliary_data) = match elements(&cbor)?[..] {
            [body, witnesses, valid, auxiliary_data] => {
                let valid = Decoder::new(valid).bool()?;
                (body, witnesses, valid, auxiliary_data)
            }
            // The form without the flag, which is then true
            [body, witnesses, auxiliary_data] => (body, witnesses, true, auxiliary_data),
            _ => bail!("a transaction has four parts"),
        };
        let mut file = Self::new(body.to_vec(), witnesses, Some(auxiliary_data.to_vec()))?;
        file.valid = valid;
        Ok(file)
    }

    /// The whole transaction: `[body, witness set, valid, auxiliary data]`.
    ///
    /// cardano-ledger rev 95b369053fd3,
    /// `eras/alonzo/impl/src/Cardano/Ledger/Alonzo/TxWits.hs` L535-549 writes the keys of the
    /// witness set in the order 0, 2, 1, 3, 6, 7, 8, 4, 5, and leaves out an empty field
    /// (`Omit null`): an empty key 0 does not decode in Conway.
    pub fn cbor(&self) -> Vec<u8> {
        const ORDER: [u64; 8] = [2, 1, 3, 6, 7, 8, 4, 5];
        let mut witnesses: Vec<_> = self.witnesses.iter().collect();
        witnesses.sort_by_key(|(key, _)| ORDER.iter().position(|other| other == key));

        let mut cbor = vec![0x84];
        cbor.extend(&self.body);
        let keys = witnesses.len() + usize::from(!self.signatures.is_empty());
        minicbor::Encoder::new(&mut cbor)
            .map(keys as u64)
            .expect("infallible");
        if !self.signatures.is_empty() {
            cbor.extend(dugite_serialization::encode_uint(0));
            write_vkey_witness_set(&mut cbor, &self.signatures);
        }
        for (key, value) in witnesses {
            cbor.extend(dugite_serialization::encode_uint(*key));
            cbor.extend(value);
        }
        cbor.push(if self.valid { 0xf5 } else { 0xf4 });
        cbor.extend(&self.auxiliary_data);
        cbor
    }

    pub fn write(&self, path: &Path) -> Result<()> {
        write_envelope(path, "Tx ConwayEra", "Ledger Cddl Format", &self.cbor())
    }
}

/// `[verification key, signature]`, as in a witness set and in a witness file.
pub(super) fn read_signature(cbor: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let [key, signature] = elements(cbor)?[..] else {
        bail!("a key witness has two parts");
    };
    let bytes = |cbor: &[u8], length: usize| -> Result<Vec<u8>> {
        let bytes = Decoder::new(cbor).bytes()?;
        ensure!(bytes.len() == length, "{} bytes, not {length}", bytes.len());
        Ok(bytes.to_vec())
    };
    Ok((
        bytes(key, 32).context("the verification key of a witness")?,
        bytes(signature, 64).context("the signature of a witness")?,
    ))
}

/// A set of Byron witnesses or scripts gets its tag, as cardano-cli 11.7 gives it when it writes the
/// witness set anew. Like cardano-cli, this refuses an empty set and a Plutus script given twice,
/// and writes a native script or a Byron witness with the same bytes once. The datums and redeemers
/// keep their bytes: the body has a hash over them.
///
/// Scripts are written in the order of their hashes, `Map.elems` of the `Map ScriptHash` they are
/// kept in (cardano-ledger 8af7a3a915 `Alonzo/TxWits.hs` L541, L557).
fn tagged(key: u64, value: &[u8]) -> Result<Vec<u8>> {
    if !matches!(key, 1 | 2 | 3 | 6 | 7) {
        return Ok(value.to_vec());
    }
    let mut set: Vec<Vec<u8>> = Vec::new();
    for element in elements(value)? {
        if !set.iter().any(|other| other == element) {
            set.push(element.to_vec());
        } else if !matches!(key, 1 | 2) {
            bail!("the witness set has a Plutus script twice");
        }
    }
    ensure!(!set.is_empty(), "{EMPTY}");
    let language = match key {
        1 => Some(0),
        3 => Some(1),
        6 => Some(2),
        7 => Some(3),
        _ => None,
    };
    if let Some(language) = language {
        let mut scripts = Vec::new();
        for element in set {
            scripts.push((script_hash(language, &element)?, element));
        }
        scripts.sort();
        set = scripts.into_iter().map(|(_, element)| element).collect();
    }
    let mut tagged = Vec::new();
    write_tagged_set(&mut tagged, &set);
    Ok(tagged)
}

/// The hash of a script of a witness set: over a native script as it is written, or over the
/// bytes in a Plutus script's byte string.
fn script_hash(language: u8, element: &[u8]) -> Result<Hash28> {
    if language == 0 {
        return Ok(blake2b_224_tagged(0, element));
    }
    let mut script = Vec::new();
    for chunk in Decoder::new(element).bytes_iter()? {
        script.extend_from_slice(chunk?);
    }
    Ok(blake2b_224_tagged(language, &script))
}

pub(super) fn write_envelope(
    path: &Path,
    kind: &str,
    description: &str,
    cbor: &[u8],
) -> Result<()> {
    let envelope = serde_json::json!({
        "type": kind,
        "description": description,
        "cborHex": hex::encode(cbor),
    });
    std::fs::write(path, serde_json::to_string_pretty(&envelope)?)
        .with_context(|| format!("cannot write {}", path.display()))
}
