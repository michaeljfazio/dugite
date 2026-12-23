//! Byron key conversion subcommands.
//!
//! Matches the `cardano-cli byron key <subcommand>` surface:
//!
//! | subcommand                  | action                                                          |
//! |-----------------------------|-----------------------------------------------------------------|
//! | `signing-key-address`       | Derive a Byron base58 address from a signing key                |
//! | `signing-key-public`        | Extract the public verification key from a signing key          |
//! | `migrate-delegate-key-from` | Write a legacy key as `cardano-cli byron key keygen` does       |
//! | `convert-byron-key`         | Put a Byron signing key into a text envelope                    |
//! | `convert-byron-genesis-vkey`| Make a `GenesisVerificationKey_ed25519` of a Byron genesis key  |
//!
//! cardano-cli has the last two under `key`, with other options.
//!
//! ## The files of a Byron signing key
//!
//! The key has 128 bytes: the extended secret key (64), the public key (32) and the chain code
//! (32). `cardano-cli byron key` keeps it in a binary file, not in a text envelope, in one of two
//! forms (cardano-cli 11.7.0.0, Byron/Key.hs L93-105):
//!
//! - Byron era: the key as one CBOR byte string. `keygen` writes it.
//! - Legacy, of cardano-sl: `[[vss key], [key], [_ ], []]` (Byron/Legacy.hs L59-75).
//!
//! `key convert-byron-key` puts the key into a text envelope, which the `byron key` commands of
//! cardano-cli do not read. Ours do, and also the envelopes of earlier dugite-cli versions.
//!
//! ## Byron public key format
//!
//! The verification key (vkey) is 64 bytes:
//! - bytes  0-31: Ed25519 public key point (compressed)
//! - bytes 32-63: 32-byte chain code
//!
//! ## Byron address construction (PubKey address)
//!
//! ```text
//! spending_data = array(2)[i64(0), bstr(64)(pubkey_concat_chaincode)]
//! attributes    = map(0)  // mainnet; testnet: map(1){ 2 => bstr(cbor(magic)) }
//! addr_spec     = array(3)[u8(0), spending_data, attributes]
//! root          = Blake2b-224(SHA3-256(addr_spec))
//! inner         = array(3)[bstr(28)(root), attributes, u8(0)]
//! wire          = array(2)[tag(24, bstr(inner)), crc32_u32]
//! address       = base58(wire)
//! ```

use super::envelope::NodeNetwork;
use super::key_file;
use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use std::path::{Path, PathBuf};

/// Byron key operations.
#[derive(Args, Debug)]
pub struct ByronKeyCmd {
    #[command(subcommand)]
    command: ByronKeySubcommand,
}

#[derive(Subcommand, Debug)]
enum ByronKeySubcommand {
    /// Derive the Byron base58 address corresponding to a signing key.
    SigningKeyAddress {
        /// Path to the signing key file
        #[arg(long)]
        secret: PathBuf,

        /// The signing key is in the legacy format of cardano-sl
        #[arg(long, conflicts_with = "byron_formats")]
        byron_legacy_formats: bool,

        /// The signing key is in the format of the Byron era, and so is the address (default)
        #[arg(long, conflicts_with = "shelley_formats")]
        byron_formats: bool,

        /// Use Shelley address format (bech32)
        #[arg(long, conflicts_with = "byron_formats")]
        shelley_formats: bool,

        #[command(flatten)]
        network: NodeNetwork,
    },

    /// Print the public verification key corresponding to a signing key.
    SigningKeyPublic {
        /// The signing key is in the legacy format of cardano-sl
        #[arg(long, conflicts_with = "byron_formats")]
        byron_legacy_formats: bool,

        /// The signing key is in the format of the Byron era (default)
        #[arg(long)]
        byron_formats: bool,

        /// Path to the signing key file
        #[arg(long)]
        secret: PathBuf,
    },

    /// Write a legacy signing key in the format of `cardano-cli byron key keygen`.
    MigrateDelegateKeyFrom {
        /// The source is in the legacy format of cardano-sl (default)
        #[arg(long, conflicts_with = "byron_formats")]
        byron_legacy_formats: bool,

        /// The source is in the format of the Byron era already
        #[arg(long)]
        byron_formats: bool,

        /// Source signing key file
        #[arg(long)]
        from: PathBuf,

        /// Destination signing key file, which must not exist
        #[arg(long)]
        to: PathBuf,
    },

    /// Put a Byron signing key into a text envelope, as `key convert-byron-key` does.
    ConvertByronKey {
        /// Path to the Byron signing key file
        #[arg(long)]
        byron_signing_key_file: PathBuf,

        /// Output path for the text envelope
        #[arg(long)]
        out_file: PathBuf,
    },

    /// Convert a Byron genesis verification-key envelope to the Shelley format.
    ConvertByronGenesisVkey {
        /// Path to the Byron genesis verification key file
        #[arg(long)]
        byron_genesis_vkey_file: PathBuf,

        /// Output path for the converted Shelley genesis verification key file
        #[arg(long)]
        vkey_file_out: PathBuf,
    },
}

impl ByronKeyCmd {
    pub fn run(self) -> Result<()> {
        match self.command {
            ByronKeySubcommand::SigningKeyAddress {
                secret,
                byron_legacy_formats,
                byron_formats: _,
                shelley_formats,
                network,
            } => cmd_signing_key_address(&secret, byron_legacy_formats, shelley_formats, &network),

            ByronKeySubcommand::SigningKeyPublic {
                byron_legacy_formats,
                byron_formats: _,
                secret,
            } => cmd_signing_key_public(&secret, byron_legacy_formats),

            ByronKeySubcommand::MigrateDelegateKeyFrom {
                byron_legacy_formats: _,
                byron_formats,
                from,
                to,
            } => cmd_migrate_delegate_key_from(&from, &to, !byron_formats),

            ByronKeySubcommand::ConvertByronKey {
                byron_signing_key_file,
                out_file,
            } => cmd_convert_byron_key(&byron_signing_key_file, &out_file),

            ByronKeySubcommand::ConvertByronGenesisVkey {
                byron_genesis_vkey_file,
                vkey_file_out,
            } => cmd_convert_byron_genesis_vkey(&byron_genesis_vkey_file, &vkey_file_out),
        }
    }
}

// ---------------------------------------------------------------------------
// Command implementations
// ---------------------------------------------------------------------------

/// `signing-key-address` — derive the Byron address for a signing key.
fn cmd_signing_key_address(
    secret_path: &Path,
    is_legacy: bool,
    shelley_formats: bool,
    network: &NodeNetwork,
) -> Result<()> {
    let testnet_magic = network.testnet_magic()?;
    let key = read_byron_signing_key(secret_path, is_legacy)?;
    let pubkey: [u8; 32] = key[64..96].try_into()?;
    let chain_code: [u8; 32] = key[96..].try_into()?;

    if shelley_formats {
        // Shelley-format output: enterprise address bech32
        let network_tag = match testnet_magic {
            None => {
                // mainnet
                1u8
            }
            Some(_) => 0u8,
        };
        // Enterprise address: header = (0b0110 << 4) | network
        let mut addr_bytes = Vec::with_capacity(29);
        addr_bytes.push(0x60 | network_tag);
        let vk_hash = dugite_primitives::hash::blake2b_224(&pubkey);
        addr_bytes.extend_from_slice(vk_hash.as_bytes());
        let hrp = if testnet_magic.is_none() {
            "addr"
        } else {
            "addr_test"
        };
        let bech32_addr = bech32::encode::<bech32::Bech32>(bech32::Hrp::parse(hrp)?, &addr_bytes)?;
        println!("{}", bech32_addr);
    } else {
        // Byron format: base58
        let network_tag = match testnet_magic {
            None => None,
            // cardano-cli takes a larger number from CARDANO_NODE_NETWORK_ID modulo 2^32: an
            // address of another network than the one asked for.
            Some(magic) => {
                let magic = u32::try_from(magic)
                    .with_context(|| format!("the testnet magic {magic} is too large"))?;
                Some(minicbor::to_vec(magic)?)
            }
        };

        // Build a Byron PubKey address from the (pubkey, chain_code) pair.
        let wire_bytes = byron_pubkey_address(&pubkey, &chain_code, network_tag.as_deref())?;
        let addr_b58 = bs58::encode(&wire_bytes).into_string();
        println!("{}", addr_b58);
    }

    Ok(())
}

/// `signing-key-public` — print the hex public key from a signing key.
fn cmd_signing_key_public(secret_path: &Path, is_legacy: bool) -> Result<()> {
    let key = read_byron_signing_key(secret_path, is_legacy)?;
    // The public key and the chain code
    println!("{}", hex::encode(&key[64..]));

    Ok(())
}

/// `migrate-delegate-key-from` — write a signing key as `cardano-cli byron key keygen` does.
fn cmd_migrate_delegate_key_from(from_path: &Path, to_path: &Path, is_legacy: bool) -> Result<()> {
    let key = read_byron_signing_key(from_path, is_legacy)?;
    if to_path.symlink_metadata().is_ok() {
        bail!(
            "the output file must not exist already: {}",
            to_path.display()
        );
    }
    super::secret_file::write_key(to_path, cbor_wrap(&key))?;

    println!("Byron delegate key migrated to: {}", to_path.display());
    Ok(())
}

/// `convert-byron-key` — put a Byron signing key into the text envelope that
/// `cardano-cli key convert-byron-key --byron-payment-key-type` writes.
fn cmd_convert_byron_key(from_path: &Path, out_path: &Path) -> Result<()> {
    let key = read_byron_signing_key(from_path, false)?;

    let kind = "PaymentSigningKeyByron_ed25519_bip32";
    let envelope = key_file::envelope_text(kind, "", &cbor_wrap(&key));
    super::secret_file::write_key(out_path, envelope)
        .with_context(|| format!("writing {}", out_path.display()))?;

    println!(
        "Converted Byron signing key written to: {}",
        out_path.display()
    );
    Ok(())
}

/// `convert-byron-genesis-vkey` — convert a Byron genesis vkey to the Shelley format.
fn cmd_convert_byron_genesis_vkey(from_path: &Path, out_path: &Path) -> Result<()> {
    let (_, raw) = key_file::read_key(from_path, key_file::BYRON_GENESIS_TYPES)?;

    // Without the chain code, as `cardano-cli key convert-byron-genesis-vkey` writes it.
    let pubkey_bytes = &raw[..32];

    let kind = "GenesisVerificationKey_ed25519";
    let envelope = key_file::envelope_text(kind, "", &cbor_wrap(pubkey_bytes));
    std::fs::write(out_path, envelope)
        .with_context(|| format!("writing {}", out_path.display()))?;

    println!(
        "Converted Byron genesis vkey written to: {}",
        out_path.display()
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Byron key loading helpers
// ---------------------------------------------------------------------------

/// A Byron signing key: extended secret key, public key, chain code.
///
/// `is_legacy` is the form of a binary file; a text envelope says itself what it is. The public
/// key is the one in the file, as in cardano-cli. Bytes after the key are ignored there too.
///
/// No error repeats anything of the file but the type of an envelope.
pub(super) fn read_byron_signing_key(path: &Path, is_legacy: bool) -> Result<[u8; 128]> {
    let file = std::fs::read(path)
        .with_context(|| format!("cannot read the key file {}", path.display()))?;
    let parse = || -> Result<[u8; 128]> {
        if file.trim_ascii_start().starts_with(b"{") {
            let text = std::str::from_utf8(&file).context("a text envelope is not UTF-8")?;
            let (_, key) = key_file::parse_key(text, key_file::BYRON_SIGNING_TYPES)?;
            if key.len() == 128 {
                return Ok(key[..].try_into()?);
            }
            // dugite-cli 2.8 and earlier left the public key out.
            let secret: [u8; 64] = key[..64].try_into()?;
            let public = extended_scalar_to_pubkey(&secret)?;
            return Ok([&secret[..], &public, &key[64..]].concat()[..].try_into()?);
        }
        let mut decoder = minicbor::Decoder::new(&file);
        let key = if is_legacy {
            legacy_key(&mut decoder)
        } else {
            decoder.bytes().ok()
        };
        key.and_then(|key| key.try_into().ok()).with_context(|| {
            if is_legacy {
                "no Byron signing key in the legacy format of cardano-sl (for a file of \
                 `cardano-cli byron key keygen` give --byron-formats, or to \
                 `key convert-byron-key` a type without `legacy`)"
            } else {
                "no Byron signing key: neither the binary file of `cardano-cli byron key keygen` \
                 nor a text envelope (for a key of cardano-sl, choose the legacy format)"
            }
        })
    };
    parse().with_context(|| path.display().to_string())
}

/// The key in cardano-sl's `UserSecret`: `[[vss key], [key], [_ ], []]`. cardano-cli 11.7.0.0,
/// `decodeLegacyDelegateKey` (Byron/Legacy.hs L59-75).
fn legacy_key<'b>(decoder: &mut minicbor::Decoder<'b>) -> Option<&'b [u8]> {
    use minicbor::data::Type;
    let list = |decoder: &mut minicbor::Decoder<'b>, length: Option<u64>| {
        (decoder.array().ok()? == length).then_some(())
    };
    list(decoder, Some(4))?;
    list(decoder, Some(1))?;
    decoder.bytes().ok()?;
    list(decoder, Some(1))?;
    let key = decoder.bytes().ok()?;
    list(decoder, None)?;
    while decoder.datatype().ok()? == Type::Null {
        decoder.null().ok()?;
    }
    if decoder.datatype().ok()? != Type::Break {
        return None;
    }
    decoder.set_position(decoder.position() + 1);
    list(decoder, Some(0))?;
    Some(key)
}

// ---------------------------------------------------------------------------
// Byron address construction helpers
// ---------------------------------------------------------------------------

/// Derive a compressed Ed25519 public key from a 64-byte extended scalar.
///
/// The first 32 bytes of a BIP32-Ed25519 extended key are the pre-clamped
/// Ed25519 scalar (already satisfying the BIP32-Ed25519 clamping invariant).
/// The public key = scalar × B (Ed25519 base point), compressed to 32 bytes.
///
/// We use `curve25519-dalek`'s `Scalar` + base-point multiplication
/// rather than ed25519-dalek's `ExpandedSecretKey` (which is behind the `hazmat` feature
/// gate). This mirrors Cardano's `toXPub` → `getPublicKey` operation exactly.
fn extended_scalar_to_pubkey(sk_extended_64: &[u8; 64]) -> Result<[u8; 32]> {
    use curve25519_dalek::{edwards::EdwardsPoint, scalar::Scalar};

    // The scalar occupies the first 32 bytes of the extended key.
    let mut scalar_bytes = [0u8; 32];
    scalar_bytes.copy_from_slice(&sk_extended_64[..32]);

    // The scalar is already clamped by the BIP32 derivation, so it is NOT clamped
    // again here. Only its low 255 bits count. Reducing it mod the group order does not
    // change the result: B has exactly that order.
    scalar_bytes[31] &= 0x7f;
    let scalar = Scalar::from_bytes_mod_order(scalar_bytes);

    // Public key = scalar × B, compressed.
    let public_point = EdwardsPoint::mul_base(&scalar);
    Ok(public_point.compress().to_bytes())
}

/// Build a Byron PubKey address wire-format blob.
///
/// Spending data for a PubKey address = `array(2)[i64(0), bstr(64)(pubkey||chain_code)]`
/// (variant index 0 = PubKey).
fn byron_pubkey_address(
    pubkey: &[u8; 32],
    chain_code: &[u8; 32],
    network_tag_cbor: Option<&[u8]>,
) -> Result<Vec<u8>> {
    use blake2b_simd::Params as Blake2bParams;
    use sha3::{Digest, Sha3_256};

    // Build spending data: array(2)[i64(0), bstr(64)]
    let mut vkey64 = [0u8; 64];
    vkey64[..32].copy_from_slice(pubkey);
    vkey64[32..].copy_from_slice(chain_code);
    let spending = {
        let mut buf = Vec::new();
        let mut e = minicbor::Encoder::new(&mut buf);
        e.array(2)
            .map_err(|e| anyhow::anyhow!("CBOR: {}", e))?
            .i64(0)
            .map_err(|e| anyhow::anyhow!("CBOR: {}", e))?
            .bytes(&vkey64)
            .map_err(|e| anyhow::anyhow!("CBOR: {}", e))?;
        buf
    };

    // Build attributes CBOR
    let attrs_cbor = {
        let mut buf = Vec::new();
        let mut e = minicbor::Encoder::new(&mut buf);
        match network_tag_cbor {
            None => {
                e.map(0).map_err(|e| anyhow::anyhow!("CBOR: {}", e))?;
            }
            Some(tag) => {
                e.map(1).map_err(|e| anyhow::anyhow!("CBOR: {}", e))?;
                e.u8(2).map_err(|e| anyhow::anyhow!("CBOR: {}", e))?;
                e.bytes(tag).map_err(|e| anyhow::anyhow!("CBOR: {}", e))?;
            }
        }
        buf
    };

    // addr_spec = array(3)[u8(0=PubKey), spending_cbor, attrs_cbor]
    let addr_spec = {
        let mut buf = Vec::new();
        buf.push(0x83u8); // array(3) header
        buf.push(0x00u8); // addr_type = 0 (PubKey), CBOR uint small
        buf.extend_from_slice(&spending);
        buf.extend_from_slice(&attrs_cbor);
        buf
    };

    // root = Blake2b-224(SHA3-256(addr_spec))
    let sha3_out: [u8; 32] = Sha3_256::digest(&addr_spec).into();
    let blake_out = Blake2bParams::new().hash_length(28).hash(&sha3_out);
    let root: [u8; 28] = blake_out.as_bytes().try_into().expect("28 bytes");

    // inner = array(3)[bstr(28)(root), attrs_cbor, u8(0)]
    let inner = {
        let mut buf = Vec::new();
        {
            let mut e = minicbor::Encoder::new(&mut buf);
            e.array(3).map_err(|e| anyhow::anyhow!("CBOR: {}", e))?;
            e.bytes(&root).map_err(|e| anyhow::anyhow!("CBOR: {}", e))?;
        } // drop `e` here to release borrow on `buf`
        buf.extend_from_slice(&attrs_cbor);
        let mut e2 = minicbor::Encoder::new(&mut buf);
        e2.u8(0).map_err(|e| anyhow::anyhow!("CBOR: {}", e))?;
        buf
    };

    // wire = array(2)[tag(24, bstr(inner)), crc32]
    let crc = crc32fast::hash(&inner);
    let wire = {
        let mut buf = Vec::new();
        let mut e = minicbor::Encoder::new(&mut buf);
        e.array(2).map_err(|e| anyhow::anyhow!("CBOR: {}", e))?;
        e.tag(minicbor::data::Tag::new(24))
            .map_err(|e| anyhow::anyhow!("CBOR: {}", e))?;
        e.bytes(&inner)
            .map_err(|e| anyhow::anyhow!("CBOR: {}", e))?;
        e.u32(crc).map_err(|e| anyhow::anyhow!("CBOR: {}", e))?;
        buf
    };

    Ok(wire)
}

// ---------------------------------------------------------------------------
// CBOR helpers
// ---------------------------------------------------------------------------

/// Wrap bytes in a CBOR byte string (major type 2).
fn cbor_wrap(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let len = data.len();
    if len < 24 {
        out.push(0x40 | len as u8);
    } else if len < 256 {
        out.push(0x58);
        out.push(len as u8);
    } else {
        out.push(0x59);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    }
    out.extend_from_slice(data);
    out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn unwrap_cbor_bytestring(cbor: &[u8]) -> &[u8] {
        minicbor::Decoder::new(cbor).bytes().unwrap()
    }

    // -----------------------------------------------------------------------
    // Helper: write a synthetic ByronSigningKey envelope to a tempfile.
    // -----------------------------------------------------------------------

    fn write_byron_sk_envelope(key96: &[u8; 96]) -> NamedTempFile {
        let mut f = NamedTempFile::new().unwrap();
        let env = serde_json::json!({
            "type": "ByronSigningKey",
            "description": "Byron Signing Key",
            "cborHex": hex::encode(cbor_wrap(key96))
        });
        write!(f, "{}", serde_json::to_string_pretty(&env).unwrap()).unwrap();
        f
    }

    fn write_byron_legacy_sk_envelope(key128: &[u8; 128]) -> NamedTempFile {
        let mut f = NamedTempFile::new().unwrap();
        let env = serde_json::json!({
            "type": "ByronLegacySigningKey",
            "description": "Byron Legacy Signing Key",
            "cborHex": hex::encode(cbor_wrap(key128))
        });
        write!(f, "{}", serde_json::to_string_pretty(&env).unwrap()).unwrap();
        f
    }

    fn write_byron_genesis_vkey_envelope(vkey64: &[u8; 64]) -> NamedTempFile {
        let mut f = NamedTempFile::new().unwrap();
        let env = serde_json::json!({
            "type": "ByronGenesisVerificationKey",
            "description": "Byron Genesis Verification Key",
            "cborHex": hex::encode(cbor_wrap(vkey64))
        });
        write!(f, "{}", serde_json::to_string_pretty(&env).unwrap()).unwrap();
        f
    }

    // -----------------------------------------------------------------------
    // Unit tests: cbor_wrap / unwrap_cbor_bytestring round-trips
    // -----------------------------------------------------------------------

    #[test]
    fn test_cbor_wrap_tiny() {
        let data = [0xABu8; 10];
        let wrapped = cbor_wrap(&data);
        assert_eq!(wrapped[0], 0x4A); // 0x40 | 10
        let unwrapped = unwrap_cbor_bytestring(&wrapped);
        assert_eq!(unwrapped, data);
    }

    #[test]
    fn test_cbor_wrap_medium() {
        let data = vec![0xCDu8; 96];
        let wrapped = cbor_wrap(&data);
        assert_eq!(wrapped[0], 0x58); // 1-byte length prefix
        assert_eq!(wrapped[1], 96);
        let unwrapped = unwrap_cbor_bytestring(&wrapped);
        assert_eq!(unwrapped, data.as_slice());
    }

    // -----------------------------------------------------------------------
    // read_byron_signing_key: round-trip ByronSigningKey envelope
    // -----------------------------------------------------------------------

    #[test]
    fn test_read_byron_signing_key_96_bytes() {
        // Construct a synthetic 96-byte key where each region has a distinct byte value.
        let mut key96 = [0u8; 96];
        // Clamp the scalar correctly (BIP32-Ed25519 clamping):
        // bit 0,1,2 of byte 0 cleared; bit 7 of byte 31 cleared; bit 6 of byte 31 set.
        key96[0] = 0xF8; // low 3 bits cleared
        key96[31] = 0x40; // bit 7 clear, bit 6 set
        for b in key96[32..64].iter_mut() {
            *b = 0xBB; // nonce half of extended key
        }
        for b in key96[64..96].iter_mut() {
            *b = 0xCC; // chain code
        }

        let f = write_byron_sk_envelope(&key96);
        let key = read_byron_signing_key(f.path(), false).unwrap();

        assert_eq!(key[..64], key96[..64]);
        let secret = key96[..64].try_into().unwrap();
        assert_eq!(key[64..96], extended_scalar_to_pubkey(&secret).unwrap());
        assert_eq!(key[96..], key96[64..]);
    }

    #[test]
    fn test_read_byron_legacy_signing_key_128_bytes() {
        let mut key128 = [0u8; 128];
        // Fill with distinct patterns
        key128[0] = 0xF8;
        key128[31] = 0x40;
        for b in key128[32..64].iter_mut() {
            *b = 0xBB;
        }
        // Bytes 64..96: pubkey (public key in legacy format)
        for b in key128[64..96].iter_mut() {
            *b = 0x11;
        }
        // Bytes 96..128: chain code
        for b in key128[96..128].iter_mut() {
            *b = 0xCC;
        }

        let f = write_byron_legacy_sk_envelope(&key128);
        assert_eq!(read_byron_signing_key(f.path(), false).unwrap(), key128);
    }

    // -----------------------------------------------------------------------
    // convert-byron-key: round-trip through file
    // -----------------------------------------------------------------------

    #[test]
    fn test_convert_byron_key_round_trip() {
        let mut key96 = [0u8; 96];
        key96[0] = 0xF8;
        key96[31] = 0x40;
        for (i, b) in key96[32..].iter_mut().enumerate() {
            *b = (32 + i) as u8;
        }

        let src = write_byron_sk_envelope(&key96);
        let dst = NamedTempFile::new().unwrap();

        cmd_convert_byron_key(src.path(), dst.path()).unwrap();

        // Read back and verify
        let content = std::fs::read_to_string(dst.path()).unwrap();
        let env: serde_json::Value = serde_json::from_str(&content).unwrap();

        assert_eq!(
            env["type"].as_str().unwrap(),
            "PaymentSigningKeyByron_ed25519_bip32"
        );

        let cbor_hex = env["cborHex"].as_str().unwrap();
        let cbor_bytes = hex::decode(cbor_hex).unwrap();
        let raw = unwrap_cbor_bytestring(&cbor_bytes);
        assert_eq!(raw.len(), 128);
        assert_eq!((&raw[..64], &raw[96..]), (&key96[..64], &key96[64..]));
    }

    // -----------------------------------------------------------------------
    // convert-byron-genesis-vkey: extracts first 32 bytes as pubkey
    // -----------------------------------------------------------------------

    #[test]
    fn test_convert_byron_genesis_vkey() {
        let mut vkey64 = [0u8; 64];
        for (i, b) in vkey64.iter_mut().enumerate() {
            *b = i as u8;
        }

        let src = write_byron_genesis_vkey_envelope(&vkey64);
        let dst = NamedTempFile::new().unwrap();

        cmd_convert_byron_genesis_vkey(src.path(), dst.path()).unwrap();

        let content = std::fs::read_to_string(dst.path()).unwrap();
        let env: serde_json::Value = serde_json::from_str(&content).unwrap();

        assert_eq!(
            env["type"].as_str().unwrap(),
            "GenesisVerificationKey_ed25519"
        );

        let cbor_hex = env["cborHex"].as_str().unwrap();
        let cbor_bytes = hex::decode(cbor_hex).unwrap();
        let raw = unwrap_cbor_bytestring(&cbor_bytes);
        // Only the 32-byte pubkey, not the chain code
        assert_eq!(raw.len(), 32);
        assert_eq!(raw, &vkey64[..32]);
    }

    // -----------------------------------------------------------------------
    // migrate-delegate-key-from: normalise legacy format
    // -----------------------------------------------------------------------

    #[test]
    fn test_migrate_delegate_key_from_legacy() {
        let mut key128 = [0u8; 128];
        key128[0] = 0xF8;
        key128[31] = 0x40;
        for b in key128[32..64].iter_mut() {
            *b = 0xBB;
        }
        for b in key128[64..96].iter_mut() {
            *b = 0x11; // pubkey in legacy layout
        }
        for b in key128[96..128].iter_mut() {
            *b = 0xCC; // chain code
        }

        let src = write_byron_legacy_sk_envelope(&key128);
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("k");

        cmd_migrate_delegate_key_from(src.path(), &dst, true).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), cbor_wrap(&key128));
    }

    // -----------------------------------------------------------------------
    // migrate-delegate-key-from: a file that an earlier version migrated
    // -----------------------------------------------------------------------

    #[test]
    fn test_migrate_delegate_key_from_current_format() {
        let mut key96 = [0u8; 96];
        key96[0] = 0xF8;
        key96[31] = 0x40;
        for (i, b) in key96[32..].iter_mut().enumerate() {
            *b = ((32 + i) * 2) as u8;
        }

        let src = write_byron_sk_envelope(&key96);
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("k");

        cmd_migrate_delegate_key_from(src.path(), &dst, false).unwrap();
        let key = read_byron_signing_key(src.path(), false).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), cbor_wrap(&key));
    }

    // -----------------------------------------------------------------------
    // Byron PubKey address construction: structural invariants
    // -----------------------------------------------------------------------

    #[test]
    fn test_byron_pubkey_address_mainnet_base58_non_empty() {
        let pubkey = [0xABu8; 32];
        let chain_code = [0xCDu8; 32];
        let wire = byron_pubkey_address(&pubkey, &chain_code, None).unwrap();
        // Base58 of a valid Byron address is always non-empty and starts with a known prefix.
        let b58 = bs58::encode(&wire).into_string();
        assert!(!b58.is_empty());
        // Wire is array(2) so starts with 0x82.
        assert_eq!(wire[0], 0x82);
    }

    #[test]
    fn test_byron_pubkey_address_testnet_differs_from_mainnet() {
        let pubkey = [0x11u8; 32];
        let chain_code = [0x22u8; 32];

        let wire_main = byron_pubkey_address(&pubkey, &chain_code, None).unwrap();

        let mut magic_cbor = Vec::new();
        minicbor::encode(2u32, &mut magic_cbor).unwrap();
        let wire_test = byron_pubkey_address(&pubkey, &chain_code, Some(&magic_cbor)).unwrap();

        // Testnet address must differ from mainnet due to network tag attribute.
        assert_ne!(wire_main, wire_test);
    }

    // -----------------------------------------------------------------------
    // signing-key-public: pubkey extraction is deterministic
    // -----------------------------------------------------------------------

    #[test]
    fn test_signing_key_public_deterministic() {
        // Use two distinct keys with non-trivial scalar bytes and verify that
        // (a) derived pubkeys are non-zero, (b) distinct scalars → distinct pubkeys.
        //
        // BIP32-Ed25519 clamping rules:
        //   byte  0: bits 0,1,2 cleared  (& 0xF8)
        //   byte 31: bit 7 cleared (& 0x7F), bit 6 set (| 0x40)
        let mut key96_a = [0u8; 96];
        let mut key96_b = [0u8; 96];

        // Fill scalars with non-zero patterns so we get non-trivial EC points.
        for (i, b) in key96_a[..32].iter_mut().enumerate() {
            *b = (0xAA + i as u8).wrapping_mul(3);
        }
        key96_a[0] &= 0xF8;
        key96_a[31] = (key96_a[31] & 0x7F) | 0x40;

        for (i, b) in key96_b[..32].iter_mut().enumerate() {
            *b = (0xBB + i as u8).wrapping_mul(5);
        }
        key96_b[0] &= 0xF8;
        key96_b[31] = (key96_b[31] & 0x7F) | 0x40;

        // Give each key a distinct chain code too.
        for b in key96_a[64..96].iter_mut() {
            *b = 0xAA;
        }
        for b in key96_b[64..96].iter_mut() {
            *b = 0xBB;
        }

        let fa = write_byron_sk_envelope(&key96_a);
        let fb = write_byron_sk_envelope(&key96_b);

        let key_a = read_byron_signing_key(fa.path(), false).unwrap();
        let key_b = read_byron_signing_key(fb.path(), false).unwrap();
        let (pk_a, cc_a) = key_a[64..].split_at(32);
        let (pk_b, cc_b) = key_b[64..].split_at(32);

        // Keys must produce non-trivial pubkeys (not all-zero).
        assert_ne!(pk_a, [0u8; 32], "pk_a must be non-zero");
        assert_ne!(pk_b, [0u8; 32], "pk_b must be non-zero");
        // Distinct scalars → distinct public keys.
        assert_ne!(pk_a, pk_b);
        // Chain codes are independent of pubkey derivation.
        assert_ne!(cc_a, cc_b);
    }
}
