//! The files that the `transaction` commands exchange: a whole Conway transaction in a text
//! envelope, as cardano-cli 11.7 writes it, signed or not.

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

/// The type of a file with one signature
pub(super) const WITNESS_TYPE: &str = "TxWitness ConwayEra";

/// The parts of a text envelope.
pub(super) struct Envelope {
    file: String,
    pub kind: String,
    /// The bytes as they are in the file
    pub cbor: Vec<u8>,
    fields: Value,
}

impl Envelope {
    pub fn read(path: &Path) -> Result<Self> {
        let file = path.display().to_string();
        let text = std::fs::read_to_string(path).with_context(|| format!("cannot read {file}"))?;
        let parse = || -> Result<Self> {
            let fields: Value = serde_json::from_str(&text)?;
            let kind = fields["type"].as_str();
            let kind = kind.context("the file has no \"type\"")?.to_owned();
            let cbor = fields["cborHex"].as_str().context("cborHex is missing")?;
            Ok(Self {
                file: file.clone(),
                kind,
                cbor: hex::decode(cbor)?,
                fields,
            })
        };
        parse().with_context(|| file.clone())
    }

    /// Whether the file has only a body, as earlier versions of dugite-cli wrote it, with the
    /// scripts and the auxiliary data in fields of their own.
    pub fn is_body(&self) -> bool {
        self.kind == "TxBodyConway"
    }

    /// The Conway transaction in it.
    pub fn transaction(&self) -> Result<TxFile> {
        self.parse_transaction()
            .with_context(|| format!("no transaction in {}", self.file))
    }

    /// The whole transaction as a node takes it, its parts byte for byte. The form without the
    /// validity flag gets it, true: cardano-ledger reads that form in a file (rev 95b369053fd3,
    /// `Alonzo/Tx.hs` L592-604) but always writes four parts (L540-556), and a Conway node takes
    /// no other.
    pub fn submission(&self) -> Result<Vec<u8>> {
        let mut parts = elements(&self.cbor)?;
        if parts.len() == 3 {
            parts.insert(2, &[0xf5]);
        }
        ensure!(parts.len() == 4, "a transaction has four parts");
        Ok([&[0x84][..], &parts.concat()].concat())
    }

    /// The signature in it. cardano-cli 11.7 takes this type only for a Conway transaction, and
    /// `[0, witness]` as well as the witness alone; `[1, ..]` is of a Byron address.
    pub fn signature(&self) -> Result<(Vec<u8>, Vec<u8>)> {
        let parse = || -> Result<_> {
            ensure!(
                self.kind != "TxWitness ShelleyEra",
                "the type is \"{}\", not \"{WITNESS_TYPE}\": dugite-cli 2.8 and earlier wrote it, \
                 make the file again with `transaction witness`",
                self.kind
            );
            ensure!(
                self.kind == WITNESS_TYPE,
                "the type is \"{}\", not \"{WITNESS_TYPE}\"",
                self.kind
            );
            let [tag, witness] = elements(&self.cbor)?[..] else {
                bail!("a key witness has two parts");
            };
            match Decoder::new(tag).u64() {
                Ok(0) => read_signature(witness),
                Ok(1) => bail!("the witness of a Byron address is not supported"),
                Ok(other) => bail!("{other} is no kind of witness"),
                Err(_) => read_signature(&self.cbor),
            }
        };
        parse().with_context(|| format!("no key witness in {}", self.file))
    }

    fn parse_transaction(&self) -> Result<TxFile> {
        check_type(Some(&self.kind))?;
        if self.is_body() {
            let field = |name: &str| self.fields[name].as_str().map(hex::decode).transpose();
            ensure!(
                Decoder::new(&self.cbor).map().is_ok(),
                "a transaction body is a map"
            );
            let witnesses = field("plutusWitnessesCborHex")?;
            let witnesses = witnesses.filter(|witnesses| !witnesses.is_empty());
            return TxFile::new(
                self.cbor.clone(),
                witnesses.as_deref().unwrap_or(&[0xa0]),
                field("auxiliaryDataCborHex")?,
            );
        }
        let (body, witnesses, valid, auxiliary_data) = match elements(&self.cbor)?[..] {
            [body, witnesses, valid, auxiliary_data] => {
                let valid = Decoder::new(valid).bool()?;
                (body, witnesses, valid, auxiliary_data)
            }
            // The form without the flag, which is then true
            [body, witnesses, auxiliary_data] => (body, witnesses, true, auxiliary_data),
            _ => bail!("a transaction has four parts"),
        };
        let mut file = TxFile::new(body.to_vec(), witnesses, Some(auxiliary_data.to_vec()))?;
        file.valid = valid;
        Ok(file)
    }
}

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

    pub fn read(path: &Path) -> Result<Self> {
        Envelope::read(path)?.transaction()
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

    /// Say that a Plutus script fails, or that none does.
    pub fn set_valid(&mut self, valid: bool) {
        self.valid = valid;
    }

    pub fn write(&self, path: &Path) -> Result<()> {
        write_transaction(path, &self.cbor())
    }

    /// With all map keys sorted and no open lengths (RFC 7049, section 3.9).
    ///
    /// As in cardano-cli 11.7 the hashes in the body stay those over the bytes before that. If the
    /// new form changes what one of them covers, no node takes the transaction.
    pub fn write_canonical(&self, path: &Path) -> Result<()> {
        let hashed = self
            .witnesses
            .iter()
            .filter(|(key, _)| matches!(key, 4 | 5));
        for value in hashed.map(|(_, value)| value).chain([&self.auxiliary_data]) {
            if canonical(value)? != *value {
                eprintln!(
                    "Warning: --out-canonical-cbor changes the datums, redeemers or auxiliary data, \
                     but not their hash in the transaction body. A node refuses this transaction."
                );
                break;
            }
        }
        write_transaction(path, &canonical(&self.cbor())?)
    }
}

fn canonical(cbor: &[u8]) -> Result<Vec<u8>> {
    super::sub_transaction::reencode(cbor, true, false)
}

fn write_transaction(path: &Path, cbor: &[u8]) -> Result<()> {
    write_envelope(path, "Tx ConwayEra", "Ledger Cddl Format", cbor)
}

/// `[verification key, signature]`, as in a witness set and in a witness file.
fn read_signature(cbor: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// cardano-cli 11.7.0.0 makes the same four parts of the three.
    #[test]
    fn a_transaction_is_submitted_with_its_validity_flag() {
        let envelope = |cbor: &str| Envelope {
            file: "x".into(),
            kind: "Tx ConwayEra".into(),
            cbor: hex::decode(cbor).unwrap(),
            fields: Value::Null,
        };
        // A fee of 5 that takes more bytes than it needs: the transaction id is over these bytes.
        let body = "a1021805";
        for (file, sent) in [
            (format!("83{body}a0f6"), format!("84{body}a0f5f6")),
            (format!("84{body}a0f5f6"), format!("84{body}a0f5f6")),
            (format!("84{body}a0f4f6"), format!("84{body}a0f4f6")),
        ] {
            assert_eq!(hex::encode(envelope(&file).submission().unwrap()), sent);
        }
        envelope(&format!("82{body}a0")).submission().unwrap_err();
    }
}
