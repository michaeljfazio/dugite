use dugite_primitives::hash::{blake2b_224, Hash28};
use ed25519_dalek::{SigningKey, VerifyingKey};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Error, Debug)]
pub enum KeyError {
    #[error("Invalid key length: expected {expected}, got {got}")]
    InvalidLength { expected: usize, got: usize },
    #[error("Invalid key bytes")]
    InvalidBytes,
    #[error("Signature verification failed")]
    VerificationFailed,
    #[error("Ed25519 error: {0}")]
    Ed25519(#[from] ed25519_dalek::SignatureError),
}

/// Ed25519 signing (private) key
#[derive(Clone)]
pub struct PaymentSigningKey {
    inner: SigningKey,
}

/// Ed25519 verification (public) key
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaymentVerificationKey {
    inner: VerifyingKey,
}

impl PaymentSigningKey {
    pub fn generate() -> Self {
        let mut seed = [0u8; 32];
        rand::rng().fill_bytes(&mut seed);
        PaymentSigningKey {
            inner: SigningKey::from_bytes(&seed),
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, KeyError> {
        if bytes.len() != 32 {
            return Err(KeyError::InvalidLength {
                expected: 32,
                got: bytes.len(),
            });
        }
        let mut key_bytes = [0u8; 32];
        key_bytes.copy_from_slice(bytes);
        Ok(PaymentSigningKey {
            inner: SigningKey::from_bytes(&key_bytes),
        })
    }

    /// Create a signing key from 32 bytes (seed) or 64 bytes (seed + public key).
    ///
    /// For 32 bytes: used directly as an ed25519-dalek seed (SHA-512 hashed
    /// internally to derive the scalar).
    ///
    /// For 64 bytes: the first 32 bytes are used as the seed; bytes 32-63 are
    /// the public key which is derived automatically and ignored.
    ///
    /// **Important:** This function handles standard Ed25519 seed-based keys.
    /// It does NOT support Cardano Ed25519-BIP32 extended keys where the first
    /// 32 bytes are a pre-clamped private scalar (not a seed).  For BIP32
    /// extended signing keys (e.g., from `cardano-cli` `PaymentExtendedSigningKeyShelley_ed25519_bip32`),
    /// the scalar must be used directly without SHA-512 hashing, which requires
    /// the `ed25519-bip32` crate or equivalent low-level scalar construction.
    pub fn from_extended_bytes(bytes: &[u8]) -> Result<Self, KeyError> {
        match bytes.len() {
            32 | 64 => Self::from_bytes(&bytes[..32]),
            other => Err(KeyError::InvalidLength {
                expected: 32,
                got: other,
            }),
        }
    }

    pub fn to_bytes(&self) -> [u8; 32] {
        self.inner.to_bytes()
    }

    pub fn verification_key(&self) -> PaymentVerificationKey {
        PaymentVerificationKey {
            inner: self.inner.verifying_key(),
        }
    }

    pub fn sign(&self, message: &[u8]) -> Vec<u8> {
        use ed25519_dalek::Signer;
        self.inner.sign(message).to_bytes().to_vec()
    }
}

impl PaymentVerificationKey {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, KeyError> {
        if bytes.len() != 32 {
            return Err(KeyError::InvalidLength {
                expected: 32,
                got: bytes.len(),
            });
        }
        // Safety: bytes.len() == 32 is verified above, so try_into cannot fail
        let vk = VerifyingKey::from_bytes(bytes.try_into().expect("32-byte slice"))?;
        Ok(PaymentVerificationKey { inner: vk })
    }

    pub fn to_bytes(&self) -> [u8; 32] {
        self.inner.to_bytes()
    }

    /// Hash to get the verification key hash (credential)
    pub fn hash(&self) -> Hash28 {
        blake2b_224(&self.to_bytes())
    }

    /// Verify an Ed25519 signature the way cardano-node does.
    ///
    /// Uses `verify_strict`, NOT the permissive `Verifier::verify`. cardano-base
    /// implements Ed25519 DSIGN over libsodium's `crypto_sign_verify_detached`,
    /// which rejects a small-order or non-canonical public key and a small-order
    /// `R` outright. `ed25519_dalek`'s default `verify` accepts all of those.
    ///
    /// That difference is a consensus divergence in the accept-where-Haskell-
    /// rejects direction. Concretely, with `A` = the identity point
    /// (`0x01 00 … 00`), `R` = identity and `s` = 0, the cofactorless equation
    /// `[s]B = R + [k]A` degenerates to `identity = identity` and verification
    /// succeeds for ANY message — so a Byron bootstrap witness carrying those
    /// bytes authenticated an arbitrary transaction. dugite would accept the
    /// block; every cardano-node peer would reject it, which is the #996 wedge
    /// shape (a Haskell peer that refuses a block re-requests it forever).
    ///
    /// Found by `fuzz_bootstrap_witness_sizes` on the first nightly run after
    /// the workflow was repaired — the fuzzers had been failing to build.
    ///
    /// Legitimate signatures are unaffected: real keys and real `R` values have
    /// full order, so the added checks only ever reject degenerate input.
    pub fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), KeyError> {
        use ed25519_dalek::Signature;
        if signature.len() != 64 {
            return Err(KeyError::InvalidLength {
                expected: 64,
                got: signature.len(),
            });
        }
        // Safety: signature.len() == 64 is verified above, so try_into cannot fail
        let sig = Signature::from_bytes(signature.try_into().expect("64-byte slice"));
        self.inner.verify_strict(message, &sig)?;
        Ok(())
    }

    pub fn to_hex(&self) -> String {
        hex::encode(self.to_bytes())
    }
}

/// Stake signing key (same as payment, different semantic use)
pub type StakeSigningKey = PaymentSigningKey;
pub type StakeVerificationKey = PaymentVerificationKey;

/// Cardano key envelope format (used in .skey and .vkey files)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TextEnvelope {
    #[serde(rename = "type")]
    pub type_: String,
    pub description: String,
    #[serde(rename = "cborHex")]
    /// Wiped when it is dropped, whoever drops it: it may be a signing key.
    pub cbor_hex: zeroize::Zeroizing<String>,
}

impl TextEnvelope {
    pub fn payment_signing_key(key: &PaymentSigningKey) -> Self {
        let cbor_bytes = simple_cbor_wrap(&key.to_bytes());
        TextEnvelope {
            type_: "PaymentSigningKeyShelley_ed25519".to_string(),
            description: "Payment Signing Key".to_string(),
            cbor_hex: hex::encode(cbor_bytes).into(),
        }
    }

    pub fn payment_verification_key(key: &PaymentVerificationKey) -> Self {
        let cbor_bytes = simple_cbor_wrap(&key.to_bytes());
        TextEnvelope {
            type_: "PaymentVerificationKeyShelley_ed25519".to_string(),
            description: "Payment Verification Key".to_string(),
            cbor_hex: hex::encode(cbor_bytes).into(),
        }
    }

    pub fn stake_signing_key(key: &StakeSigningKey) -> Self {
        let cbor_bytes = simple_cbor_wrap(&key.to_bytes());
        TextEnvelope {
            type_: "StakeSigningKeyShelley_ed25519".to_string(),
            description: "Stake Signing Key".to_string(),
            cbor_hex: hex::encode(cbor_bytes).into(),
        }
    }

    pub fn stake_verification_key(key: &StakeVerificationKey) -> Self {
        let cbor_bytes = simple_cbor_wrap(&key.to_bytes());
        TextEnvelope {
            type_: "StakeVerificationKeyShelley_ed25519".to_string(),
            description: "Stake Verification Key".to_string(),
            cbor_hex: hex::encode(cbor_bytes).into(),
        }
    }
}

impl TextEnvelope {
    /// Read a text envelope from a file path.
    ///
    /// Parses the JSON text envelope format used by cardano-cli for key and
    /// certificate files (`{ "type": "...", "description": "...", "cborHex": "..." }`).
    pub fn from_file(path: &std::path::Path) -> Result<Self, TextEnvelopeError> {
        let content = std::fs::read_to_string(path).map_err(|e| TextEnvelopeError::Io {
            path: path.display().to_string(),
            source: e,
        })?;
        // It may hold a signing key.
        let content = zeroize::Zeroizing::new(content);
        Self::from_json(&content).map_err(|problem| TextEnvelopeError::Json {
            path: path.display().to_string(),
            problem,
        })
    }

    /// Parse an envelope's JSON.
    ///
    /// The error says where the text is wrong and never repeats any of it: the file may hold a
    /// signing key, and serde_json's own text quotes the value that it did not expect.
    pub fn from_json(text: &str) -> Result<Self, String> {
        Self::parse(text)
    }

    fn parse<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, String> {
        serde_json::from_str(text).map_err(|e| {
            let problem = if e.is_data() {
                "not an object with the strings type, description and cborHex"
            } else {
                "not JSON"
            };
            format!("{problem}, line {} column {}", e.line(), e.column())
        })
    }

    /// The envelopes of a file that has one, or an array of them (`readBlsSigningKeys`,
    /// cardano-node 12.0.1 `Protocol/Shelley.hs`).
    pub fn several_from_file(path: &std::path::Path) -> Result<Vec<Self>, TextEnvelopeError> {
        let file = path.display().to_string();
        let content = match std::fs::read(path) {
            Ok(content) => zeroize::Zeroizing::new(content),
            Err(source) => return Err(TextEnvelopeError::Io { path: file, source }),
        };
        let parsed = match std::str::from_utf8(&content) {
            Err(_) => Err("not UTF-8".to_string()),
            Ok(text) if text.trim_start().starts_with('[') => Self::parse(text),
            Ok(text) => Self::parse(text).map(|envelope| vec![envelope]),
        };
        parsed.map_err(|problem| TextEnvelopeError::Json {
            path: file,
            problem,
        })
    }

    /// Decode the `cborHex` field and unwrap the outer CBOR byte string header,
    /// returning the raw payload bytes.
    pub fn raw_cbor_bytes(&self) -> Result<Vec<u8>, TextEnvelopeError> {
        let cbor = hex::decode(self.cbor_hex.as_str()).map_err(|_| TextEnvelopeError::Hex)?;
        Ok(unwrap_cbor_bytestring(&cbor).to_vec())
    }

    /// [`Self::raw_cbor_bytes`] of an envelope that holds a secret: every copy of it made on
    /// the way is overwritten, the text of the envelope included (as it is for one that is not read).
    pub fn into_secret_bytes(self) -> Result<zeroize::Zeroizing<Vec<u8>>, TextEnvelopeError> {
        use zeroize::Zeroizing;
        let text = self.cbor_hex;
        let mut cbor = Zeroizing::new(vec![0; text.len() / 2]);
        hex::decode_to_slice(text.as_str(), &mut cbor[..]).map_err(|_| TextEnvelopeError::Hex)?;
        Ok(Zeroizing::new(unwrap_cbor_bytestring(&cbor).to_vec()))
    }

    /// Check that the envelope `type` field matches an expected value.
    ///
    /// Returns `Ok(())` on match, or a descriptive error on mismatch.
    pub fn expect_type(&self, expected: &str) -> Result<(), TextEnvelopeError> {
        if self.type_ == expected {
            Ok(())
        } else {
            Err(TextEnvelopeError::TypeMismatch {
                expected: expected.to_string(),
                actual: self.type_.clone(),
            })
        }
    }

    /// Check that the envelope `type` field matches one of several expected values.
    pub fn expect_type_one_of(&self, expected: &[&str]) -> Result<(), TextEnvelopeError> {
        if expected.iter().any(|e| self.type_ == *e) {
            Ok(())
        } else {
            Err(TextEnvelopeError::TypeMismatch {
                expected: expected.join(" or "),
                actual: self.type_.clone(),
            })
        }
    }
}

/// Errors from text envelope parsing.
#[derive(Debug)]
pub enum TextEnvelopeError {
    /// File I/O error.
    Io {
        path: String,
        source: std::io::Error,
    },
    /// JSON parse error. `problem` has none of the file's content.
    Json { path: String, problem: String },
    /// Hex decode error.
    Hex,
    /// Envelope type doesn't match expected key type.
    TypeMismatch { expected: String, actual: String },
}

impl std::fmt::Display for TextEnvelopeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "failed to read {path}: {source}"),
            Self::Json { path, problem } => {
                write!(f, "invalid text envelope JSON in {path}: {problem}")
            }
            Self::Hex => write!(f, "cborHex is not hex"),
            Self::TypeMismatch { expected, actual } => {
                write!(
                    f,
                    "wrong text envelope type: expected {expected}, got {actual}"
                )
            }
        }
    }
}

impl std::error::Error for TextEnvelopeError {}

/// Unwrap a single CBOR byte string header, returning the inner payload.
///
/// Handles all CBOR major-type-2 length forms (tiny, 1-byte, 2-byte, 4-byte).
/// If the data doesn't look like a CBOR byte string, returns it unchanged.
fn unwrap_cbor_bytestring(data: &[u8]) -> &[u8] {
    if data.is_empty() {
        return data;
    }
    match data[0] {
        // 1-byte length prefix (0x58 LL)
        0x58 if data.len() > 2 => &data[2..],
        // 2-byte length prefix (0x59 HH LL)
        0x59 if data.len() > 3 => &data[3..],
        // 4-byte length prefix (0x5a HH HH LL LL)
        0x5a if data.len() > 5 => &data[5..],
        // Tiny byte string (0x40..0x57 — length encoded in lower 5 bits)
        b if (b & 0xe0) == 0x40 && data.len() > 1 => &data[1..],
        _ => data,
    }
}

/// Wrap raw key bytes in a simple CBOR byte string
fn simple_cbor_wrap(data: &[u8]) -> Vec<u8> {
    let mut result = Vec::new();
    // CBOR byte string (major type 2)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_key_generation_and_signing() {
        let sk = PaymentSigningKey::generate();
        let vk = sk.verification_key();

        let message = b"hello dugite";
        let signature = sk.sign(message);

        assert!(vk.verify(message, &signature).is_ok());
        assert!(vk.verify(b"wrong message", &signature).is_err());
    }

    #[test]
    fn test_key_hash() {
        let sk = PaymentSigningKey::generate();
        let vk = sk.verification_key();
        let hash = vk.hash();
        assert_eq!(hash.as_bytes().len(), 28);
    }

    #[test]
    fn test_text_envelope_roundtrip() {
        let sk = PaymentSigningKey::generate();
        let envelope = TextEnvelope::payment_signing_key(&sk);
        let json = serde_json::to_string_pretty(&envelope).unwrap();
        let recovered: TextEnvelope = serde_json::from_str(&json).unwrap();
        assert_eq!(envelope.type_, recovered.type_);
    }
}

#[cfg(test)]
mod small_order_tests {
    use super::*;

    /// The identity point as a public key, with `R` = identity and `s` = 0,
    /// verifies under the cofactorless equation for ANY message. libsodium —
    /// and therefore cardano-node — rejects it; `ed25519_dalek::verify` accepts
    /// it. dugite must reject, or it accepts a Byron bootstrap witness every
    /// Haskell peer refuses.
    #[test]
    fn identity_public_key_with_zero_signature_is_rejected() {
        let mut vkey = [0u8; 32];
        vkey[0] = 1; // canonical encoding of the identity point
        let mut sig = [0u8; 64];
        sig[0] = 1; // R = identity, s = 0

        let vk = PaymentVerificationKey::from_bytes(&vkey)
            .expect("identity point is a decodable Ed25519 key");
        assert!(
            vk.verify(b"any message at all", &sig).is_err(),
            "a small-order public key must never authenticate anything — \
             cardano-node's libsodium rejects it, so dugite must too"
        );
        assert!(
            vk.verify(b"a completely different message", &sig).is_err(),
            "the same degenerate pair must not verify for a second message either"
        );
    }

    /// serde_json quotes a value that it did not expect, and here that may be a signing key.
    #[test]
    fn an_envelope_error_has_nothing_of_the_file() {
        let secret = "dummy-dummy-dummy";
        for text in [
            format!("\"{secret}\""),
            format!("[\"{secret}\"]"),
            format!("{{\"type\":\"\",\"description\":\"\",\"cborHex\":[\"{secret}\"]}}"),
            format!("{{\"type\":{{\"{secret}\":1}}}}"),
            format!("{{\"{secret}\":\"{secret}\"}}"),
            secret.to_owned(),
        ] {
            let said = TextEnvelope::from_json(&text).unwrap_err();
            assert!(!said.contains("dummy"), "{text}: {said}");
            assert!(said.contains("line 1 column"), "{text}: {said}");
        }
        let envelope = TextEnvelope {
            type_: String::new(),
            description: String::new(),
            cbor_hex: "zz".to_owned().into(),
        };
        let error = envelope.raw_cbor_bytes().unwrap_err();
        assert!(!format!("{error} {error:?}").contains('z'), "{error:?}");
    }

    /// The strictness must not cost us real signatures.
    #[test]
    fn genuine_signatures_still_verify() {
        let sk = PaymentSigningKey::generate();
        let vk = sk.verification_key();
        let msg = b"a real transaction body hash";
        let sig = sk.sign(msg);
        assert!(
            vk.verify(msg, sig.as_ref()).is_ok(),
            "verify_strict must still accept an honestly produced signature"
        );
        assert!(
            vk.verify(b"tampered", sig.as_ref()).is_err(),
            "a signature over a different message must still fail"
        );
    }
}
