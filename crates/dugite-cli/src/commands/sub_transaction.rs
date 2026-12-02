//! `dijkstra sub-transaction {build-raw, sign, witness, assemble, txid}`.
//!
//! Sources:
//! - cardano-cli 11.7.0.0 `EraBased/Transaction/SubTransaction/{Option,Run}.hs`
//!   (`runSubTransactionBuildRawCmd`, `constructSubTx`,
//!   `runSubTransactionSignCmd`, `runSubTransactionWitnessCmd`,
//!   `runSubTransactionAssembleCmd`, `runSubTransactionTxIdCmd`).
//! - cardano-api 11.12.0.0 `Cardano/Api/Experimental/Tx/Internal/
//!   SubTransaction.hs`: envelope types `"Unwitnessed SubTx DijkstraEra"` /
//!   `"Witnessed SubTx DijkstraEra"` (description `"Ledger Cddl Format"`);
//!   the id is the hash of the body; `signSubTx` adds key witnesses to the
//!   witness set and keeps the body bytes.
//! - cardano-ledger 95b369053fd3 `eras/dijkstra/impl/cddl/data/dijkstra.cddl`
//!   (`sub_transaction = [sub_transaction_body, transaction_witness_set,
//!   auxiliary_data / nil]`), `Dijkstra/TxBody.hs` `encodeTxBodyRaw
//!   DijkstraSubTxBodyRaw` (L521-547: the map-key ORDER of the body, which is
//!   not ascending), and `Alonzo/TxWits.hs` L535-549 (witness-set key order
//!   0, 2, 1, 3, 6, 7, 8, 4, 5; `WitVKey` sets ordered by key hash, then by
//!   signature hash, `Keys/WitVKey.hs` L71-81).
//!
//! # What `build-raw` implements
//!
//! Key-witnessed spending inputs, read-only reference inputs, outputs (ada,
//! multi-assets, `--tx-out-datum-hash`), validity bounds, certificates and
//! withdrawals without script witnesses, the treasury fields, key guards, and
//! `--out-canonical-cbor`. Every other cardano-cli 11.7 option (script
//! witnesses, datums other than a raw hash, minting, metadata, votes,
//! proposals, direct deposits, balance intervals, script and top-level
//! guards) is accepted by the parser and then REFUSED with an error naming
//! it: dugite-cli writes nothing rather than an output that could differ from
//! cardano-cli's.

use anyhow::{anyhow, bail, Result};
use minicbor::data::Type;
use minicbor::{Decoder, Encoder};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::cert_view::{decode_pool_registration, view_certificate, CertEra, PoolParams};

pub const UNSIGNED_TYPE: &str = "Unwitnessed SubTx DijkstraEra";
pub const SIGNED_TYPE: &str = "Witnessed SubTx DijkstraEra";
const LEDGER_DESCR: &str = "Ledger Cddl Format";
const WITNESS_TYPE: &str = "TxWitness DijkstraEra";
const WITNESS_DESCR: &str = "Key Witness ShelleyEra";

#[derive(clap::Args, Debug)]
pub struct SubTransactionCmd {
    #[command(subcommand)]
    command: SubTransactionSubcommand,
}

#[derive(clap::Subcommand, Debug)]
enum SubTransactionSubcommand {
    /// Build an unsigned sub-transaction (low-level, inconvenient)
    #[command(disable_help_flag = false)]
    BuildRaw {
        /// The cardano-cli 11.7.0.0 `sub-transaction build-raw` options, in
        /// order (the order matters: datum options attach to the output
        /// being built, guards keep their order).
        #[arg(
            num_args = 0..,
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "OPTIONS"
        )]
        args: Vec<String>,
    },
    /// Sign a sub-transaction
    Sign {
        /// Input filepath of the JSON unsigned sub-transaction. Use `-` to
        /// read from standard input.
        #[arg(long = "sub-tx-file", value_name = "FILEPATH")]
        sub_tx_file: PathBuf,
        /// Input filepath of the signing key.
        #[arg(long = "signing-key-file", value_name = "FILEPATH")]
        signing_key_file: Vec<PathBuf>,
        /// Output filepath of the JSON signed sub-transaction.
        #[arg(long = "out-file", value_name = "FILEPATH")]
        out_file: PathBuf,
    },
    /// Create a sub-transaction key witness
    Witness {
        /// Input filepath of the JSON unsigned sub-transaction. Use `-` to
        /// read from standard input.
        #[arg(long = "sub-tx-file", value_name = "FILEPATH")]
        sub_tx_file: PathBuf,
        /// Input filepath of the signing key.
        #[arg(long = "signing-key-file", value_name = "FILEPATH")]
        signing_key_file: PathBuf,
        /// The output file.
        #[arg(long = "out-file", value_name = "FILEPATH")]
        out_file: PathBuf,
    },
    /// Assemble an unsigned sub-transaction and key witnesses into a signed
    /// sub-transaction
    Assemble {
        /// Input filepath of the JSON unsigned sub-transaction. Use `-` to
        /// read from standard input.
        #[arg(long = "sub-tx-file", value_name = "FILEPATH")]
        sub_tx_file: PathBuf,
        /// Filepath of the witness. Use `-` to read from standard input.
        #[arg(long = "witness-file", value_name = "FILEPATH")]
        witness_file: Vec<PathBuf>,
        /// Output filepath of the JSON signed sub-transaction.
        #[arg(long = "out-file", value_name = "FILEPATH")]
        out_file: PathBuf,
    },
    /// Print a sub-transaction identifier.
    Txid {
        /// Input filepath of the JSON unsigned sub-transaction. Use `-` to
        /// read from standard input.
        #[arg(
            long = "sub-tx-file",
            value_name = "FILEPATH",
            conflicts_with = "signed_sub_tx_file"
        )]
        sub_tx_file: Option<PathBuf>,
        /// Input filepath of the JSON signed sub-transaction. Use `-` to read
        /// from standard input.
        #[arg(long = "signed-sub-tx-file", value_name = "FILEPATH")]
        signed_sub_tx_file: Option<PathBuf>,
        /// Format output to JSON (default).
        #[arg(long = "output-json", conflicts_with_all = ["output_text", "output_yaml"])]
        output_json: bool,
        /// Format output to TEXT.
        #[arg(long = "output-text", conflicts_with = "output_yaml")]
        output_text: bool,
        /// Format output to YAML.
        #[arg(long = "output-yaml")]
        output_yaml: bool,
    },
}

impl SubTransactionCmd {
    pub fn run(self) -> Result<()> {
        match self.command {
            SubTransactionSubcommand::BuildRaw { args } => build_raw(&args),
            SubTransactionSubcommand::Sign {
                sub_tx_file,
                signing_key_file,
                out_file,
            } => sign(&sub_tx_file, &signing_key_file, &out_file),
            SubTransactionSubcommand::Witness {
                sub_tx_file,
                signing_key_file,
                out_file,
            } => witness(&sub_tx_file, &signing_key_file, &out_file),
            SubTransactionSubcommand::Assemble {
                sub_tx_file,
                witness_file,
                out_file,
            } => assemble(&sub_tx_file, &witness_file, &out_file),
            SubTransactionSubcommand::Txid {
                sub_tx_file,
                signed_sub_tx_file,
                output_text,
                output_yaml,
                ..
            } => {
                let (path, ty) = match (sub_tx_file, signed_sub_tx_file) {
                    (Some(p), None) => (p, UNSIGNED_TYPE),
                    (None, Some(p)) => (p, SIGNED_TYPE),
                    _ => bail!("Missing: (--sub-tx-file FILEPATH | --signed-sub-tx-file FILEPATH)"),
                };
                let tx = SubTx::parse(&read_envelope(&path, ty)?)?;
                let id = hex::encode(tx.id());
                let out = if output_text {
                    format!("{id}\n")
                } else {
                    let v = serde_json::json!({ "txhash": id });
                    if output_yaml {
                        format!("{}\n", super::friendly::encode_yaml(&v))
                    } else {
                        format!("{}\n", super::friendly::encode_json(&v))
                    }
                };
                print!("{out}");
                Ok(())
            }
        }
    }
}

// ─── Text envelopes ──────────────────────────────────────────────────────────

fn read_text(path: &Path) -> Result<String> {
    if path == Path::new("-") {
        let mut s = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
        Ok(s)
    } else {
        std::fs::read_to_string(path).map_err(|e| anyhow!("{}: {e}", path.display()))
    }
}

/// Read a text envelope of exactly type `ty` and return its CBOR.
fn read_envelope(path: &Path, ty: &str) -> Result<Vec<u8>> {
    let env: serde_json::Value = serde_json::from_str(&read_text(path)?)
        .map_err(|e| anyhow!("{}: not a text envelope: {e}", path.display()))?;
    let actual = env["type"].as_str().unwrap_or_default();
    if actual != ty {
        bail!(
            "{}: TextEnvelope type error:  Expected: {ty} Actual: {actual}",
            path.display()
        );
    }
    hex::decode(env["cborHex"].as_str().unwrap_or_default())
        .map_err(|e| anyhow!("{}: invalid cborHex: {e}", path.display()))
}

/// `writeFileTextEnvelope`: 4-space JSON, trailing newline.
fn write_envelope(path: &Path, ty: &str, descr: &str, cbor: &[u8]) -> Result<()> {
    let text = format!(
        "{{\n    \"type\": \"{ty}\",\n    \"description\": \"{descr}\",\n    \"cborHex\": \"{}\"\n}}\n",
        hex::encode(cbor)
    );
    std::fs::write(path, text).map_err(|e| anyhow!("{}: {e}", path.display()))
}

// ─── The sub-transaction structure ───────────────────────────────────────────

/// `[body, witness_set, auxiliary_data / nil]`, with each part's bytes kept.
struct SubTx {
    body: Vec<u8>,
    /// Witness-set entries `(key, raw value)` in file order.
    wits: Vec<(u64, Vec<u8>)>,
    aux: Vec<u8>,
}

impl SubTx {
    fn parse(cbor: &[u8]) -> Result<SubTx> {
        let mut d = Decoder::new(cbor);
        if d.array()? != Some(3) {
            bail!("a sub-transaction is an array of three elements");
        }
        let b0 = d.position();
        if d.datatype()? != Type::Map {
            bail!("sub-transaction body is not a map");
        }
        d.skip()?;
        let body = cbor[b0..d.position()].to_vec();
        let n = d.map()?.ok_or_else(|| anyhow!("indefinite witness set"))?;
        let mut wits = Vec::new();
        for _ in 0..n {
            let k = d.u64()?;
            if !matches!(k, 0..=8) || wits.iter().any(|(e, _)| *e == k) {
                bail!("invalid witness set key {k}");
            }
            let s = d.position();
            d.skip()?;
            wits.push((k, cbor[s..d.position()].to_vec()));
        }
        let a0 = d.position();
        d.skip()?;
        let aux = cbor[a0..d.position()].to_vec();
        if d.position() != cbor.len() {
            bail!("trailing bytes after the sub-transaction");
        }
        Ok(SubTx { body, wits, aux })
    }

    fn id(&self) -> [u8; 32] {
        let h = dugite_primitives::hash::blake2b_256(&self.body);
        let mut out = [0u8; 32];
        out.copy_from_slice(h.as_bytes());
        out
    }

    /// Existing vkey witnesses.
    fn vkey_witnesses(&self) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let Some((_, raw)) = self.wits.iter().find(|(k, _)| *k == 0) else {
            return Ok(Vec::new());
        };
        let mut d = Decoder::new(raw);
        if d.datatype()? == Type::Tag {
            d.tag()?;
        }
        let n = d
            .array()?
            .ok_or_else(|| anyhow!("indefinite vkey witnesses"))?;
        let mut out = Vec::new();
        for _ in 0..n {
            out.push(witvkey(&mut d)?);
        }
        Ok(out)
    }

    /// `signSubTx`: union the key witnesses into the set and re-encode the
    /// witness set in the ledger's key order; body and auxiliary data bytes
    /// are kept.
    fn signed(&self, new: &[(Vec<u8>, Vec<u8>)]) -> Result<Vec<u8>> {
        let mut all = self.vkey_witnesses()?;
        all.extend_from_slice(new);
        let key = |(vk, sig): &(Vec<u8>, Vec<u8>)| {
            (
                dugite_primitives::hash::blake2b_224(vk).as_bytes().to_vec(),
                dugite_primitives::hash::blake2b_256(sig)
                    .as_bytes()
                    .to_vec(),
            )
        };
        all.sort_by_key(key);
        all.dedup();
        let mut entries: Vec<(u64, Vec<u8>)> =
            self.wits.iter().filter(|(k, _)| *k != 0).cloned().collect();
        if !all.is_empty() {
            let mut v = Vec::new();
            let mut e = Encoder::new(&mut v);
            e.tag(minicbor::data::Tag::new(258))?;
            e.array(all.len() as u64)?;
            for (vk, sig) in &all {
                e.array(2)?.bytes(vk)?.bytes(sig)?;
            }
            entries.push((0, v));
        }
        const ORDER: [u64; 9] = [0, 2, 1, 3, 6, 7, 8, 4, 5];
        entries.sort_by_key(|(k, _)| ORDER.iter().position(|o| o == k));
        let mut out = Vec::new();
        let mut e = Encoder::new(&mut out);
        e.array(3)?;
        out.extend_from_slice(&self.body);
        let mut e = Encoder::new(&mut out);
        e.map(entries.len() as u64)?;
        for (k, v) in &entries {
            Encoder::new(&mut out).u64(*k)?;
            out.extend_from_slice(v);
        }
        out.extend_from_slice(&self.aux);
        Ok(out)
    }
}

fn witvkey(d: &mut Decoder<'_>) -> Result<(Vec<u8>, Vec<u8>)> {
    if d.array()? != Some(2) {
        bail!("a key witness is [vkey, signature]");
    }
    let vk = d.bytes()?.to_vec();
    let sig = d.bytes()?.to_vec();
    if vk.len() != 32 || sig.len() != 64 {
        bail!("invalid key witness sizes");
    }
    Ok((vk, sig))
}

// ─── Signing keys ────────────────────────────────────────────────────────────

/// Shelley-era normal Ed25519 signing-key envelope types (cardano-cli
/// `readWitnessSigningData`).
const ED25519_SKEY_TYPES: &[&str] = &[
    "PaymentSigningKeyShelley_ed25519",
    "StakeSigningKeyShelley_ed25519",
    "StakePoolSigningKey_ed25519",
    "GenesisSigningKey_ed25519",
    "GenesisDelegateSigningKey_ed25519",
    "GenesisUTxOSigningKey_ed25519",
    "DRepSigningKey_ed25519",
    "ConstitutionalCommitteeColdSigningKey_ed25519",
    "ConstitutionalCommitteeHotSigningKey_ed25519",
];

/// The envelope type cardano-cli writes for a Byron signing key
/// (`address key-gen --byron-key`; cardano-api `AsSigningKey AsByronKey`).
const BYRON_SKEY_TYPE: &str = "PaymentSigningKeyByron_ed25519_bip32";

/// cardano-cli `TxCmdSubTxByronWitnessUnsupported` (`TxCmdError.hs`
/// L224-225).
const BYRON_UNSUPPORTED: &str =
    "Byron (bootstrap) witnesses are not supported for sub-transactions.";

/// A signing key as `readWitnessSigningData` classifies it.
enum SigningKey {
    Byron,
    Ed25519(Box<dugite_crypto::keys::PaymentSigningKey>),
}

fn read_signing_key(skey_path: &Path) -> Result<SigningKey> {
    let env: serde_json::Value = serde_json::from_str(&read_text(skey_path)?)
        .map_err(|e| anyhow!("{}: not a text envelope: {e}", skey_path.display()))?;
    let ty = env["type"].as_str().unwrap_or_default();
    let cbor = hex::decode(env["cborHex"].as_str().unwrap_or_default())
        .map_err(|e| anyhow!("{}: invalid cborHex: {e}", skey_path.display()))?;
    let mut d = Decoder::new(&cbor);
    let raw = d
        .bytes()
        .map_err(|e| anyhow!("{}: {e}", skey_path.display()))?;
    let whole = d.position() == cbor.len();
    if ty == BYRON_SKEY_TYPE {
        // An extended key: 64-byte secret, 32-byte public key, 32-byte
        // chain code.
        if raw.len() != 128 || !whole {
            bail!("{}: a Byron signing key is 128 bytes", skey_path.display());
        }
        return Ok(SigningKey::Byron);
    }
    if !ED25519_SKEY_TYPES.contains(&ty) {
        bail!(
            "{}: signing key type {ty} is not supported by dugite-cli for sub-transactions \
             (supported: {}); no output written",
            skey_path.display(),
            ED25519_SKEY_TYPES.join(", ")
        );
    }
    if raw.len() != 32 || !whole {
        bail!(
            "{}: an Ed25519 signing key is 32 bytes",
            skey_path.display()
        );
    }
    Ok(SigningKey::Ed25519(Box::new(
        dugite_crypto::keys::PaymentSigningKey::from_bytes(raw)?,
    )))
}

fn key_witness(
    sk: &dugite_crypto::keys::PaymentSigningKey,
    body_hash: &[u8; 32],
) -> (Vec<u8>, Vec<u8>) {
    (
        sk.verification_key().to_bytes().to_vec(),
        sk.sign(body_hash),
    )
}

fn sign(sub_tx: &Path, keys: &[PathBuf], out: &Path) -> Result<()> {
    // `runSubTransactionSignCmd`: every key is read, and a Byron key
    // refused, before the sub-transaction file is read.
    let mut sks = Vec::new();
    let mut byron = false;
    for k in keys {
        match read_signing_key(k)? {
            SigningKey::Byron => byron = true,
            SigningKey::Ed25519(sk) => sks.push(sk),
        }
    }
    if byron {
        bail!("{BYRON_UNSUPPORTED}");
    }
    let tx = SubTx::parse(&read_envelope(sub_tx, UNSIGNED_TYPE)?)?;
    let h = tx.id();
    let wits: Vec<_> = sks.iter().map(|sk| key_witness(sk, &h)).collect();
    write_envelope(out, SIGNED_TYPE, LEDGER_DESCR, &tx.signed(&wits)?)
}

fn witness(sub_tx: &Path, key: &Path, out: &Path) -> Result<()> {
    // `runSubTransactionWitnessCmd`: the sub-transaction is read first.
    let tx = SubTx::parse(&read_envelope(sub_tx, UNSIGNED_TYPE)?)?;
    let SigningKey::Ed25519(sk) = read_signing_key(key)? else {
        bail!("{BYRON_UNSUPPORTED}");
    };
    let (vk, sig) = key_witness(&sk, &tx.id());
    let mut cbor = Vec::new();
    Encoder::new(&mut cbor).array(2)?.bytes(&vk)?.bytes(&sig)?;
    write_envelope(out, WITNESS_TYPE, WITNESS_DESCR, &cbor)
}

fn assemble(sub_tx: &Path, witness_files: &[PathBuf], out: &Path) -> Result<()> {
    let tx = SubTx::parse(&read_envelope(sub_tx, UNSIGNED_TYPE)?)?;
    let h = tx.id();
    let mut wits = Vec::new();
    for wf in witness_files {
        let cbor = read_envelope(wf, WITNESS_TYPE)?;
        let mut d = Decoder::new(&cbor);
        if d.datatype()? == Type::Array {
            let mut probe = d.clone();
            if probe.array()? == Some(4) {
                bail!("{BYRON_UNSUPPORTED}");
            }
        }
        let (vk, sig) = witvkey(&mut d)?;
        if d.position() != cbor.len() {
            bail!("{}: trailing bytes after the witness", wf.display());
        }
        let ok = dugite_crypto::keys::PaymentVerificationKey::from_bytes(&vk)
            .map(|k| k.verify(&h, &sig).is_ok())
            .unwrap_or(false);
        if !ok {
            bail!(
                "The signature in witness file {} is invalid for the supplied sub-transaction body. \
                 Create the witness using sub-transaction witness with the same --sub-tx-file.",
                wf.display()
            );
        }
        wits.push((vk, sig));
    }
    write_envelope(out, SIGNED_TYPE, LEDGER_DESCR, &tx.signed(&wits)?)
}

// ─── build-raw ───────────────────────────────────────────────────────────────

/// Options of cardano-cli 11.7 `sub-transaction build-raw` that dugite-cli
/// recognises but does not implement. `true` = takes a value.
const UNSUPPORTED: &[(&str, bool)] = &[
    ("--spending-tx-in-reference", true),
    ("--spending-plutus-script-v4", false),
    ("--spending-reference-tx-in-datum-cbor-file", true),
    ("--spending-reference-tx-in-datum-file", true),
    ("--spending-reference-tx-in-datum-value", true),
    ("--spending-reference-tx-in-inline-datum-present", false),
    ("--spending-reference-tx-in-redeemer-cbor-file", true),
    ("--spending-reference-tx-in-redeemer-file", true),
    ("--spending-reference-tx-in-redeemer-value", true),
    ("--spending-reference-tx-in-execution-units", true),
    ("--simple-script-tx-in-reference", true),
    ("--tx-in-script-file", true),
    ("--tx-in-datum-cbor-file", true),
    ("--tx-in-datum-file", true),
    ("--tx-in-datum-value", true),
    ("--tx-in-inline-datum-present", false),
    ("--tx-in-redeemer-cbor-file", true),
    ("--tx-in-redeemer-file", true),
    ("--tx-in-redeemer-value", true),
    ("--tx-in-execution-units", true),
    ("--tx-out-datum-hash-cbor-file", true),
    ("--tx-out-datum-hash-file", true),
    ("--tx-out-datum-hash-value", true),
    ("--tx-out-datum-embed-cbor-file", true),
    ("--tx-out-datum-embed-file", true),
    ("--tx-out-datum-embed-value", true),
    ("--tx-out-inline-datum-cbor-file", true),
    ("--tx-out-inline-datum-file", true),
    ("--tx-out-inline-datum-value", true),
    ("--tx-out-reference-script-file", true),
    ("--mint", true),
    ("--mint-script-file", true),
    ("--mint-redeemer-cbor-file", true),
    ("--mint-redeemer-file", true),
    ("--mint-redeemer-value", true),
    ("--mint-execution-units", true),
    ("--simple-minting-script-tx-in-reference", true),
    ("--policy-id", true),
    ("--mint-tx-in-reference", true),
    ("--mint-plutus-script-v4", false),
    ("--mint-reference-tx-in-redeemer-cbor-file", true),
    ("--mint-reference-tx-in-redeemer-file", true),
    ("--mint-reference-tx-in-redeemer-value", true),
    ("--mint-reference-tx-in-execution-units", true),
    ("--certificate-script-file", true),
    ("--certificate-redeemer-cbor-file", true),
    ("--certificate-redeemer-file", true),
    ("--certificate-redeemer-value", true),
    ("--certificate-execution-units", true),
    ("--certificate-tx-in-reference", true),
    ("--certificate-plutus-script-v4", false),
    ("--certificate-reference-tx-in-redeemer-cbor-file", true),
    ("--certificate-reference-tx-in-redeemer-file", true),
    ("--certificate-reference-tx-in-redeemer-value", true),
    ("--certificate-reference-tx-in-execution-units", true),
    ("--withdrawal-script-file", true),
    ("--withdrawal-redeemer-cbor-file", true),
    ("--withdrawal-redeemer-file", true),
    ("--withdrawal-redeemer-value", true),
    ("--withdrawal-execution-units", true),
    ("--withdrawal-tx-in-reference", true),
    ("--withdrawal-plutus-script-v4", false),
    ("--withdrawal-reference-tx-in-redeemer-cbor-file", true),
    ("--withdrawal-reference-tx-in-redeemer-file", true),
    ("--withdrawal-reference-tx-in-redeemer-value", true),
    ("--withdrawal-reference-tx-in-execution-units", true),
    ("--direct-deposit", true),
    ("--account-balance-interval", true),
    ("--json-metadata-no-schema", false),
    ("--json-metadata-detailed-schema", false),
    ("--auxiliary-script-file", true),
    ("--metadata-json-file", true),
    ("--metadata-cbor-file", true),
    ("--protocol-params-file", true),
    ("--vote-file", true),
    ("--vote-script-file", true),
    ("--vote-redeemer-cbor-file", true),
    ("--vote-redeemer-file", true),
    ("--vote-redeemer-value", true),
    ("--vote-execution-units", true),
    ("--vote-tx-in-reference", true),
    ("--vote-plutus-script-v4", false),
    ("--vote-reference-tx-in-redeemer-cbor-file", true),
    ("--vote-reference-tx-in-redeemer-file", true),
    ("--vote-reference-tx-in-redeemer-value", true),
    ("--vote-reference-tx-in-execution-units", true),
    ("--proposal-file", true),
    ("--proposal-script-file", true),
    ("--proposal-redeemer-cbor-file", true),
    ("--proposal-redeemer-file", true),
    ("--proposal-redeemer-value", true),
    ("--proposal-execution-units", true),
    ("--proposal-tx-in-reference", true),
    ("--proposal-plutus-script-v4", false),
    ("--proposal-reference-tx-in-redeemer-cbor-file", true),
    ("--proposal-reference-tx-in-redeemer-file", true),
    ("--proposal-reference-tx-in-redeemer-value", true),
    ("--proposal-reference-tx-in-execution-units", true),
    ("--guard-script-hash", true),
    ("--guard-script-file", true),
    ("--guard-redeemer-cbor-file", true),
    ("--guard-redeemer-file", true),
    ("--guard-redeemer-value", true),
    ("--guard-execution-units", true),
    ("--top-level-guard-verification-key", true),
    ("--top-level-guard-verification-key-file", true),
    ("--top-level-guard-key-hash", true),
    ("--top-level-guard-script-hash", true),
    ("--top-level-guard-script-file", true),
    ("--top-level-guard-datum-cbor-file", true),
    ("--top-level-guard-datum-file", true),
    ("--top-level-guard-datum-value", true),
];

/// One `--tx-out` group: optparse-applicative fills a group's output and
/// datum option in either order; a repeated option starts the next group.
#[derive(Default)]
struct TxOutGroup {
    out: Option<String>,
    datum_hash: Option<Vec<u8>>,
}

#[derive(Default)]
struct BuildRaw {
    tx_ins: Vec<([u8; 32], u64)>,
    ref_ins: Vec<([u8; 32], u64)>,
    outs: Vec<TxOutGroup>,
    lower: Option<u64>,
    upper: Option<u64>,
    cert_files: Vec<PathBuf>,
    withdrawals: Vec<String>,
    current_treasury: Option<u64>,
    donation: Option<u64>,
    guards: Vec<Vec<u8>>,
    canonical: bool,
    out_file: Option<PathBuf>,
}

fn parse_hex_n(s: &str, n: usize, what: &str) -> Result<Vec<u8>> {
    let b = hex::decode(s).map_err(|e| anyhow!("{what}: invalid hex '{s}': {e}"))?;
    if b.len() != n {
        bail!("{what}: expected {n} bytes, got {}", b.len());
    }
    Ok(b)
}

fn parse_tx_in(s: &str) -> Result<([u8; 32], u64)> {
    let (id, ix) = s
        .split_once('#')
        .ok_or_else(|| anyhow!("TX_IN '{s}': expected TxId#TxIx"))?;
    let mut h = [0u8; 32];
    h.copy_from_slice(&parse_hex_n(id, 32, "TxId")?);
    let ix: u16 = ix
        .parse()
        .map_err(|_| anyhow!("TX_IN '{s}': invalid TxIx"))?;
    Ok((h, ix as u64))
}

fn parse_u64(flag: &str, s: &str) -> Result<u64> {
    s.parse()
        .map_err(|_| anyhow!("{flag}: '{s}' is not a non-negative integer"))
}

/// Payment key hash of a `--guard-verification-key[-file]`.
fn payment_vkey_hash(vk: &[u8]) -> Vec<u8> {
    dugite_primitives::hash::blake2b_224(vk).as_bytes().to_vec()
}

fn guard_vkey_file(path: &str) -> Result<Vec<u8>> {
    let env: serde_json::Value = serde_json::from_str(&read_text(Path::new(path))?)
        .map_err(|e| anyhow!("{path}: not a text envelope: {e}"))?;
    let ty = env["type"].as_str().unwrap_or_default();
    if ty != "PaymentVerificationKeyShelley_ed25519" {
        bail!(
            "{path}: TextEnvelope type error:  Expected: PaymentVerificationKeyShelley_ed25519 Actual: {ty}"
        );
    }
    let cbor = hex::decode(env["cborHex"].as_str().unwrap_or_default())?;
    let mut d = Decoder::new(&cbor);
    let raw = d.bytes()?;
    if raw.len() != 32 || d.position() != cbor.len() {
        bail!("{path}: a payment verification key is 32 bytes");
    }
    Ok(payment_vkey_hash(raw))
}

fn guard_vkey_inline(s: &str) -> Result<Vec<u8>> {
    let raw = if let Some((hrp, data)) = bech32_strict(s) {
        if hrp != "addr_vk" {
            bail!("--guard-verification-key: expected an addr_vk bech32 key");
        }
        data
    } else {
        hex::decode(s).map_err(|e| anyhow!("--guard-verification-key: {e}"))?
    };
    if raw.len() != 32 {
        bail!("--guard-verification-key: a payment verification key is 32 bytes");
    }
    Ok(payment_vkey_hash(&raw))
}

fn parse_build_raw(args: &[String]) -> Result<BuildRaw> {
    let mut b = BuildRaw::default();
    let mut i = 0;
    let value = |i: &mut usize, flag: &str| -> Result<String> {
        *i += 1;
        args.get(*i)
            .cloned()
            .ok_or_else(|| anyhow!("The option `{flag}` expects an argument."))
    };
    while i < args.len() {
        let flag = args[i].as_str();
        match flag {
            "--tx-in" => b.tx_ins.push(parse_tx_in(&value(&mut i, flag)?)?),
            "--read-only-tx-in-reference" => b.ref_ins.push(parse_tx_in(&value(&mut i, flag)?)?),
            "--tx-out" => {
                let v = value(&mut i, flag)?;
                match b.outs.last_mut() {
                    Some(g) if g.out.is_none() => g.out = Some(v),
                    _ => b.outs.push(TxOutGroup {
                        out: Some(v),
                        datum_hash: None,
                    }),
                }
            }
            "--tx-out-datum-hash" => {
                let h = parse_hex_n(&value(&mut i, flag)?, 32, flag)?;
                match b.outs.last_mut() {
                    Some(g) if g.datum_hash.is_none() => g.datum_hash = Some(h),
                    _ => b.outs.push(TxOutGroup {
                        out: None,
                        datum_hash: Some(h),
                    }),
                }
            }
            "--invalid-before" => b.lower = Some(parse_u64(flag, &value(&mut i, flag)?)?),
            "--invalid-hereafter" => b.upper = Some(parse_u64(flag, &value(&mut i, flag)?)?),
            "--certificate-file" => b.cert_files.push(PathBuf::from(value(&mut i, flag)?)),
            "--withdrawal" => b.withdrawals.push(value(&mut i, flag)?),
            "--current-treasury-value" => {
                b.current_treasury = Some(parse_u64(flag, &value(&mut i, flag)?)?)
            }
            "--treasury-donation" => b.donation = Some(parse_u64(flag, &value(&mut i, flag)?)?),
            "--guard-key-hash" => b.guards.push(parse_hex_n(&value(&mut i, flag)?, 28, flag)?),
            "--guard-verification-key" => b.guards.push(guard_vkey_inline(&value(&mut i, flag)?)?),
            "--guard-verification-key-file" => {
                b.guards.push(guard_vkey_file(&value(&mut i, flag)?)?)
            }
            "--out-canonical-cbor" => b.canonical = true,
            "--out-file" => b.out_file = Some(PathBuf::from(value(&mut i, flag)?)),
            other => {
                if UNSUPPORTED.iter().any(|(f, _)| *f == other) {
                    bail!(
                        "dugite-cli does not implement `{other}` for `sub-transaction build-raw` \
                         yet; no output written"
                    );
                }
                bail!("Invalid option `{other}'");
            }
        }
        i += 1;
    }
    if b.tx_ins.is_empty() {
        bail!("Missing: (--tx-in TX_IN)");
    }
    if b.outs.iter().any(|g| g.out.is_none()) {
        bail!("Missing: (--tx-out ADDRESS VALUE)");
    }
    if b.out_file.is_none() {
        bail!("Missing: --out-file FILEPATH");
    }
    Ok(b)
}

/// cardano-cli's multi-asset VALUE syntax: `+`-separated terms, each
/// `INTEGER [lovelace | POLICYID[.ASSETNAME]]`.
/// `policy id -> asset name -> quantity`.
type MultiAsset = BTreeMap<Vec<u8>, BTreeMap<Vec<u8>, u64>>;

fn parse_value(s: &str) -> Result<(u64, MultiAsset)> {
    let mut coin: u64 = 0;
    let mut assets = MultiAsset::new();
    for term in s.split('+') {
        let term = term.trim();
        let mut parts = term.split_whitespace();
        let qty = parts
            .next()
            .ok_or_else(|| anyhow!("VALUE '{s}': empty term"))?;
        let qty: u64 = qty
            .parse()
            .map_err(|_| anyhow!("VALUE '{s}': '{qty}' is not a non-negative integer"))?;
        match (parts.next(), parts.next()) {
            (None, _) | (Some("lovelace"), None) => {
                coin = coin
                    .checked_add(qty)
                    .ok_or_else(|| anyhow!("VALUE '{s}': overflow"))?
            }
            (Some(asset), None) => {
                let (pol, name) = asset.split_once('.').unwrap_or((asset, ""));
                let pol = parse_hex_n(pol, 28, "policy id")?;
                let name = hex::decode(name).map_err(|e| anyhow!("asset name: {e}"))?;
                if name.len() > 32 {
                    bail!("asset name longer than 32 bytes");
                }
                let e = assets.entry(pol).or_default().entry(name).or_insert(0);
                *e = e
                    .checked_add(qty)
                    .ok_or_else(|| anyhow!("VALUE '{s}': overflow"))?;
            }
            _ => bail!("VALUE '{s}': cannot parse term '{term}'"),
        }
    }
    for m in assets.values_mut() {
        m.retain(|_, q| *q != 0);
    }
    assets.retain(|_, m| !m.is_empty());
    Ok((coin, assets))
}

/// Decode BIP-173 bech32 (not bech32m), as the Haskell `bech32` library
/// cardano-api uses does. Returns the lower-cased HRP and the data.
///
/// The data must re-encode to the same string: that refuses non-zero
/// padding bits and surplus padding, which cardano-cli 11.7.0.0 refuses
/// with `invalid address` (golden `badaddr/nonzero-padding`) but the
/// `bech32` crate's byte iterator silently drops.
fn bech32_strict(s: &str) -> Option<(String, Vec<u8>)> {
    let c = bech32::primitives::decode::CheckedHrpstring::new::<bech32::Bech32>(s).ok()?;
    let bytes: Vec<u8> = c.byte_iter().collect();
    let again = bech32::encode::<bech32::Bech32>(c.hrp(), &bytes).ok()?;
    if again != s.to_ascii_lowercase() {
        return None;
    }
    Some((c.hrp().as_str().to_ascii_lowercase(), bytes))
}

/// cardano-cli's optparse error for an address its parser rejects.
fn invalid_address(flag: &str, s: &str) -> anyhow::Error {
    anyhow!("option {flag}: \nunexpected \"+\"\ninvalid address: {s}")
}

/// The bech32 prefix cardano-api requires for a network id (0 = testnet,
/// 1 = mainnet; ledger `word8ToNetwork` rejects any other).
fn network_hrp(header: u8, mainnet: &'static str, testnet: &'static str) -> Option<&'static str> {
    match header & 0x0f {
        0 => Some(testnet),
        1 => Some(mainnet),
        _ => None,
    }
}

/// A `--tx-out` address. cardano-api deserialises it with the ledger's
/// strict `decodeAddr` (header type 0-7, network 0/1, exact length, no
/// trailing bytes) and requires the HRP that matches the network
/// (`addr` / `addr_test`). Byron (base58) and pointer addresses are valid
/// for cardano-cli, but dugite-cli refuses them rather than risk a
/// different encoding.
fn address_bytes(s: &str) -> Result<Vec<u8>> {
    const FLAG: &str = "--tx-out";
    let Some((hrp, data)) = bech32_strict(s) else {
        let base58 = !s.is_empty()
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() && !matches!(c, b'0' | b'O' | b'I' | b'l'));
        if base58 && bech32::decode(s).is_err() {
            bail!(
                "address '{s}': dugite-cli does not implement Byron addresses in \
                 sub-transactions yet; no output written"
            );
        }
        return Err(invalid_address(FLAG, s));
    };
    let Some(&header) = data.first() else {
        return Err(invalid_address(FLAG, s));
    };
    if network_hrp(header, "addr", "addr_test") != Some(hrp.as_str()) {
        return Err(invalid_address(FLAG, s));
    }
    let want = match header >> 4 {
        0..=3 => 57,
        6 | 7 => 29,
        4 | 5 => bail!(
            "address '{s}': dugite-cli does not implement pointer addresses in \
             sub-transactions; no output written"
        ),
        _ => return Err(invalid_address(FLAG, s)),
    };
    if data.len() != want {
        return Err(invalid_address(FLAG, s));
    }
    Ok(data)
}

/// A `--withdrawal` stake address: header type 14/15, network 0/1 with the
/// matching `stake` / `stake_test` HRP, 29 bytes.
fn stake_address_bytes(s: &str) -> Result<Vec<u8>> {
    const FLAG: &str = "--withdrawal";
    let Some((hrp, data)) = bech32_strict(s) else {
        return Err(invalid_address(FLAG, s));
    };
    let ok = data.len() == 29
        && matches!(data[0] >> 4, 14 | 15)
        && network_hrp(data[0], "stake", "stake_test") == Some(hrp.as_str());
    if !ok {
        return Err(invalid_address(FLAG, s));
    }
    Ok(data)
}

/// Re-encode `cbor` with definite lengths and minimal integer heads; when
/// `sort_maps`, also sort map keys in RFC 7049 §3.9 order. `strings_definite`
/// joins indefinite byte/text strings (the ledger's decoders do; cardano-api's
/// `canonicaliseTerm` does not).
fn reencode(cbor: &[u8], sort_maps: bool, strings_definite: bool) -> Result<Vec<u8>> {
    let mut d = Decoder::new(cbor);
    let mut out = Vec::new();
    term(&mut d, &mut out, sort_maps, strings_definite)?;
    if d.position() != cbor.len() {
        bail!("trailing bytes");
    }
    Ok(out)
}

fn term(d: &mut Decoder<'_>, out: &mut Vec<u8>, sort: bool, sdef: bool) -> Result<()> {
    let mut e = Encoder::new(&mut *out);
    match d.datatype()? {
        Type::U8 | Type::U16 | Type::U32 | Type::U64 => {
            e.u64(d.u64()?)?;
        }
        Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Int => {
            e.int(d.int()?)?;
        }
        Type::Bytes => {
            e.bytes(d.bytes()?)?;
        }
        Type::String => {
            e.str(d.str()?)?;
        }
        Type::BytesIndef => {
            let chunks: Vec<Vec<u8>> = d
                .bytes_iter()?
                .map(|c| c.map(|c| c.to_vec()))
                .collect::<Result<_, _>>()?;
            if sdef {
                e.bytes(&chunks.concat())?;
            } else {
                e.begin_bytes()?;
                for c in &chunks {
                    e.bytes(c)?;
                }
                e.end()?;
            }
        }
        Type::StringIndef => {
            let chunks: Vec<String> = d
                .str_iter()?
                .map(|c| c.map(|c| c.to_string()))
                .collect::<Result<_, _>>()?;
            if sdef {
                e.str(&chunks.concat())?;
            } else {
                e.begin_str()?;
                for c in &chunks {
                    e.str(c)?;
                }
                e.end()?;
            }
        }
        Type::Array | Type::ArrayIndef => {
            let n = d.array()?;
            let mut items = Vec::new();
            match n {
                Some(n) => {
                    for _ in 0..n {
                        let mut v = Vec::new();
                        term(d, &mut v, sort, sdef)?;
                        items.push(v);
                    }
                }
                None => {
                    while d.datatype()? != Type::Break {
                        let mut v = Vec::new();
                        term(d, &mut v, sort, sdef)?;
                        items.push(v);
                    }
                    d.skip()?;
                }
            }
            Encoder::new(&mut *out).array(items.len() as u64)?;
            for v in items {
                out.extend_from_slice(&v);
            }
        }
        Type::Map | Type::MapIndef => {
            let n = d.map()?;
            let mut pairs = Vec::new();
            let one = |d: &mut Decoder<'_>| -> Result<(Vec<u8>, Vec<u8>)> {
                let mut k = Vec::new();
                term(d, &mut k, sort, sdef)?;
                let mut v = Vec::new();
                term(d, &mut v, sort, sdef)?;
                Ok((k, v))
            };
            match n {
                Some(n) => {
                    for _ in 0..n {
                        pairs.push(one(d)?);
                    }
                }
                None => {
                    while d.datatype()? != Type::Break {
                        pairs.push(one(d)?);
                    }
                    d.skip()?;
                }
            }
            if sort {
                pairs.sort_by(|(a, _), (b, _)| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
            }
            Encoder::new(&mut *out).map(pairs.len() as u64)?;
            for (k, v) in pairs {
                out.extend_from_slice(&k);
                out.extend_from_slice(&v);
            }
        }
        Type::Tag => {
            let t = d.tag()?;
            e.tag(t)?;
            term(d, out, sort, sdef)?;
        }
        Type::Bool => {
            e.bool(d.bool()?)?;
        }
        Type::Null => {
            d.null()?;
            e.null()?;
        }
        Type::Undefined => {
            d.undefined()?;
            e.undefined()?;
        }
        Type::Simple => {
            e.simple(d.simple()?)?;
        }
        Type::F16 => {
            let start = d.position();
            d.skip()?;
            out.extend_from_slice(&d.input()[start..d.position()]);
        }
        Type::F32 => {
            e.f32(d.f32()?)?;
        }
        Type::F64 => {
            e.f64(d.f64()?)?;
        }
        other => bail!("unsupported CBOR item {other:?}"),
    }
    Ok(())
}

/// The Dijkstra encoding of a pool registration (`withStakePoolParamsFlat
/// Encoding` at protocol version 12: the BLS key only when present).
pub fn encode_pool_registration(p: &PoolParams, bls: Option<(&[u8], &[u8])>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut e = Encoder::new(&mut out);
        e.array(if bls.is_some() { 11 } else { 10 })?;
        e.u8(3)?;
        e.bytes(&p.operator)?;
        e.bytes(&p.vrf)?;
        if let Some((pk, pop)) = bls {
            e.array(2)?.bytes(pk)?.bytes(pop)?;
        }
        e.u64(p.pledge)?;
        e.u64(p.cost)?;
    }
    out.extend_from_slice(&reencode(&p.margin_raw, false, true)?);
    {
        let mut e = Encoder::new(&mut out);
        e.bytes(&p.reward_account)?;
        let mut owners = p.owners.clone();
        owners.sort();
        owners.dedup();
        e.tag(minicbor::data::Tag::new(258))?;
        e.array(owners.len() as u64)?;
        for o in &owners {
            e.bytes(o)?;
        }
    }
    out.extend_from_slice(&reencode(&p.relays_raw, false, true)?);
    out.extend_from_slice(&reencode(&p.metadata_raw, false, true)?);
    Ok(out)
}

/// A certificate file as cardano-cli reads it for a Dijkstra sub-transaction
/// (`readFileTextEnvelope` of a Dijkstra `Certificate`) and re-encodes it.
fn dijkstra_certificate(path: &Path) -> Result<Vec<u8>> {
    let cbor = super::cert_view::read_certificate_envelope(path)?;
    let (era, _, _) = view_certificate(&cbor)?;
    if era != CertEra::Dijkstra {
        bail!(
            "{}: the certificate does not decode as a Dijkstra-era certificate",
            path.display()
        );
    }
    if let Some(p) = decode_pool_registration(&cbor, CertEra::Dijkstra)? {
        let bls = p.bls.as_ref().map(|(a, b)| (a.as_slice(), b.as_slice()));
        return encode_pool_registration(&p, bls);
    }
    reencode(&cbor, false, true)
}

fn build_raw(args: &[String]) -> Result<()> {
    let b = parse_build_raw(args)?;

    // Guards: an ordered set; cardano-cli refuses duplicates.
    let mut seen = Vec::new();
    let mut dups = Vec::new();
    for g in &b.guards {
        if seen.contains(g) {
            if !dups.contains(g) {
                dups.push(g.clone());
            }
        } else {
            seen.push(g.clone());
        }
    }
    if !dups.is_empty() {
        let list: Vec<String> = dups
            .iter()
            .map(|h| format!("keyHash-{}", hex::encode(h)))
            .collect();
        bail!("Duplicate guards: {}", list.join(" "));
    }

    let mut outs = Vec::new();
    for g in &b.outs {
        let s = g.out.as_deref().unwrap_or_default();
        let (addr, value) = s
            .split_once('+')
            .ok_or_else(|| anyhow!("--tx-out '{s}': expected ADDRESS+VALUE"))?;
        let addr = address_bytes(addr.trim())?;
        let (coin, assets) = parse_value(value)?;
        let mut o = Vec::new();
        let mut e = Encoder::new(&mut o);
        e.array(if g.datum_hash.is_some() { 3 } else { 2 })?;
        e.bytes(&addr)?;
        if assets.is_empty() {
            e.u64(coin)?;
        } else {
            e.array(2)?.u64(coin)?;
            e.map(assets.len() as u64)?;
            for (pol, names) in &assets {
                e.bytes(pol)?.map(names.len() as u64)?;
                for (n, q) in names {
                    e.bytes(n)?.u64(*q)?;
                }
            }
        }
        if let Some(h) = &g.datum_hash {
            e.bytes(h)?;
        }
        outs.push(o);
    }

    // Certificates: an ordered set, first occurrence kept.
    let mut certs: Vec<Vec<u8>> = Vec::new();
    for f in &b.cert_files {
        let c = dijkstra_certificate(f)?;
        if !certs.contains(&c) {
            certs.push(c);
        }
    }

    // Withdrawals: `Map AccountAddress Coin`; Ord is (network: Testnet <
    // Mainnet, credential: ScriptHashObj < KeyHashObj, hash).
    type WithdrawalOrd = (u8, u8, Vec<u8>);
    let mut wdrls: BTreeMap<WithdrawalOrd, (Vec<u8>, u64)> = BTreeMap::new();
    for w in &b.withdrawals {
        let (addr, amt) = w
            .rsplit_once('+')
            .ok_or_else(|| anyhow!("--withdrawal '{w}': expected StakeAddress+Lovelace"))?;
        let ra = stake_address_bytes(addr.trim())?;
        let amt = parse_u64("--withdrawal", amt.trim())?;
        let is_key = u8::from(ra[0] & 0x10 == 0);
        wdrls.insert((ra[0] & 0x0f, is_key, ra[1..].to_vec()), (ra, amt));
    }

    let set = |items: &mut Vec<([u8; 32], u64)>| {
        items.sort();
        items.dedup();
    };
    let mut ins = b.tx_ins.clone();
    set(&mut ins);
    let mut refs = b.ref_ins.clone();
    set(&mut refs);

    // encodeTxBodyRaw DijkstraSubTxBodyRaw: 0, 18, 1, 3, 4, 5, 8, 14, 9, 11,
    // 7, 15, 19, 20, 21, 22, 24, 25, 26.
    let mut fields: Vec<(u64, Vec<u8>)> = Vec::new();
    let enc_ins = |items: &[([u8; 32], u64)]| -> Result<Vec<u8>> {
        let mut v = Vec::new();
        let mut e = Encoder::new(&mut v);
        e.tag(minicbor::data::Tag::new(258))?;
        e.array(items.len() as u64)?;
        for (h, ix) in items {
            e.array(2)?.bytes(h)?.u64(*ix)?;
        }
        Ok(v)
    };
    let uint = |n: u64| -> Result<Vec<u8>> {
        let mut v = Vec::new();
        Encoder::new(&mut v).u64(n)?;
        Ok(v)
    };
    fields.push((0, enc_ins(&ins)?));
    if !refs.is_empty() {
        fields.push((18, enc_ins(&refs)?));
    }
    {
        let mut v = Vec::new();
        Encoder::new(&mut v).array(outs.len() as u64)?;
        for o in &outs {
            v.extend_from_slice(o);
        }
        fields.push((1, v));
    }
    if let Some(u) = b.upper {
        fields.push((3, uint(u)?));
    }
    if !certs.is_empty() {
        let mut v = Vec::new();
        let mut e = Encoder::new(&mut v);
        e.tag(minicbor::data::Tag::new(258))?;
        e.array(certs.len() as u64)?;
        for c in &certs {
            v.extend_from_slice(c);
        }
        fields.push((4, v));
    }
    if !wdrls.is_empty() {
        let mut v = Vec::new();
        let mut e = Encoder::new(&mut v);
        e.map(wdrls.len() as u64)?;
        for (ra, amt) in wdrls.values() {
            e.bytes(ra)?.u64(*amt)?;
        }
        fields.push((5, v));
    }
    if let Some(l) = b.lower {
        fields.push((8, uint(l)?));
    }
    if !seen.is_empty() {
        let mut v = Vec::new();
        let mut e = Encoder::new(&mut v);
        e.tag(minicbor::data::Tag::new(258))?;
        e.array(seen.len() as u64)?;
        for h in &seen {
            e.array(2)?.u8(0)?.bytes(h)?;
        }
        fields.push((14, v));
    }
    if let Some(t) = b.current_treasury {
        fields.push((21, uint(t)?));
    }
    if let Some(d) = b.donation.filter(|d| *d != 0) {
        fields.push((22, uint(d)?));
    }

    let mut tx = Vec::new();
    {
        let mut e = Encoder::new(&mut tx);
        e.array(3)?;
        e.map(fields.len() as u64)?;
    }
    for (k, v) in &fields {
        Encoder::new(&mut tx).u64(*k)?;
        tx.extend_from_slice(v);
    }
    {
        let mut e = Encoder::new(&mut tx);
        e.map(0)?; // no witnesses
        e.null()?; // no auxiliary data
    }
    let tx = if b.canonical {
        reencode(&tx, true, false)?
    } else {
        tx
    };
    let out = b.out_file.expect("checked by parse_build_raw");
    write_envelope(&out, UNSIGNED_TYPE, LEDGER_DESCR, &tx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_syntax() {
        let (c, a) = parse_value("3000000 + 7 d441227553a0f1a965fee7d60a0f724b368dd1bddbc208730fccebcf.cafe + 1 00000000000000000000000000000000000000000000000000000000").unwrap();
        assert_eq!(c, 3_000_000);
        assert_eq!(a.len(), 2);
        assert!(parse_value("5 + -1 lovelace").is_err());
    }

    #[test]
    fn canonical_sorts_by_length_then_bytes() {
        // {24: 0, 1: 0} -> {1: 0, 24: 0}
        let c = reencode(&[0xa2, 0x18, 0x18, 0x00, 0x01, 0x00], true, false).unwrap();
        assert_eq!(c, vec![0xa2, 0x01, 0x00, 0x18, 0x18, 0x00]);
    }

    /// cardano-cli accepts pointer and Byron addresses; dugite-cli refuses
    /// them (fail closed) rather than write a possibly different encoding.
    #[test]
    fn pointer_and_byron_addresses_are_refused_not_misencoded() {
        // addr_test pointer address (header 0x40), as cardano-cli accepts it.
        let ptr = "addr_test1gz7klmf6pe89dumd4damzvkp8srp0c40wz23927dvytftgspqgpszlfg3h";
        let e = address_bytes(ptr).unwrap_err().to_string();
        assert!(e.contains("does not implement pointer addresses"), "{e}");
        let byron = "DdzFFzCqrhsjZHKn8Y9Txr4B9PaEtYcYp8TGa4gQTfJfjvuNLqvB8hPG35WRgK4FN4FsxW45wqZNJSTXK75Jc1XfYcAqpTi6eqP8pVrW";
        let e = address_bytes(byron).unwrap_err().to_string();
        assert!(e.contains("does not implement Byron addresses"), "{e}");
        // A well-formed enterprise testnet address passes.
        let ok = "addr_test1vz7klmf6pe89dumd4damzvkp8srp0c40wz23927dvytftgsyumyjj";
        assert_eq!(address_bytes(ok).unwrap().len(), 29);
    }

    #[test]
    fn unsupported_option_is_refused() {
        let args: Vec<String> = [
            "--tx-in",
            "1111111111111111111111111111111111111111111111111111111111111111#0",
            "--mint",
            "1 abc",
            "--out-file",
            "x",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let e = parse_build_raw(&args).err().unwrap().to_string();
        assert!(e.contains("does not implement `--mint`"), "{e}");
    }
}
