//! Reading keys: from a file, a text envelope or for some options the key as text, or from a bech32
//! or hex string.
//!
//! A key's bytes do not tell what the key is for. The envelope's `type` and the bech32 prefix do,
//! and cardano-cli refuses a key of another kind: an address made from a KES key can receive funds
//! that nobody can spend. So every command names the kinds that it takes, here, and there is one
//! function that reads the file.
//!
//! The lists are those of cardano-cli 11.7.0.0; `tests/key_types.rs` compares them for every
//! command and every type.

use anyhow::{bail, Context, Result};
use dugite_crypto::keys::{PaymentSigningKey, TextEnvelope};
use dugite_primitives::hash::{blake2b_224, blake2b_256, Hash28};
use std::path::Path;

/// The keys that one option takes.
#[derive(Debug)]
pub(crate) struct KeyKind {
    /// Accepted envelope types.
    pub types: &'static [&'static str],
    /// Accepted bech32 prefixes in a `STRING` option.
    prefixes: &'static [&'static str],
    /// What a file may hold instead of an envelope.
    text: FileText,
}

/// The kinds of key that a file may hold as text, the key alone: in bech32 with one of `prefixes`,
/// and with `hex` also in hex, as a key of the first prefix. cardano-cli takes that for some options
/// and not for others.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FileText {
    prefixes: &'static [&'static str],
    hex: bool,
}

const ENVELOPE_ONLY: FileText = FileText {
    prefixes: &[],
    hex: false,
};

/// By bech32 prefix, the envelope type of the same key and its length.
const TEXT_KEYS: &[(&str, &str, usize)] = &[
    ("addr_vk", ADDRESS_VKEY, 32),
    ("addr_xvk", ADDRESS_XVKEY, 64),
    ("stake_vk", STAKE_VKEY, 32),
    ("stake_xvk", STAKE_XVKEY, 64),
    ("pool_vk", POOL_VKEY, 32),
    ("pool_xvk", POOL_XVKEY, 64),
    ("drep_vk", DREP_VKEY, 32),
    ("drep_xvk", DREP_XVKEY, 64),
    ("cc_cold_vk", CC_COLD_VKEY, 32),
    ("cc_cold_xvk", CC_COLD_XVKEY, 64),
    ("cc_hot_vk", CC_HOT_VKEY, 32),
    ("cc_hot_xvk", CC_HOT_XVKEY, 64),
    ("vrf_vk", VRF_VKEY, 32),
    ("kes_vk", KES_VKEY, 32),
    ("addr_sk", "PaymentSigningKeyShelley_ed25519", 32),
    ("stake_sk", "StakeSigningKeyShelley_ed25519", 32),
    ("pool_sk", "StakePoolSigningKey_ed25519", 32),
    ("vrf_sk", VRF_SKEY, 64),
    ("kes_sk", KES_SKEY, 608),
    ("bls_sk", BLS_SKEY, 32),
];

const ADDRESS_VKEY: &str = "PaymentVerificationKeyShelley_ed25519";
const ADDRESS_XVKEY: &str = "PaymentExtendedVerificationKeyShelley_ed25519_bip32";
const BYRON_VKEY: &str = "PaymentVerificationKeyByron_ed25519_bip32";
const STAKE_VKEY: &str = "StakeVerificationKeyShelley_ed25519";
const STAKE_XVKEY: &str = "StakeExtendedVerificationKeyShelley_ed25519_bip32";
const POOL_VKEY: &str = "StakePoolVerificationKey_ed25519";
const POOL_XVKEY: &str = "StakePoolExtendedVerificationKey_ed25519_bip32";
const DREP_VKEY: &str = "DRepVerificationKey_ed25519";
const DREP_XVKEY: &str = "DRepExtendedVerificationKey_ed25519_bip32";
const CC_COLD_VKEY: &str = "ConstitutionalCommitteeColdVerificationKey_ed25519";
const CC_COLD_XVKEY: &str = "ConstitutionalCommitteeColdExtendedVerificationKey_ed25519_bip32";
const CC_HOT_VKEY: &str = "ConstitutionalCommitteeHotVerificationKey_ed25519";
const CC_HOT_XVKEY: &str = "ConstitutionalCommitteeHotExtendedVerificationKey_ed25519_bip32";
const GENESIS_VKEY: &str = "GenesisVerificationKey_ed25519";
const GENESIS_XVKEY: &str = "GenesisExtendedVerificationKey_ed25519_bip32";
const GENESIS_DELEGATE_VKEY: &str = "GenesisDelegateVerificationKey_ed25519";
const GENESIS_UTXO_VKEY: &str = "GenesisUTxOVerificationKey_ed25519";
const VRF_VKEY: &str = "VrfVerificationKey_PraosVRF";
const VRF_SKEY: &str = "VrfSigningKey_PraosVRF";
const KES_VKEY: &str = "KesVerificationKey_ed25519_kes_2^6";
const KES_SKEY: &str = "KesSigningKey_ed25519_kes_2^6";
/// cardano-cli 12.0's type for a BLS signing key. That of 11.7 was misspelt, and 12.0 refuses it.
const BLS_SKEY: &str = "BlsSigningKey_bls12-381-BLS-Signature-Minimal-Signature-Size";
/// `byron.rs` writes and reads this type; cardano-cli has no envelope for the key.
const BYRON_GENESIS_VKEY: &str = "ByronGenesisVerificationKey";

/// A VRF signing key as cardano-cli's file has it: the seed, then the public key.
pub(crate) fn vrf_signing_key(seed: &[u8], public_key: &[u8]) -> Vec<u8> {
    [seed, public_key].concat()
}

/// `address build --payment-verification-key*`. cardano-cli also takes a Byron key, for which it
/// makes a Byron address. dugite-cli would make a Shelley one, so the key is refused.
pub(crate) const PAYMENT: KeyKind = KeyKind {
    types: &[ADDRESS_VKEY, ADDRESS_XVKEY, GENESIS_UTXO_VKEY],
    prefixes: &["addr_vk", "addr_xvk"],
    text: FileText {
        prefixes: &["addr_vk", "addr_xvk"],
        hex: false,
    },
};
/// `--guard-verification-key-file` of a sub-transaction
pub(crate) const GUARD: KeyKind = KeyKind {
    types: &[ADDRESS_VKEY],
    prefixes: &["addr_vk"],
    text: ENVELOPE_ONLY,
};
/// `address key-hash`: any key whose hash is 28 bytes, but for the genesis (delegate) keys. The
/// hash of a Byron key is another one, with its chain code, and is not supported. As bech32 text,
/// and only so, cardano-cli also takes a VRF and a KES key, whose hash is 32 bytes.
pub(crate) const HASHABLE: KeyKind = KeyKind {
    types: &[
        ADDRESS_VKEY,
        ADDRESS_XVKEY,
        GENESIS_UTXO_VKEY,
        GENESIS_XVKEY,
        STAKE_VKEY,
        STAKE_XVKEY,
        POOL_VKEY,
        POOL_XVKEY,
        DREP_VKEY,
        DREP_XVKEY,
        CC_COLD_VKEY,
        CC_COLD_XVKEY,
        CC_HOT_VKEY,
        CC_HOT_XVKEY,
    ],
    prefixes: &[],
    text: FileText {
        prefixes: &[
            "addr_vk",
            "addr_xvk",
            "stake_vk",
            "stake_xvk",
            "pool_vk",
            "pool_xvk",
            "drep_vk",
            "drep_xvk",
            "cc_cold_vk",
            "cc_cold_xvk",
            "cc_hot_vk",
            "cc_hot_xvk",
            "vrf_vk",
            "kes_vk",
        ],
        hex: false,
    },
};
pub(crate) const STAKE: KeyKind = KeyKind {
    types: &[STAKE_VKEY],
    prefixes: &["stake_vk"],
    text: FileText {
        prefixes: &["stake_vk"],
        hex: true,
    },
};
pub(crate) const POOL: KeyKind = KeyKind {
    types: &[POOL_VKEY, POOL_XVKEY],
    prefixes: &["pool_vk"],
    text: ENVELOPE_ONLY,
};
/// `--stake-pool-verification-extended-key`, a string only
pub(crate) const POOL_EXTENDED: KeyKind = KeyKind {
    types: &[],
    prefixes: &["pool_xvk"],
    text: ENVELOPE_ONLY,
};
/// `query ... --spo-verification-key*`: a `VerificationKeyOrFile StakePoolKey`
pub(crate) const SPO: KeyKind = KeyKind {
    types: &[POOL_VKEY],
    prefixes: &["pool_vk"],
    text: ENVELOPE_ONLY,
};
pub(crate) const DREP: KeyKind = KeyKind {
    types: &[DREP_VKEY],
    prefixes: &["drep_vk"],
    text: ENVELOPE_ONLY,
};
pub(crate) const CC_COLD: KeyKind = KeyKind {
    types: &[CC_COLD_VKEY],
    prefixes: &["cc_cold_vk"],
    text: ENVELOPE_ONLY,
};
pub(crate) const CC_HOT: KeyKind = KeyKind {
    types: &[CC_HOT_VKEY],
    prefixes: &["cc_hot_vk"],
    text: ENVELOPE_ONLY,
};
/// `governance committee key-hash`
pub(crate) const COMMITTEE: KeyKind = KeyKind {
    types: &[CC_COLD_VKEY, CC_COLD_XVKEY, CC_HOT_VKEY, CC_HOT_XVKEY],
    prefixes: &["cc_cold_vk", "cc_cold_xvk", "cc_hot_vk", "cc_hot_xvk"],
    text: ENVELOPE_ONLY,
};
/// `cip-format cip-129 ...`
pub(crate) const CIP129_DREP: KeyKind = KeyKind {
    types: &[DREP_VKEY, DREP_XVKEY],
    prefixes: &["drep_vk", "drep_xvk"],
    text: ENVELOPE_ONLY,
};
pub(crate) const CIP129_CC_COLD: KeyKind = KeyKind {
    types: &[CC_COLD_VKEY, CC_COLD_XVKEY],
    prefixes: &["cc_cold_vk", "cc_cold_xvk"],
    text: ENVELOPE_ONLY,
};
pub(crate) const CIP129_CC_HOT: KeyKind = KeyKind {
    types: &[CC_HOT_VKEY, CC_HOT_XVKEY],
    prefixes: &["cc_hot_vk", "cc_hot_xvk"],
    text: ENVELOPE_ONLY,
};
pub(crate) const VRF: KeyKind = KeyKind {
    types: &[VRF_VKEY],
    prefixes: &["vrf_vk"],
    text: FileText {
        prefixes: &["vrf_vk"],
        hex: true,
    },
};
pub(crate) const KES: KeyKind = KeyKind {
    types: &[KES_VKEY],
    prefixes: &["kes_vk"],
    text: FileText {
        prefixes: &["kes_vk"],
        hex: true,
    },
};
/// `node new-counter`
pub(crate) const BLOCK_ISSUER: KeyKind = KeyKind {
    types: &[POOL_VKEY, POOL_XVKEY, GENESIS_DELEGATE_VKEY],
    prefixes: &["pool_vk"],
    text: ENVELOPE_ONLY,
};
/// `genesis key-hash`
pub(crate) const GENESIS_HASHABLE: KeyKind = KeyKind {
    types: &[GENESIS_VKEY, GENESIS_DELEGATE_VKEY, GENESIS_UTXO_VKEY],
    prefixes: &[],
    text: ENVELOPE_ONLY,
};
pub(crate) const GENESIS: KeyKind = KeyKind {
    types: &[GENESIS_VKEY],
    prefixes: &[],
    text: ENVELOPE_ONLY,
};
pub(crate) const GENESIS_DELEGATE: KeyKind = KeyKind {
    types: &[GENESIS_DELEGATE_VKEY],
    prefixes: &[],
    text: ENVELOPE_ONLY,
};
pub(crate) const GENESIS_UTXO: KeyKind = KeyKind {
    types: &[GENESIS_UTXO_VKEY],
    prefixes: &[],
    text: ENVELOPE_ONLY,
};
/// `key verification-key-hash`, a command that cardano-cli does not have
pub(crate) const ANY_ED25519: KeyKind = KeyKind {
    types: &[
        ADDRESS_VKEY,
        STAKE_VKEY,
        POOL_VKEY,
        GENESIS_VKEY,
        GENESIS_DELEGATE_VKEY,
        GENESIS_UTXO_VKEY,
        DREP_VKEY,
        CC_COLD_VKEY,
        CC_HOT_VKEY,
    ],
    prefixes: &[],
    text: ENVELOPE_ONLY,
};
/// `key non-extended-key`
pub(crate) const EXTENDED: KeyKind = KeyKind {
    types: &[
        ADDRESS_XVKEY,
        STAKE_XVKEY,
        POOL_XVKEY,
        GENESIS_XVKEY,
        DREP_XVKEY,
        CC_COLD_XVKEY,
        CC_HOT_XVKEY,
    ],
    prefixes: &[],
    text: FileText {
        prefixes: &[
            "addr_xvk",
            "stake_xvk",
            "pool_xvk",
            "drep_xvk",
            "cc_cold_xvk",
            "cc_hot_xvk",
        ],
        hex: false,
    },
};

/// `issue-op-cert --cold-signing-key-file`. cardano-cli also takes the extended keys of both.
pub(crate) const COLD_SIGNING_TYPES: &[&str] = &[
    "StakePoolSigningKey_ed25519",
    "GenesisDelegateSigningKey_ed25519",
];
/// `transaction sign`, `transaction witness` and `key verification-key`. cardano-cli also takes
/// the extended and the Byron keys, which dugite-cli cannot sign with.
pub(crate) const SIGNING_TYPES: &[&str] = &[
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
/// `key verification-key`, besides [`SIGNING_TYPES`]
pub(crate) const NODE_SIGNING_TYPES: &[&str] = &[VRF_SKEY, KES_SKEY, BLS_SKEY];
/// The keys that `transaction sign` and `transaction witness` also take as text. cardano-cli takes
/// the extended ones too.
pub(crate) const SIGNING_TEXT: FileText = FileText {
    prefixes: &["addr_sk", "stake_sk", "pool_sk"],
    hex: false,
};
/// The same for `key verification-key`
pub(crate) const VERIFICATION_KEY_TEXT: FileText = FileText {
    prefixes: &[
        "addr_sk", "stake_sk", "pool_sk", "vrf_sk", "kes_sk", "bls_sk",
    ],
    hex: false,
};
/// The same for `issue-op-cert --cold-signing-key-file`
pub(crate) const COLD_SIGNING_TEXT: FileText = FileText {
    prefixes: &["pool_sk"],
    hex: false,
};
pub(crate) const VRF_SIGNING_TYPES: &[&str] = &[VRF_SKEY];
pub(crate) const BLS_SIGNING_TYPES: &[&str] = &[BLS_SKEY];
pub(crate) const BLS_VERIFICATION_TYPE: &str =
    "BlsVerificationKey_bls12-381-BLS-Signature-Minimal-Signature-Size";
/// cardano-cli's description of that key.
pub(crate) const BLS_VERIFICATION_DESCRIPTION: &str = "BLS12-381 verification key";

/// Text envelopes that the `byron key` and `key convert-byron-key` commands take besides the
/// binary files (`byron.rs`). `cardano-cli key convert-byron-key` writes the first type, earlier
/// versions of dugite-cli the others. cardano-cli takes no envelope there.
pub(crate) const BYRON_SIGNING_TYPES: &[&str] = &[
    "PaymentSigningKeyByron_ed25519_bip32",
    "ByronSigningKey",
    "ByronLegacySigningKey",
    "ByronSigningKeyLegacy",
];
pub(crate) const BYRON_VERIFICATION_TYPES: &[&str] = &[BYRON_VKEY, BYRON_GENESIS_VKEY];
pub(crate) const BYRON_GENESIS_TYPES: &[&str] = &[BYRON_GENESIS_VKEY];

/// The one place where a key file is read: its type and the key. The file is an envelope with one of
/// the types in `accepted`, or a text that `text` allows.
///
/// The payload of an envelope is one CBOR byte string of the length that the type has, and nothing
/// after it.
///
/// No error repeats anything of the file but the envelope's `type`: it may be a signing key.
pub(crate) fn read_key_or_text(
    path: &Path,
    accepted: &[&str],
    text: FileText,
) -> Result<(String, Vec<u8>)> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read the key file {}", path.display()))?;
    // An envelope is a JSON object. The rest gets the error for an envelope where no text is taken.
    let key = if text.prefixes.is_empty() || content.trim_start().starts_with('{') {
        parse_key(&content, accepted)
    } else {
        text.parse(&content)
            .context("the file has no key as text that this option takes")
    };
    key.with_context(|| path.display().to_string())
}

/// A key file that must be an envelope.
pub(crate) fn read_key(path: &Path, accepted: &[&str]) -> Result<(String, Vec<u8>)> {
    read_key_or_text(path, accepted, ENVELOPE_ONLY)
}

impl FileText {
    /// The envelope type of the key in `text`, and the key.
    ///
    /// The text is the key and nothing else, not even a line end, as in cardano-cli.
    fn parse(&self, text: &str) -> Result<(String, Vec<u8>)> {
        if text.trim() != text {
            bail!("a key file with a key as text has no space and no line end around the key");
        }
        let (prefix, key) = match hex::decode(text) {
            Ok(_) if !self.hex => bail!(
                "a key in hex does not tell its kind, give it in bech32 with the prefix {}",
                self.prefixes.join(" or ")
            ),
            Ok(key) => (self.prefixes[0].to_owned(), key),
            Err(_) => {
                bech32_strict(text).context("neither a text envelope nor a key in bech32 or hex")?
            }
        };
        let known = TEXT_KEYS.iter().find(|(known, _, _)| *known == prefix);
        let Some((_, kind, length)) = known.filter(|_| self.prefixes.contains(&prefix.as_str()))
        else {
            bail!(
                "a key with the bech32 prefix {prefix}, expected {}",
                self.prefixes.join(" or ")
            );
        };
        if key.len() != *length {
            bail!(
                "a {prefix} key has {length} bytes, this one has {}",
                key.len()
            );
        }
        Ok(((*kind).to_owned(), key))
    }
}

pub(crate) fn parse_key(text: &str, accepted: &[&str]) -> Result<(String, Vec<u8>)> {
    let envelope = TextEnvelope::from_json(text)
        .map_err(|problem| anyhow::anyhow!("not a key envelope: {problem}"))?;
    let kind = envelope.type_;
    if !accepted.contains(&kind.as_str()) {
        let note = match kind.as_str() {
            "PaymentExtendedSigningKeyShelley_ed25519_bip32" if accepted == BYRON_SIGNING_TYPES => {
                " (if dugite-cli 2.8 or earlier converted this key from a Byron key, convert the \
                 Byron key again, or change the type in this file to ByronSigningKey)"
            }
            GENESIS_UTXO_VKEY if accepted == GENESIS.types => {
                " (if dugite-cli 2.8 or earlier converted this key from a Byron genesis key, \
                 convert the Byron key again with `key convert-byron-genesis-vkey`)"
            }
            _ if kind.contains("SigningKey") && kind.ends_with("_bip32") => {
                " (dugite-cli cannot sign with an extended key)"
            }
            _ => "",
        };
        bail!(
            "TextEnvelope type error: expected {}, found {kind}{note}",
            accepted.join(" or ")
        );
    }
    let cbor =
        hex::decode(&envelope.cbor_hex).map_err(|_| anyhow::anyhow!("cborHex is not hex"))?;
    let mut decoder = minicbor::Decoder::new(&cbor);
    let key = decoder.bytes().context("cborHex is not a byte string")?;
    if decoder.position() != cbor.len() {
        bail!("cborHex goes on after the key");
    }
    let lengths = key_lengths(&kind);
    if !lengths.contains(&key.len()) {
        bail!("a {kind} has {lengths:?} bytes, this one has {}", key.len());
    }
    Ok((kind, key.to_vec()))
}

/// A text envelope, byte for byte as cardano-cli 11.7 writes it.
pub(crate) fn envelope_text(kind: &str, description: &str, cbor: &[u8]) -> String {
    let cbor_hex = hex::encode(cbor);
    format!(
        "{{\n    \"type\": \"{kind}\",\n    \"description\": \"{description}\",\n    \
         \"cborHex\": \"{cbor_hex}\"\n}}\n"
    )
}

fn key_lengths(kind: &str) -> &'static [usize] {
    match kind {
        // The seed and the public key. dugite-cli 2.8 and earlier wrote the seed alone.
        VRF_SKEY => &[32, 64],
        // dugite-cli 2.8 and earlier wrote the period, always 0, after the key.
        KES_SKEY => &[608, 612],
        "ByronSigningKey" => &[96],
        "ByronLegacySigningKey" | "ByronSigningKeyLegacy" => &[128],
        BYRON_GENESIS_VKEY => &[64],
        _ if kind.contains("SigningKey") && kind.ends_with("_bip32") => &[128],
        _ if kind.ends_with("_bip32") => &[64],
        _ => &[32],
    }
}

/// A standard Ed25519 signing key, and the type of its file.
pub(crate) fn read_signing_key(
    path: &Path,
    accepted: &[&str],
    text: FileText,
) -> Result<(String, PaymentSigningKey)> {
    let (kind, key) = read_key_or_text(path, accepted, text)?;
    Ok((kind, PaymentSigningKey::from_bytes(&key)?))
}

/// The hash of the public key that belongs to the signing key in a `--required-signer` file.
/// cardano-cli 11.7 takes these five types, and no key as text.
pub(crate) fn read_required_signer(path: &Path) -> Result<Hash28> {
    const TYPES: &[&str] = &[
        "PaymentSigningKeyShelley_ed25519",
        "PaymentExtendedSigningKeyShelley_ed25519_bip32",
        "StakePoolSigningKey_ed25519",
        "StakePoolExtendedSigningKey_ed25519_bip32",
        "GenesisDelegateSigningKey_ed25519",
    ];
    let (_, key) = read_key(path, TYPES)?;
    if key.len() == 32 {
        let key = PaymentSigningKey::from_bytes(&key)?.verification_key();
        return Ok(blake2b_224(&key.to_bytes()));
    }
    // An extended one has 64 bytes that sign, the public key and a chain code.
    let public = key.get(64..96).context("the extended key is too short")?;
    Ok(blake2b_224(public))
}

impl KeyKind {
    /// The public key and the type of its file. An extended key is the public key and a 32-byte
    /// chain code; only the public key counts, for its hash too.
    pub fn read_typed(&self, path: &Path) -> Result<(String, [u8; 32])> {
        let (kind, key) = read_key_or_text(path, self.types, self.text)?;
        Ok((kind, key[..32].try_into()?))
    }

    pub fn read(&self, path: &Path) -> Result<[u8; 32]> {
        Ok(self.read_typed(path)?.1)
    }

    pub fn read_hash(&self, path: &Path) -> Result<Hash28> {
        Ok(blake2b_224(&self.read(path)?))
    }

    /// The hash in hex, of the length that it has for the key's type.
    pub fn read_hash_hex(&self, path: &Path) -> Result<String> {
        let (kind, key) = self.read_typed(path)?;
        Ok(match kind.as_str() {
            VRF_VKEY | KES_VKEY => blake2b_256(&key).to_hex(),
            _ => blake2b_224(&key).to_hex(),
        })
    }

    /// The public key in a `STRING` option: bech32 with one of the kind's prefixes, or hex. Hex
    /// says nothing of the kind of key, so it is refused where the option takes several.
    pub fn parse(&self, text: &str) -> Result<[u8; 32]> {
        let (prefix, bytes) = match (hex::decode(text), self.prefixes) {
            (Ok(bytes), [prefix]) => ((*prefix).to_owned(), bytes),
            (Ok(_), prefixes) => bail!(
                "a key in hex does not tell its kind, give it in bech32 with the prefix {}",
                prefixes.join(" or ")
            ),
            (Err(_), prefixes) => {
                let (prefix, bytes) =
                    bech32_strict(text).context("a key that is neither hex nor bech32")?;
                if !prefixes.contains(&prefix.as_str()) {
                    bail!(
                        "a key with the bech32 prefix {prefix}, expected {}",
                        prefixes.join(" or ")
                    );
                }
                (prefix, bytes)
            }
        };
        let expected = if prefix.ends_with("_xvk") { 64 } else { 32 };
        if bytes.len() != expected {
            bail!(
                "a {prefix} key has {expected} bytes, this one has {}",
                bytes.len()
            );
        }
        Ok(bytes[..32].try_into()?)
    }

    pub fn parse_hash(&self, text: &str) -> Result<Hash28> {
        Ok(blake2b_224(&self.parse(text)?))
    }
}

/// Decode BIP-173 bech32 (not bech32m), as the Haskell `bech32` library
/// cardano-api uses does. Returns the lower-cased HRP and the data.
///
/// The data must re-encode to the same string: that refuses non-zero
/// padding bits and surplus padding, which cardano-cli 11.7.0.0 refuses
/// with `invalid address` (golden `badaddr/nonzero-padding`) but the
/// `bech32` crate's byte iterator silently drops.
pub(crate) fn bech32_strict(s: &str) -> Option<(String, Vec<u8>)> {
    let c = bech32::primitives::decode::CheckedHrpstring::new::<bech32::Bech32>(s).ok()?;
    let bytes: Vec<u8> = c.byte_iter().collect();
    let again = bech32::encode::<bech32::Bech32>(c.hrp(), &bytes).ok()?;
    if again != s.to_ascii_lowercase() {
        return None;
    }
    Some((c.hrp().as_str().to_ascii_lowercase(), bytes))
}

/// A key or script hash in a `STRING` option: 28 bytes in hex, or in bech32 with `prefix` where
/// cardano-cli takes that.
pub(crate) fn parse_hash28(text: &str, prefix: Option<&str>, option: &str) -> Result<Vec<u8>> {
    let bytes = match (hex::decode(text), prefix) {
        (Ok(bytes), _) => bytes,
        (Err(e), None) => bail!("{option} takes a hash in hex: {e}"),
        (Err(_), Some(expected)) => {
            let (found, bytes) =
                bech32_strict(text).with_context(|| format!("{option}: neither hex nor bech32"))?;
            if found != expected {
                bail!("{option}: the bech32 prefix is {found}, expected {expected}");
            }
            bytes
        }
    };
    exact_length(bytes, 28, option)
}

/// A hash of 32 bytes in hex: of an anchor, or a transaction id.
pub(crate) fn parse_hash32(text: &str, option: &str) -> Result<Vec<u8>> {
    let bytes = hex::decode(text).with_context(|| format!("{option} takes a hash in hex"))?;
    exact_length(bytes, 32, option)
}

fn exact_length(bytes: Vec<u8>, length: usize, option: &str) -> Result<Vec<u8>> {
    if bytes.len() != length {
        bail!("{option} must be {length} bytes, got {}", bytes.len());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bech32(prefix: &str, bytes: &[u8]) -> String {
        bech32::encode::<bech32::Bech32>(bech32::Hrp::parse(prefix).unwrap(), bytes).unwrap()
    }

    fn envelope(kind: &str, cbor_hex: &str) -> String {
        serde_json::json!({"type": kind, "description": "", "cborHex": cbor_hex}).to_string()
    }

    #[test]
    fn only_the_named_types_are_read() {
        let good = envelope(STAKE_VKEY, &format!("5820{}", "42".repeat(32)));
        let (kind, key) = parse_key(&good, STAKE.types).unwrap();
        assert_eq!((kind.as_str(), key), (STAKE_VKEY, vec![0x42; 32]));
        for kinds in [PAYMENT.types, POOL.types, DREP.types, SIGNING_TYPES] {
            assert!(parse_key(&good, kinds).is_err(), "{kinds:?}");
        }
    }

    /// Each as cardano-cli 11.7 answers it for `stake-address key-hash`.
    #[test]
    fn a_key_is_one_byte_string_in_a_whole_envelope() {
        let key = "42".repeat(32);
        let read = |cbor_hex: &str| parse_key(&envelope(STAKE_VKEY, cbor_hex), STAKE.types);
        for good in [
            format!("5820{key}"),
            format!("590020{key}"),
            format!("5820{key}").to_uppercase(),
        ] {
            assert_eq!(read(&good).unwrap().1, [0x42; 32], "{good}");
        }
        for bad in [
            key.clone(),
            format!("5820{key}00"),
            format!("5f5820{key}ff"),
            format!("581f{}", &key[2..]),
            format!("5821{key}00"),
            format!(" 5820{key}"),
            String::new(),
        ] {
            assert!(read(&bad).is_err(), "{bad}");
        }
        for bad in [
            String::new(),
            "{}".to_owned(),
            format!(r#"{{"description":"","cborHex":"5820{key}"}}"#),
            format!(r#"{{"type":"{STAKE_VKEY}","cborHex":"5820{key}"}}"#),
            format!(r#"{{"type":"{STAKE_VKEY}","description":""}}"#),
        ] {
            assert!(parse_key(&bad, STAKE.types).is_err(), "{bad}");
        }
    }

    /// The chain code is not part of the key, so not of its hash either.
    #[test]
    fn an_extended_key_is_its_first_half() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("k");
        let cbor_hex = format!("5840{}{}", "aa".repeat(32), "bb".repeat(32));
        std::fs::write(&path, envelope(POOL_XVKEY, &cbor_hex)).unwrap();
        assert_eq!(POOL.read(&path).unwrap(), [0xaa; 32]);
        assert_eq!(POOL.read_hash(&path).unwrap(), blake2b_224(&[0xaa; 32]));
        // 64 bytes under a standard key's type, and 32 under an extended key's
        std::fs::write(&path, envelope(POOL_VKEY, &cbor_hex)).unwrap();
        assert!(POOL.read(&path).is_err());
        let half = format!("5820{}", "aa".repeat(32));
        std::fs::write(&path, envelope(POOL_XVKEY, &half)).unwrap();
        assert!(POOL.read(&path).is_err());
    }

    #[test]
    fn a_key_string_names_its_kind_by_its_prefix() {
        let key = [0x42; 32];
        for kind in [STAKE, POOL, DREP, VRF, CC_COLD, CC_HOT] {
            assert_eq!(kind.parse(&bech32(kind.prefixes[0], &key)).unwrap(), key);
            assert_eq!(kind.parse(&hex::encode(key)).unwrap(), key);
            for prefix in ["addr_vk", "kes_vk", "stake_sk", "pool"] {
                assert!(kind.parse(&bech32(prefix, &key)).is_err(), "{prefix}");
            }
            assert!(kind.parse(&bech32(kind.prefixes[0], &key[1..])).is_err());
            for length in [0, 1, 31, 33, 64] {
                assert!(kind.parse(&"42".repeat(length)).is_err(), "{length}");
            }
        }
        let extended = [[0x42; 32], [0x43; 32]].concat();
        assert_eq!(
            POOL_EXTENDED.parse(&bech32("pool_xvk", &extended)).unwrap(),
            key
        );
        assert_eq!(POOL_EXTENDED.parse(&hex::encode(&extended)).unwrap(), key);
        assert!(POOL_EXTENDED.parse(&hex::encode(key)).is_err());
        assert!(POOL_EXTENDED.parse(&bech32("pool_vk", &key)).is_err());
        // Several kinds, so only the prefix can tell which one it is
        assert_eq!(PAYMENT.parse(&bech32("addr_xvk", &extended)).unwrap(), key);
        assert_eq!(PAYMENT.parse(&bech32("addr_vk", &key)).unwrap(), key);
        assert!(PAYMENT.parse(&hex::encode(key)).is_err());
    }

    #[test]
    fn a_hash_string_names_its_kind_by_its_prefix() {
        let hash = [0x11; 28];
        let parse = |text: &str| parse_hash28(text, Some("drep"), "--drep-key-hash");
        assert_eq!(parse(&hex::encode(hash)).unwrap(), hash);
        assert_eq!(parse(&bech32("drep", &hash)).unwrap(), hash);
        assert!(parse(&bech32("pool", &hash)).is_err());
        assert!(parse(&bech32("drep", &[0x22; 29])).is_err());
        assert!(parse(&"11".repeat(27)).is_err());
        assert!(parse("").is_err());
        assert!(parse_hash28(&bech32("drep", &hash), None, "--drep-script-hash").is_err());
        assert_eq!(parse_hash28(&hex::encode(hash), None, "").unwrap(), hash);
    }
}
