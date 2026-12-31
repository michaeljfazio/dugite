use super::key_file;
use super::op_cert_counter::IssueCounter;
use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use std::path::{Path, PathBuf};

#[derive(Args, Debug)]
pub struct NodeCmd {
    #[command(subcommand)]
    command: NodeSubcommand,
}

#[derive(Subcommand, Debug)]
enum NodeSubcommand {
    /// Generate node cold keys
    KeyGen {
        #[arg(long)]
        cold_verification_key_file: PathBuf,
        #[arg(long)]
        cold_signing_key_file: PathBuf,
        /// cardano-cli canonical: --operational-certificate-issue-counter-file
        /// (bare --operational-certificate-issue-counter also accepted, as in
        /// cardano-cli; --operational-certificate-counter-file is the legacy
        /// dugite spelling).
        #[arg(
            long = "operational-certificate-issue-counter-file",
            alias = "operational-certificate-issue-counter",
            alias = "operational-certificate-counter-file"
        )]
        operational_certificate_counter_file: PathBuf,
        /// Write keys as bech32 instead of a text envelope (cardano-cli)
        #[arg(long, conflicts_with_all = ["key_output_text_envelope", "key_output_format"])]
        key_output_bech32: bool,
        /// Write keys as a text envelope (cardano-cli; this is the default)
        #[arg(long, conflicts_with = "key_output_format")]
        key_output_text_envelope: bool,
        /// Deprecated cardano-cli spelling: text-envelope | bech32
        #[arg(long)]
        key_output_format: Option<String>,
    },
    /// Generate a KES key pair
    // cardano-cli canonical spelling is uppercase (it rejects `key-gen-kes`);
    // dugite keeps the lowercase form as an alias for backward compatibility.
    #[command(name = "key-gen-KES", alias = "key-gen-kes")]
    KeyGenKes {
        #[arg(long)]
        verification_key_file: PathBuf,
        #[command(flatten)]
        signing_key: NodeKeyFile,
        /// Write keys as bech32 instead of a text envelope (cardano-cli)
        #[arg(long, conflicts_with_all = ["key_output_text_envelope", "key_output_format"])]
        key_output_bech32: bool,
        /// Write keys as a text envelope (cardano-cli; this is the default)
        #[arg(long, conflicts_with = "key_output_format")]
        key_output_text_envelope: bool,
        /// Deprecated cardano-cli spelling: text-envelope | bech32
        #[arg(long)]
        key_output_format: Option<String>,
    },
    /// Generate a VRF key pair
    #[command(name = "key-gen-VRF", alias = "key-gen-vrf")]
    KeyGenVrf {
        #[arg(long)]
        verification_key_file: PathBuf,
        #[command(flatten)]
        signing_key: NodeKeyFile,
        /// Write keys as bech32 instead of a text envelope (cardano-cli)
        #[arg(long, conflicts_with_all = ["key_output_text_envelope", "key_output_format"])]
        key_output_bech32: bool,
        /// Write keys as a text envelope (cardano-cli; this is the default)
        #[arg(long, conflicts_with = "key_output_format")]
        key_output_text_envelope: bool,
        /// Deprecated cardano-cli spelling: text-envelope | bech32
        #[arg(long)]
        key_output_format: Option<String>,
    },
    /// Generate a BLS key pair, for the votes of a pool from the Dijkstra era on
    #[command(name = "key-gen-BLS", alias = "key-gen-bls")]
    KeyGenBls {
        #[arg(long)]
        verification_key_file: PathBuf,
        #[command(flatten)]
        signing_key: NodeKeyFile,
        /// Write keys as bech32 instead of a text envelope (cardano-cli)
        #[arg(long, conflicts_with_all = ["key_output_text_envelope", "key_output_format"])]
        key_output_bech32: bool,
        /// Write keys as a text envelope (cardano-cli; this is the default)
        #[arg(long, conflicts_with = "key_output_format")]
        key_output_text_envelope: bool,
        /// Deprecated cardano-cli spelling: text-envelope | bech32
        #[arg(long)]
        key_output_format: Option<String>,
    },
    /// Issue a new operational certificate
    IssueOpCert {
        #[arg(long)]
        kes_verification_key_file: PathBuf,
        #[arg(long)]
        cold_signing_key_file: PathBuf,
        #[arg(
            long = "operational-certificate-issue-counter-file",
            alias = "operational-certificate-issue-counter",
            alias = "operational-certificate-counter-file"
        )]
        operational_certificate_counter_file: PathBuf,
        #[arg(long)]
        kes_period: u64,
        #[arg(long)]
        out_file: PathBuf,
    },
    /// Create a new operational certificate issue counter
    NewCounter {
        #[arg(long)]
        cold_verification_key_file: PathBuf,
        #[arg(long)]
        counter_value: u64,
        #[arg(
            long = "operational-certificate-issue-counter-file",
            alias = "operational-certificate-issue-counter",
            alias = "operational-certificate-counter-file"
        )]
        operational_certificate_counter_file: PathBuf,
    },
    /// Get the hash of a VRF verification key
    #[command(name = "key-hash-VRF", alias = "key-hash-vrf")]
    KeyHashVrf {
        #[arg(long)]
        verification_key_file: Option<PathBuf>,
        /// VRF verification key as an inline bech32 or hex STRING
        /// (cardano-cli alternative to --verification-key-file)
        #[arg(long, conflicts_with = "verification_key_file")]
        verification_key: Option<String>,
        /// Write the hash to a file instead of stdout (cardano-cli parity)
        #[arg(long)]
        out_file: Option<PathBuf>,
    },
}

/// Key output encoding selected by the cardano-cli `--key-output-*` flags
/// (#935 item 2).
///
/// cardano-cli 11 exposes `--key-output-bech32` and
/// `--key-output-text-envelope`, having deprecated the older
/// `--key-output-format text-envelope|bech32`. All three are accepted here;
/// the text envelope is the default, matching cardano-cli and dugite's
/// previous unconditional behaviour.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum KeyOutputFormat {
    TextEnvelope,
    Bech32,
}

fn key_output_format(
    bech32_flag: bool,
    text_envelope_flag: bool,
    format: Option<&str>,
) -> Result<KeyOutputFormat> {
    if bech32_flag {
        return Ok(KeyOutputFormat::Bech32);
    }
    if text_envelope_flag {
        return Ok(KeyOutputFormat::TextEnvelope);
    }
    match format {
        None => Ok(KeyOutputFormat::TextEnvelope),
        Some("text-envelope") => Ok(KeyOutputFormat::TextEnvelope),
        Some("bech32") => Ok(KeyOutputFormat::Bech32),
        Some(other) => anyhow::bail!(
            "invalid --key-output-format \"{other}\": expected \"text-envelope\" or \"bech32\""
        ),
    }
}

/// Where the signing key of a KES, VRF or BLS key pair goes.
#[derive(Args, Debug)]
struct NodeKeyFile {
    /// Output filepath of the signing key. A file that is there is replaced.
    #[arg(
        long,
        value_name = "FILEPATH",
        required_unless_present = "signing_key_file_in_place"
    )]
    signing_key_file: Option<PathBuf>,
    /// The same, written into the file itself: one that is there keeps its owner, permissions and
    /// hard links, but a failed write can leave it incomplete.
    #[arg(long, value_name = "FILEPATH", conflicts_with = "signing_key_file")]
    signing_key_file_in_place: Option<PathBuf>,
}

impl NodeKeyFile {
    fn path(&self) -> Result<&Path> {
        let path = self.signing_key_file_in_place.as_deref();
        path.or(self.signing_key_file.as_deref())
            .context("missing: --signing-key-file")
    }
}

/// [`write_key_file`] for such a key.
fn write_signing_key_file(
    file: &NodeKeyFile,
    format: KeyOutputFormat,
    hrp: &str,
    envelope_type: &str,
    description: &str,
    payload: &[u8],
) -> Result<()> {
    let text = key_text(format, hrp, envelope_type, description, payload)?;
    match &file.signing_key_file_in_place {
        Some(path) => super::secret_file::write_in_place(path, text),
        None => super::secret_file::write_node_key(file.path()?, text),
    }
}

/// Write one key file in the selected encoding.
///
/// `hrp` is the bech32 human-readable prefix cardano-cli uses for this key
/// role (e.g. `kes_vk`, `vrf_sk`); `payload` is the RAW key bytes, which the
/// text-envelope path CBOR-wraps and the bech32 path encodes directly.
///
/// A signing key is written by [`super::secret_file`].
fn write_key_file(
    path: &Path,
    format: KeyOutputFormat,
    hrp: &str,
    envelope_type: &str,
    description: &str,
    payload: &[u8],
) -> Result<()> {
    let text = key_text(format, hrp, envelope_type, description, payload)?;
    match envelope_type {
        "StakePoolSigningKey_ed25519" => super::secret_file::write_key(path, text),
        t if t.contains("SigningKey") => anyhow::bail!("no rule for writing a {t}"),
        _ => Ok(std::fs::write(path, text)?),
    }
}

fn key_text(
    format: KeyOutputFormat,
    hrp: &str,
    envelope_type: &str,
    description: &str,
    payload: &[u8],
) -> Result<String> {
    Ok(match format {
        KeyOutputFormat::TextEnvelope => serde_json::to_string_pretty(&serde_json::json!({
            "type": envelope_type,
            "description": description,
            "cborHex": hex::encode(simple_cbor_wrap(payload)),
        }))?,
        KeyOutputFormat::Bech32 => {
            bech32::encode::<bech32::Bech32>(bech32::Hrp::parse(hrp)?, payload)?
        }
    })
}

fn simple_cbor_wrap(data: &[u8]) -> Vec<u8> {
    let mut result = Vec::new();
    if data.len() < 24 {
        result.push(0x40 | data.len() as u8);
    } else if data.len() < 256 {
        result.push(0x58);
        result.push(data.len() as u8);
    } else {
        result.push(0x59);
        result.extend_from_slice(&(data.len() as u16).to_be_bytes());
    }
    result.extend_from_slice(data);
    result
}

impl NodeCmd {
    pub fn run(self) -> Result<()> {
        match self.command {
            NodeSubcommand::KeyGen {
                cold_verification_key_file,
                cold_signing_key_file,
                operational_certificate_counter_file,
                key_output_bech32,
                key_output_text_envelope,
                key_output_format,
            } => {
                let sk = dugite_crypto::keys::PaymentSigningKey::generate();
                let vk = sk.verification_key();
                let fmt = self::key_output_format(
                    key_output_bech32,
                    key_output_text_envelope,
                    key_output_format.as_deref(),
                )?;

                let counter = IssueCounter {
                    number: 0,
                    cold_vkey: vk.to_bytes(),
                };

                write_key_file(
                    &cold_signing_key_file,
                    fmt,
                    "pool_sk",
                    "StakePoolSigningKey_ed25519",
                    "Stake Pool Operator Cold Signing Key",
                    &sk.to_bytes(),
                )?;
                write_key_file(
                    &cold_verification_key_file,
                    fmt,
                    "pool_vk",
                    "StakePoolVerificationKey_ed25519",
                    "Stake Pool Operator Cold Verification Key",
                    &vk.to_bytes(),
                )?;
                counter.write(&operational_certificate_counter_file)?;

                println!("Node cold keys generated.");
                println!(
                    "Cold verification key: {}",
                    cold_verification_key_file.display()
                );
                println!("Cold signing key: {}", cold_signing_key_file.display());
                println!(
                    "Counter: {}",
                    operational_certificate_counter_file.display()
                );
                Ok(())
            }
            NodeSubcommand::KeyGenKes {
                verification_key_file,
                signing_key,
                key_output_bech32,
                key_output_text_envelope,
                key_output_format,
            } => {
                let fmt = self::key_output_format(
                    key_output_bech32,
                    key_output_text_envelope,
                    key_output_format.as_deref(),
                )?;
                // Generate proper Sum6Kes key pair (depth-6 binary sum composition)
                use rand::RngCore;
                let mut seed = [0u8; 32];
                rand::rng().fill_bytes(&mut seed);

                let (sk_bytes, pk_bytes) = dugite_crypto::kes::kes_keygen(&seed)
                    .map_err(|e| anyhow::anyhow!("KES key generation failed: {e}"))?;

                write_signing_key_file(
                    &signing_key,
                    fmt,
                    "kes_sk",
                    "KesSigningKey_ed25519_kes_2^6",
                    "KES Signing Key",
                    &sk_bytes[..dugite_crypto::kes::KES_SECRET_KEY_SIZE],
                )?;
                write_key_file(
                    &verification_key_file,
                    fmt,
                    "kes_vk",
                    "KesVerificationKey_ed25519_kes_2^6",
                    "KES Period Verification Key",
                    &pk_bytes,
                )?;

                println!("KES key pair generated.");
                println!("Verification key: {}", verification_key_file.display());
                println!("Signing key: {}", signing_key.path()?.display());
                Ok(())
            }
            NodeSubcommand::KeyGenVrf {
                verification_key_file,
                signing_key,
                key_output_bech32,
                key_output_text_envelope,
                key_output_format,
            } => {
                let kp = dugite_crypto::vrf::generate_vrf_keypair();
                let fmt = self::key_output_format(
                    key_output_bech32,
                    key_output_text_envelope,
                    key_output_format.as_deref(),
                )?;

                write_signing_key_file(
                    &signing_key,
                    fmt,
                    "vrf_sk",
                    "VrfSigningKey_PraosVRF",
                    "VRF Signing Key",
                    &key_file::vrf_signing_key(kp.secret_key(), &kp.public_key),
                )?;
                write_key_file(
                    &verification_key_file,
                    fmt,
                    "vrf_vk",
                    "VrfVerificationKey_PraosVRF",
                    "VRF Verification Key",
                    &kp.public_key,
                )?;

                println!("VRF key pair generated.");
                println!("Verification key: {}", verification_key_file.display());
                println!("Signing key: {}", signing_key.path()?.display());
                Ok(())
            }
            NodeSubcommand::KeyGenBls {
                verification_key_file,
                signing_key,
                key_output_bech32,
                key_output_text_envelope,
                key_output_format,
            } => {
                use rand::RngCore;
                let mut seed = [0u8; 32];
                rand::rng().fill_bytes(&mut seed);
                let secret = dugite_crypto::leios::secret_of_seed(&seed);
                let (public, _) = dugite_crypto::leios::registration_key(&secret)
                    .context("BLS key generation failed")?;
                let fmt = self::key_output_format(
                    key_output_bech32,
                    key_output_text_envelope,
                    key_output_format.as_deref(),
                )?;

                write_signing_key_file(
                    &signing_key,
                    fmt,
                    "bls_sk",
                    key_file::BLS_SIGNING_TYPES[0],
                    "BLS12-381 signing key",
                    &secret,
                )?;
                write_key_file(
                    &verification_key_file,
                    fmt,
                    "bls_vk",
                    key_file::BLS_VERIFICATION_TYPE,
                    key_file::BLS_VERIFICATION_DESCRIPTION,
                    &public,
                )?;

                println!("BLS key pair generated.");
                println!("Verification key: {}", verification_key_file.display());
                println!("Signing key: {}", signing_key.path()?.display());
                Ok(())
            }
            NodeSubcommand::IssueOpCert {
                kes_verification_key_file,
                cold_signing_key_file,
                operational_certificate_counter_file,
                kes_period,
                out_file,
            } => issue_op_cert(
                &kes_verification_key_file,
                &cold_signing_key_file,
                &operational_certificate_counter_file,
                kes_period,
                &out_file,
            ),
            NodeSubcommand::NewCounter {
                cold_verification_key_file,
                counter_value,
                operational_certificate_counter_file,
            } => {
                let cold_vkey = key_file::BLOCK_ISSUER.read(&cold_verification_key_file)?;
                IssueCounter {
                    number: counter_value,
                    cold_vkey,
                }
                .write(&operational_certificate_counter_file)?;

                println!("Counter created: {counter_value}");
                println!(
                    "Counter file: {}",
                    operational_certificate_counter_file.display()
                );
                Ok(())
            }
            NodeSubcommand::KeyHashVrf {
                verification_key_file,
                verification_key,
                out_file,
            } => {
                let vrf_key_bytes = match (&verification_key_file, &verification_key) {
                    (Some(path), _) => key_file::VRF.read(path)?,
                    (None, Some(text)) => key_file::VRF.parse(text)?,
                    (None, None) => anyhow::bail!(
                        "one of --verification-key-file or --verification-key is required"
                    ),
                };
                let hash = dugite_primitives::hash::blake2b_256(&vrf_key_bytes);
                let rendered = hex::encode(hash.as_bytes());
                match out_file {
                    Some(path) => {
                        std::fs::write(&path, &rendered)?;
                        println!("VRF key hash written to: {}", path.display());
                    }
                    None => println!("{rendered}"),
                }
                Ok(())
            }
        }
    }
}

/// Issue an operational certificate. Shared between `node issue-op-cert` and `stake-pool issue-op-cert`.
pub fn issue_op_cert(
    kes_verification_key_file: &Path,
    cold_signing_key_file: &Path,
    operational_certificate_counter_file: &Path,
    kes_period: u64,
    out_file: &Path,
) -> Result<()> {
    let kes_vkey = key_file::KES.read(kes_verification_key_file)?;
    let (_, cold_sk) = key_file::read_signing_key(
        cold_signing_key_file,
        key_file::COLD_SIGNING_TYPES,
        key_file::COLD_SIGNING_TEXT,
    )?;

    // The counter must be this cold key's own: its number is this pool's next one.
    let counter = IssueCounter::read(operational_certificate_counter_file)?;
    let cold_vk = cold_sk.verification_key();
    if counter.cold_vkey != cold_vk.to_bytes() {
        anyhow::bail!(
            "Key mismatch: the signing key does not match the one that goes with the counter {}",
            operational_certificate_counter_file.display()
        );
    }
    let counter_value = counter.number;
    let next = IssueCounter {
        number: counter_value
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("the issue counter is at its highest number"))?,
        ..counter
    };
    // Build OCertSignable and sign with the cold key. The byte layout
    // (kes_vkey(32) || seqNo(8 BE) || kesPeriod(8 BE), no CBOR) lives in
    // dugite_crypto::ocert so the verifier and signer share one definition.
    let cert_body =
        dugite_crypto::ocert::ocert_signable_bytes(&kes_vkey, counter_value, kes_period);
    let signature = cold_sk.sign(&cert_body);

    // Build the full operational certificate matching Haskell's OperationalCertificate:
    // array(2) [ocert, cold_vkey]
    // where ocert = array(4) [hot_vkey, sequence_number, kes_period, cold_key_signature]
    let mut opcert_cbor = Vec::new();
    let mut enc = minicbor::Encoder::new(&mut opcert_cbor);
    enc.array(2)?;
    // [0] OCert body
    enc.array(4)?;
    enc.bytes(&kes_vkey)?;
    enc.u64(counter_value)?;
    enc.u64(kes_period)?;
    enc.bytes(&signature)?;
    // [1] Cold verification key (raw 32 bytes)
    enc.bytes(&cold_vk.to_bytes())?;

    let opcert_env = serde_json::json!({
        "type": "NodeOperationalCertificate",
        "description": "",
        "cborHex": hex::encode(&opcert_cbor)
    });

    // cardano-cli's order, `Cardano/CLI/EraIndependent/Node/Run.hs`: "Write the counter first, to
    // reduce the chance of ending up with a new cert but without updating the counter." Two
    // certificates with one number would be worse than a number that is lost. But the chain also
    // refuses a certificate more than one above the last, so first see that both can be written.
    let out_file_is_new = out_file.symlink_metadata().is_err();
    for (what, path, create) in [
        ("issue counter", operational_certificate_counter_file, false),
        ("certificate", out_file, true),
    ] {
        std::fs::OpenOptions::new()
            .write(true)
            .create(create)
            .truncate(false)
            .open(path)
            .with_context(|| {
                format!(
                    "cannot write the {what} {}; nothing has been changed",
                    path.display()
                )
            })?;
    }
    if let Err(error) = next.write(operational_certificate_counter_file) {
        if out_file_is_new {
            // The error to report is the first one.
            let _ = std::fs::remove_file(out_file);
        }
        return Err(error);
    }
    std::fs::write(out_file, serde_json::to_string_pretty(&opcert_env)?).with_context(|| {
        format!(
            "the counter is at {} already, but certificate {counter_value} could not be written to \
             {}. The chain refuses a certificate more than one above the pool's last one, so set \
             the counter back before you issue the next: dugite-cli node new-counter \
             --cold-verification-key-file COLD_VKEY --counter-value {counter_value} \
             --operational-certificate-issue-counter-file {}",
            next.number,
            out_file.display(),
            operational_certificate_counter_file.display()
        )
    })?;

    println!("Operational certificate issued.");
    println!("Certificate: {}", out_file.display());
    println!("KES period: {kes_period}");
    println!("Counter: {counter_value} -> {}", next.number);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── simple_cbor_wrap ────────────────────────────────────────────────────

    #[test]
    fn test_cbor_wrap_tiny() {
        // data.len() < 24 → one-byte header 0x40 | len
        let data = [0u8; 4];
        let wrapped = simple_cbor_wrap(&data);
        assert_eq!(wrapped[0], 0x40 | 4);
        assert_eq!(&wrapped[1..], data.as_slice());
        assert_eq!(wrapped.len(), 5);
    }

    #[test]
    fn test_cbor_wrap_medium() {
        // 24 <= len < 256 → 0x58 prefix + 1-byte length
        let data = vec![0xabu8; 32]; // 32 bytes, a common key length
        let wrapped = simple_cbor_wrap(&data);
        assert_eq!(wrapped[0], 0x58);
        assert_eq!(wrapped[1], 32);
        assert_eq!(&wrapped[2..], data.as_slice());
        assert_eq!(wrapped.len(), 34);
    }

    #[test]
    fn test_cbor_wrap_large() {
        // len >= 256 → 0x59 prefix + 2-byte big-endian length
        let data = vec![0x00u8; 300];
        let wrapped = simple_cbor_wrap(&data);
        assert_eq!(wrapped[0], 0x59);
        let declared_len = u16::from_be_bytes([wrapped[1], wrapped[2]]) as usize;
        assert_eq!(declared_len, 300);
        assert_eq!(&wrapped[3..], data.as_slice());
    }

    #[test]
    fn test_cbor_wrap_empty() {
        // Empty payload: header 0x40, no further bytes
        let wrapped = simple_cbor_wrap(&[]);
        assert_eq!(wrapped, vec![0x40]);
    }

    #[test]
    fn test_cbor_wrap_boundary_23() {
        // Exactly 23 bytes → still tiny path
        let data = vec![0xffu8; 23];
        let wrapped = simple_cbor_wrap(&data);
        assert_eq!(wrapped[0], 0x40 | 23);
        assert_eq!(wrapped.len(), 24);
    }

    #[test]
    fn test_cbor_wrap_boundary_24() {
        // Exactly 24 bytes → medium path (0x58 prefix)
        let data = vec![0xffu8; 24];
        let wrapped = simple_cbor_wrap(&data);
        assert_eq!(wrapped[0], 0x58);
        assert_eq!(wrapped[1], 24);
        assert_eq!(wrapped.len(), 26);
    }

    // ── issue_op_cert via temp files ─────────────────────────────────────────

    /// Generate a cold key pair and return JSON text-envelope strings.
    fn make_cold_key_pair() -> (String, String) {
        let sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let vk = sk.verification_key();
        let sk_json = serde_json::json!({
            "type": "StakePoolSigningKey_ed25519",
            "description": "Stake Pool Operator Signing Key",
            "cborHex": hex::encode(simple_cbor_wrap(&sk.to_bytes()))
        });
        let vk_json = serde_json::json!({
            "type": "StakePoolVerificationKey_ed25519",
            "description": "Stake Pool Operator Verification Key",
            "cborHex": hex::encode(simple_cbor_wrap(&vk.to_bytes()))
        });
        (
            serde_json::to_string_pretty(&sk_json).unwrap(),
            serde_json::to_string_pretty(&vk_json).unwrap(),
        )
    }

    /// Generate a KES key pair and return (sk_json, vk_json, pk_bytes).
    fn make_kes_key_pair() -> (String, String, [u8; 32]) {
        use rand::RngCore;
        let mut seed = [0u8; 32];
        rand::rng().fill_bytes(&mut seed);
        let (sk_bytes, pk_bytes) = dugite_crypto::kes::kes_keygen(&seed).unwrap();
        let sk_json = serde_json::json!({
            "type": "KesSigningKey_ed25519_kes_2^6",
            "description": "KES Signing Key",
            "cborHex": hex::encode(simple_cbor_wrap(&sk_bytes))
        });
        let vk_json = serde_json::json!({
            "type": "KesVerificationKey_ed25519_kes_2^6",
            "description": "KES Period Verification Key",
            "cborHex": hex::encode(simple_cbor_wrap(&pk_bytes))
        });
        (
            serde_json::to_string_pretty(&sk_json).unwrap(),
            serde_json::to_string_pretty(&vk_json).unwrap(),
            pk_bytes,
        )
    }

    /// The counter that goes with a cold signing key from `make_cold_key_pair`.
    fn write_counter(path: &std::path::Path, number: u64, cold_skey_json: &str) {
        let env: serde_json::Value = serde_json::from_str(cold_skey_json).unwrap();
        let raw = hex::decode(&env["cborHex"].as_str().unwrap()[4..]).unwrap();
        let skey = dugite_crypto::keys::PaymentSigningKey::from_bytes(&raw).unwrap();
        IssueCounter {
            number,
            cold_vkey: skey.verification_key().to_bytes(),
        }
        .write(path)
        .unwrap();
    }

    #[test]
    fn test_issue_op_cert_produces_valid_envelope() {
        let dir = tempfile::tempdir().unwrap();
        let cold_sk_path = dir.path().join("cold.skey");
        let cold_vk_path = dir.path().join("cold.vkey");
        let kes_vk_path = dir.path().join("kes.vkey");
        let counter_path = dir.path().join("counter.json");
        let opcert_path = dir.path().join("opcert.json");

        let (cold_sk, _cold_vk) = make_cold_key_pair();
        let (_kes_sk, kes_vk, _kes_pk_bytes) = make_kes_key_pair();

        std::fs::write(&cold_sk_path, &cold_sk).unwrap();
        std::fs::write(&kes_vk_path, &kes_vk).unwrap();
        std::fs::write(&cold_vk_path, &_cold_vk).unwrap();

        write_counter(&counter_path, 0, &cold_sk);

        let result = issue_op_cert(&kes_vk_path, &cold_sk_path, &counter_path, 0, &opcert_path);
        assert!(result.is_ok(), "issue_op_cert failed: {:?}", result.err());

        // Verify the output file is valid JSON with the right type
        let content = std::fs::read_to_string(&opcert_path).unwrap();
        let env: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(env["type"].as_str().unwrap(), "NodeOperationalCertificate");
        assert!(env["cborHex"].as_str().is_some());

        // Verify counter was incremented
        let counter_content = std::fs::read_to_string(&counter_path).unwrap();
        let counter_env: serde_json::Value = serde_json::from_str(&counter_content).unwrap();
        let desc = counter_env["description"].as_str().unwrap();
        assert!(
            desc.contains('1'),
            "counter must be incremented to 1, got: {desc}"
        );
    }

    #[test]
    fn test_issue_op_cert_counter_increments() {
        let dir = tempfile::tempdir().unwrap();
        let cold_sk_path = dir.path().join("cold.skey");
        let kes_vk_path = dir.path().join("kes.vkey");
        let counter_path = dir.path().join("counter.json");
        let opcert_path = dir.path().join("opcert.json");

        let (cold_sk, _) = make_cold_key_pair();
        let (_, kes_vk, _) = make_kes_key_pair();

        std::fs::write(&cold_sk_path, &cold_sk).unwrap();
        std::fs::write(&kes_vk_path, &kes_vk).unwrap();

        write_counter(&counter_path, 5, &cold_sk);

        issue_op_cert(&kes_vk_path, &cold_sk_path, &counter_path, 42, &opcert_path).unwrap();

        let counter_content = std::fs::read_to_string(&counter_path).unwrap();
        let updated: serde_json::Value = serde_json::from_str(&counter_content).unwrap();
        assert!(
            updated["description"].as_str().unwrap().contains('6'),
            "counter must advance from 5 to 6"
        );
    }

    // ── issue_op_cert: certificate structure + signature ─────────────────────

    /// The issued opcert must decode as array(2)[array(4)[kes_vkey, seq, period,
    /// sig], cold_vkey] and the signature must verify with the cold key over
    /// the shared OCertSignable byte layout. This is what a Haskell node checks
    /// when the certificate is presented in a block header.
    #[test]
    fn test_issue_op_cert_cbor_structure_and_signature() {
        let dir = tempfile::tempdir().unwrap();
        let cold_sk_path = dir.path().join("cold.skey");
        let kes_vk_path = dir.path().join("kes.vkey");
        let counter_path = dir.path().join("counter.json");
        let opcert_path = dir.path().join("opcert.json");

        let cold_sk = dugite_crypto::keys::PaymentSigningKey::generate();
        let cold_vk = cold_sk.verification_key();
        let sk_json = serde_json::json!({
            "type": "StakePoolSigningKey_ed25519",
            "description": "",
            "cborHex": hex::encode(simple_cbor_wrap(&cold_sk.to_bytes()))
        });
        std::fs::write(&cold_sk_path, serde_json::to_string(&sk_json).unwrap()).unwrap();

        let (_, kes_vk_json, kes_pk_bytes) = make_kes_key_pair();
        std::fs::write(&kes_vk_path, &kes_vk_json).unwrap();

        IssueCounter {
            number: 3,
            cold_vkey: cold_vk.to_bytes(),
        }
        .write(&counter_path)
        .unwrap();

        issue_op_cert(&kes_vk_path, &cold_sk_path, &counter_path, 17, &opcert_path).unwrap();

        let env: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&opcert_path).unwrap()).unwrap();
        let opcert_cbor = hex::decode(env["cborHex"].as_str().unwrap()).unwrap();

        let mut d = minicbor::Decoder::new(&opcert_cbor);
        assert_eq!(d.array().unwrap(), Some(2), "opcert must be array(2)");
        assert_eq!(d.array().unwrap(), Some(4), "ocert body must be array(4)");
        let hot_vkey = d.bytes().unwrap();
        assert_eq!(
            hot_vkey,
            kes_pk_bytes.as_slice(),
            "hot vkey must be the KES vkey"
        );
        let seq = d.u64().unwrap();
        assert_eq!(seq, 3, "sequence number must be the pre-increment counter");
        let period = d.u64().unwrap();
        assert_eq!(period, 17);
        let sig = d.bytes().unwrap().to_vec();
        assert_eq!(sig.len(), 64, "Ed25519 signature is 64 bytes");
        let embedded_cold_vk = d.bytes().unwrap();
        assert_eq!(embedded_cold_vk, cold_vk.to_bytes().as_slice());

        // Signature must verify over the canonical OCertSignable layout.
        let signable = dugite_crypto::ocert::ocert_signable_bytes(&kes_pk_bytes, 3, 17);
        cold_vk
            .verify(&signable, &sig)
            .expect("opcert signature must verify with the cold verification key");
    }

    // ── issue_op_cert error paths ────────────────────────────────────────────

    #[test]
    fn test_issue_op_cert_missing_kes_cbor_hex_errors() {
        let dir = tempfile::tempdir().unwrap();
        let kes_vk_path = dir.path().join("kes.vkey");
        let cold_sk_path = dir.path().join("cold.skey");
        let counter_path = dir.path().join("counter.json");
        let opcert_path = dir.path().join("opcert.json");

        // KES envelope with no cborHex field at all.
        std::fs::write(
            &kes_vk_path,
            r#"{"type": "KesVerificationKey_ed25519_kes_2^6"}"#,
        )
        .unwrap();
        let (cold_sk, _) = make_cold_key_pair();
        std::fs::write(&cold_sk_path, &cold_sk).unwrap();
        write_counter(&counter_path, 0, &cold_sk);

        let result = issue_op_cert(&kes_vk_path, &cold_sk_path, &counter_path, 0, &opcert_path);
        assert!(result.is_err(), "missing cborHex in KES vkey must error");
        assert!(
            !opcert_path.exists(),
            "no certificate may be written on failure"
        );
    }

    #[test]
    fn test_issue_op_cert_nonexistent_counter_file_errors() {
        let dir = tempfile::tempdir().unwrap();
        let kes_vk_path = dir.path().join("kes.vkey");
        let cold_sk_path = dir.path().join("cold.skey");
        let opcert_path = dir.path().join("opcert.json");

        let (cold_sk, _) = make_cold_key_pair();
        let (_, kes_vk, _) = make_kes_key_pair();
        std::fs::write(&cold_sk_path, &cold_sk).unwrap();
        std::fs::write(&kes_vk_path, &kes_vk).unwrap();

        let result = issue_op_cert(
            &kes_vk_path,
            &cold_sk_path,
            &dir.path().join("missing-counter.json"),
            0,
            &opcert_path,
        );
        assert!(result.is_err(), "nonexistent counter file must error");
    }

    #[test]
    fn test_issue_op_cert_truncated_cold_key_errors() {
        let dir = tempfile::tempdir().unwrap();
        let kes_vk_path = dir.path().join("kes.vkey");
        let cold_sk_path = dir.path().join("cold.skey");
        let counter_path = dir.path().join("counter.json");
        let opcert_path = dir.path().join("opcert.json");

        let (_, kes_vk, _) = make_kes_key_pair();
        std::fs::write(&kes_vk_path, &kes_vk).unwrap();
        // 16-byte cold key payload — invalid for Ed25519.
        let bad_sk = serde_json::json!({
            "type": "StakePoolSigningKey_ed25519",
            "description": "",
            "cborHex": format!("5810{}", hex::encode([0u8; 16]))
        });
        std::fs::write(&cold_sk_path, serde_json::to_string(&bad_sk).unwrap()).unwrap();
        write_counter(&counter_path, 0, &make_cold_key_pair().0);

        let result = issue_op_cert(&kes_vk_path, &cold_sk_path, &counter_path, 0, &opcert_path);
        assert!(result.is_err(), "truncated cold key must error");
    }

    // ── NodeCmd::run key generation paths ────────────────────────────────────

    #[test]
    fn test_run_key_gen_writes_cold_keys_and_counter() {
        let dir = tempfile::tempdir().unwrap();
        let vk_path = dir.path().join("cold.vkey");
        let sk_path = dir.path().join("cold.skey");
        let counter_path = dir.path().join("counter.json");

        NodeCmd {
            command: NodeSubcommand::KeyGen {
                key_output_bech32: false,
                key_output_text_envelope: false,
                key_output_format: None,
                cold_verification_key_file: vk_path.clone(),
                cold_signing_key_file: sk_path.clone(),
                operational_certificate_counter_file: counter_path.clone(),
            },
        }
        .run()
        .unwrap();

        let vk_env: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&vk_path).unwrap()).unwrap();
        let sk_env: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&sk_path).unwrap()).unwrap();
        assert_eq!(vk_env["type"], "StakePoolVerificationKey_ed25519");
        assert_eq!(sk_env["type"], "StakePoolSigningKey_ed25519");

        // The written signing key must derive the written verification key.
        let sk_cbor = hex::decode(sk_env["cborHex"].as_str().unwrap()).unwrap();
        let vk_cbor = hex::decode(vk_env["cborHex"].as_str().unwrap()).unwrap();
        let sk = dugite_crypto::keys::PaymentSigningKey::from_bytes(&sk_cbor[2..]).unwrap();
        assert_eq!(
            sk.verification_key().to_bytes().as_slice(),
            &vk_cbor[2..],
            "cold vkey file must match the cold skey file"
        );

        // Counter: array(2)[0, vkey], the key as in its own file, as cardano-cli writes it.
        let counter_env: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&counter_path).unwrap()).unwrap();
        assert_eq!(
            counter_env["type"],
            "NodeOperationalCertificateIssueCounter"
        );
        let counter_cbor = hex::decode(counter_env["cborHex"].as_str().unwrap()).unwrap();
        let mut d = minicbor::Decoder::new(&counter_cbor);
        assert_eq!(d.array().unwrap(), Some(2));
        assert_eq!(d.u64().unwrap(), 0, "fresh counter must start at 0");
        assert_eq!(
            counter_cbor[d.position()..],
            vk_cbor,
            "counter must hold the cold vkey"
        );
    }

    #[test]
    fn test_run_key_gen_kes_envelope_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let vk_path = dir.path().join("kes.vkey");
        let sk_path = dir.path().join("kes.skey");

        NodeCmd {
            command: NodeSubcommand::KeyGenKes {
                key_output_bech32: false,
                key_output_text_envelope: false,
                key_output_format: None,
                verification_key_file: vk_path.clone(),
                signing_key: NodeKeyFile {
                    signing_key_file: Some(sk_path.clone()),
                    signing_key_file_in_place: None,
                },
            },
        }
        .run()
        .unwrap();

        let vk_env: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&vk_path).unwrap()).unwrap();
        let sk_env: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&sk_path).unwrap()).unwrap();
        assert_eq!(vk_env["type"], "KesVerificationKey_ed25519_kes_2^6");
        assert_eq!(sk_env["type"], "KesSigningKey_ed25519_kes_2^6");
        // vkey: 32 bytes → 5820; skey: 608 bytes (Sum6Kes) → 590260.
        assert!(vk_env["cborHex"].as_str().unwrap().starts_with("5820"));
        assert!(sk_env["cborHex"].as_str().unwrap().starts_with("590260"));
    }

    #[test]
    fn test_run_key_gen_vrf_envelope_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let vk_path = dir.path().join("vrf.vkey");
        let sk_path = dir.path().join("vrf.skey");

        NodeCmd {
            command: NodeSubcommand::KeyGenVrf {
                key_output_bech32: false,
                key_output_text_envelope: false,
                key_output_format: None,
                verification_key_file: vk_path.clone(),
                signing_key: NodeKeyFile {
                    signing_key_file: Some(sk_path.clone()),
                    signing_key_file_in_place: None,
                },
            },
        }
        .run()
        .unwrap();

        let vk_env: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&vk_path).unwrap()).unwrap();
        let sk_env: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&sk_path).unwrap()).unwrap();
        assert_eq!(vk_env["type"], "VrfVerificationKey_PraosVRF");
        assert_eq!(sk_env["type"], "VrfSigningKey_PraosVRF");
        assert!(vk_env["cborHex"].as_str().unwrap().starts_with("5820"));
        assert!(sk_env["cborHex"].as_str().unwrap().starts_with("5840"));
    }

    // ── NewCounter ───────────────────────────────────────────────────────────

    #[test]
    fn test_run_new_counter_writes_requested_value() {
        let dir = tempfile::tempdir().unwrap();
        let vk_path = dir.path().join("cold.vkey");
        let counter_path = dir.path().join("counter.json");

        let (_, cold_vk) = make_cold_key_pair();
        std::fs::write(&vk_path, &cold_vk).unwrap();

        NodeCmd {
            command: NodeSubcommand::NewCounter {
                cold_verification_key_file: vk_path.clone(),
                counter_value: 42,
                operational_certificate_counter_file: counter_path.clone(),
            },
        }
        .run()
        .unwrap();

        let env: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&counter_path).unwrap()).unwrap();
        assert_eq!(env["type"], "NodeOperationalCertificateIssueCounter");
        assert_eq!(
            env["description"].as_str().unwrap(),
            "Next certificate issue number: 42"
        );

        let cbor = hex::decode(env["cborHex"].as_str().unwrap()).unwrap();
        let mut d = minicbor::Decoder::new(&cbor);
        assert_eq!(d.array().unwrap(), Some(2));
        assert_eq!(d.u64().unwrap(), 42, "counter CBOR must carry the value");
        // The embedded bytes are the key itself, as cardano-cli writes them, not its CBOR.
        let vk_env: serde_json::Value = serde_json::from_str(&cold_vk).unwrap();
        let vk_cbor = hex::decode(vk_env["cborHex"].as_str().unwrap()).unwrap();
        assert_eq!(d.bytes().unwrap(), &vk_cbor[2..]);
    }

    #[test]
    fn test_run_new_counter_missing_cbor_hex_errors() {
        let dir = tempfile::tempdir().unwrap();
        let vk_path = dir.path().join("cold.vkey");
        let counter_path = dir.path().join("counter.json");
        std::fs::write(&vk_path, r#"{"type": "StakePoolVerificationKey_ed25519"}"#).unwrap();

        let result = NodeCmd {
            command: NodeSubcommand::NewCounter {
                cold_verification_key_file: vk_path,
                counter_value: 1,
                operational_certificate_counter_file: counter_path.clone(),
            },
        }
        .run();
        assert!(result.is_err(), "missing cborHex must error");
        assert!(!counter_path.exists(), "no counter file on failure");
    }

    // ── KeyHashVrf error paths ───────────────────────────────────────────────

    #[test]
    fn test_run_key_hash_vrf_missing_cbor_hex_errors() {
        let dir = tempfile::tempdir().unwrap();
        let vk_path = dir.path().join("vrf.vkey");
        std::fs::write(&vk_path, r#"{"type": "VrfVerificationKey_PraosVRF"}"#).unwrap();

        let result = NodeCmd {
            command: NodeSubcommand::KeyHashVrf {
                verification_key: None,
                out_file: None,
                verification_key_file: Some(vk_path),
            },
        }
        .run();
        assert!(result.is_err(), "missing cborHex must error");
    }

    #[test]
    fn test_run_key_hash_vrf_bad_hex_errors() {
        let dir = tempfile::tempdir().unwrap();
        let vk_path = dir.path().join("vrf.vkey");
        std::fs::write(&vk_path, r#"{"cborHex": "xyz"}"#).unwrap();

        let result = NodeCmd {
            command: NodeSubcommand::KeyHashVrf {
                verification_key: None,
                out_file: None,
                verification_key_file: Some(vk_path),
            },
        }
        .run();
        assert!(result.is_err(), "non-hex cborHex must error");
    }
}
