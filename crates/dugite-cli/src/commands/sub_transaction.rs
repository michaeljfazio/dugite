//! `dijkstra sub-transaction {build-raw, sign, witness, assemble, txid}`.
//!
//! Sources:
//! - cardano-cli 12.0.0.0 `EraBased/Transaction/SubTransaction/{Option,Run}.hs`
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
//! `build-raw` shares its options and its body with `transaction build-raw`
//! ([`TxArgs`]): what differs is that there is no fee and no collateral, that
//! only PlutusV4 scripts run, and the guards ([`super::guards`]).

use super::key_file;
use anyhow::{anyhow, bail, ensure, Context, Result};
use minicbor::data::Type;
use minicbor::{Decoder, Encoder};
use std::path::{Path, PathBuf};

use super::cert_view::{decode_pool_registration, view_certificate, CertEra, PoolParams};
use super::guards::{SubGuards, TopLevelGuards};
use super::ledger_json::list;
use super::min_fee::elements;
use super::script_witnesses::Within;
use super::transaction::{read_parameters, write_tagged_set, write_var_len_list, TxArgs};
use super::tx_file::canonical;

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
    ///
    /// The options are those of `transaction build-raw`, without the fee and the collateral. Its
    /// Plutus scripts must be of PlutusV4.
    BuildRaw(Box<BuildRawArgs>),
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

#[derive(clap::Args, Debug)]
struct BuildRawArgs {
    #[command(flatten)]
    tx: TxArgs,
    #[command(flatten)]
    guards: SubGuards,
    #[command(flatten)]
    top_level_guards: TopLevelGuards,
}

impl SubTransactionCmd {
    pub fn run(self) -> Result<()> {
        match self.command {
            SubTransactionSubcommand::BuildRaw(args) => build_raw(&args),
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

    /// Canonical CBOR must not change what a hash is over: that in the body, or that of a datum or
    /// a script on chain (`validateCanonicalSubTx`). Plutus scripts are byte strings.
    fn check_canonical(&self) -> Result<()> {
        let mut parts = vec![("auxiliary data", &self.aux[..])];
        for (key, value) in &self.wits {
            match key {
                1 => parts.extend(elements(value)?.into_iter().map(|s| ("native script", s))),
                4 => parts.push(("datums", value)),
                5 => parts.push(("redeemers", value)),
                _ => {}
            }
        }
        for (what, bytes) in parts {
            ensure!(
                canonical(bytes)? == bytes,
                "Cannot write --out-canonical-cbor: canonicalisation would change {what} bytes in \
                 sub-transaction {} and invalidate an existing hash.",
                hex::encode(self.id())
            );
        }
        Ok(())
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
        // Indefinite above 23 witnesses.
        list(&mut d, witvkey)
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
            let witnesses = encoded(&all, |e, (vk, sig)| {
                e.array(2)?.bytes(vk)?.bytes(sig)?;
                Ok(())
            })?;
            let mut v = Vec::new();
            write_tagged_set(&mut v, &witnesses);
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

/// The CBOR of each item.
fn encoded<T>(
    items: impl IntoIterator<Item = T>,
    write: impl Fn(&mut Encoder<&mut Vec<u8>>, T) -> Result<()>,
) -> Result<Vec<Vec<u8>>> {
    items
        .into_iter()
        .map(|item| {
            let mut out = Vec::new();
            write(&mut Encoder::new(&mut out), item)?;
            Ok(out)
        })
        .collect()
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

fn read_signing_key(path: &Path) -> Result<SigningKey> {
    let accepted = [key_file::SIGNING_TYPES, &[BYRON_SKEY_TYPE]].concat();
    let (kind, key) = key_file::read_key_or_text(path, &accepted, key_file::SIGNING_TEXT)?;
    if kind == BYRON_SKEY_TYPE {
        return Ok(SigningKey::Byron);
    }
    Ok(SigningKey::Ed25519(Box::new(
        dugite_crypto::keys::PaymentSigningKey::from_bytes(&key)?,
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

/// The id and the bytes of the signed sub-transaction in `path`.
pub(super) fn read_signed(path: &Path) -> Result<([u8; 32], Vec<u8>)> {
    let cbor = read_envelope(path, SIGNED_TYPE)?;
    let tx =
        SubTx::parse(&cbor).with_context(|| format!("no sub-transaction in {}", path.display()))?;
    Ok((tx.id(), cbor))
}

/// Whether the signed sub-transaction `cbor` stays the same in a transaction in canonical CBOR
/// (`validateCanonicalSubTransactions`).
pub(super) fn check_canonical(cbor: &[u8]) -> Result<()> {
    let tx = SubTx::parse(cbor)?;
    ensure!(
        canonical(&tx.body)? == tx.body,
        "the sub-transaction {} is not canonical CBOR, and --out-canonical-cbor would change what \
         is signed. Build it with --out-canonical-cbor too",
        hex::encode(tx.id())
    );
    tx.check_canonical()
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

// ─── CBOR ────────────────────────────────────────────────────────────────────

/// Re-encode `cbor` with definite lengths and minimal integer heads; when
/// `sort_maps`, also sort map keys in RFC 7049 §3.9 order. `strings_definite`
/// joins indefinite byte/text strings (the ledger's decoders do; cardano-api's
/// `canonicaliseTerm` does not).
pub(super) fn reencode(cbor: &[u8], sort_maps: bool, strings_definite: bool) -> Result<Vec<u8>> {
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
        let owners: Vec<Vec<u8>> = owners
            .iter()
            .map(|o| dugite_serialization::encode_bytes(o))
            .collect();
        write_tagged_set(&mut out, &owners);
    }
    let relays: Vec<Vec<u8>> = p
        .relays_raw
        .iter()
        .map(|relay| reencode(relay, false, true))
        .collect::<Result<_>>()?;
    write_var_len_list(&mut out, &relays);
    out.extend_from_slice(&reencode(&p.metadata_raw, false, true)?);
    Ok(out)
}

/// A certificate file as cardano-cli reads it for a Dijkstra sub-transaction
/// (`readFileTextEnvelope` of a Dijkstra `Certificate`) and re-encodes it.
pub(super) fn dijkstra_certificate(path: &Path) -> Result<Vec<u8>> {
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

fn build_raw(args: &BuildRawArgs) -> Result<()> {
    let mut parts = args.tx.read(Within::SubTransaction)?;
    parts.add_guards(&args.guards.read()?)?;
    if let Some(dijkstra) = &mut parts.rare.dijkstra {
        dijkstra.top_level_guards = args.top_level_guards.read()?;
    }
    if parts.needs_parameters() {
        let file = args.tx.protocol_params_file.as_deref().context(
            "the sub-transaction has a Plutus script or a datum: give --protocol-params-file, for \
             the hash over the cost models",
        )?;
        let parameters = read_parameters(file)?;
        parts
            .hash_scripts(&parameters)
            .with_context(|| file.display().to_string())?;
    }
    let mut cbor = vec![0x83];
    cbor.extend(parts.body(None)?);
    cbor.extend(parts.witness_set());
    cbor.extend(parts.auxiliary_data().unwrap_or(&[0xf6]));
    if args.tx.out_canonical_cbor {
        SubTx::parse(&cbor)?.check_canonical()?;
        cbor = canonical(&cbor)?;
    }
    write_envelope(&args.tx.out_file, UNSIGNED_TYPE, LEDGER_DESCR, &cbor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_sorts_by_length_then_bytes() {
        // {24: 0, 1: 0} -> {1: 0, 24: 0}
        let c = reencode(&[0xa2, 0x18, 0x18, 0x00, 0x01, 0x00], true, false).unwrap();
        assert_eq!(c, vec![0xa2, 0x01, 0x00, 0x18, 0x18, 0x00]);
    }
}
