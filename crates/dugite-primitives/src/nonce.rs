use crate::hash::Hash32;

/// Haskell's `Nonce` (cardano-ledger 8af7a3a915, `Cardano/Ledger/BaseTypes.hs` L567-571):
/// neutral, or a hash. A hash of 32 zero bytes is not neutral.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Nonce {
    #[default]
    Neutral,
    Hash(Hash32),
}

impl Nonce {
    pub fn hash(&self) -> Option<&Hash32> {
        match self {
            Self::Neutral => None,
            Self::Hash(hash) => Some(hash),
        }
    }
}

/// How the all-zero hash is written, see [`Nonce`]'s `Serialize`.
const ZERO_HASH: &str = "hash:zero";

/// The ledger snapshot kept this value as a `Hash32` in which all zeros meant neutral. That
/// spelling stays, so snapshots written before still read as they were meant, and only the
/// all-zero hash, which they could not hold, has its own.
impl serde::Serialize for Nonce {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Neutral => Hash32::ZERO.serialize(serializer),
            Self::Hash(Hash32::ZERO) => serializer.serialize_str(ZERO_HASH),
            Self::Hash(hash) => hash.serialize(serializer),
        }
    }
}

impl<'de> serde::Deserialize<'de> for Nonce {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        if text == ZERO_HASH {
            return Ok(Self::Hash(Hash32::ZERO));
        }
        match Hash32::from_hex(&text).map_err(serde::de::Error::custom)? {
            Hash32::ZERO => Ok(Self::Neutral),
            hash => Ok(Self::Hash(hash)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nonce_is_written_as_the_hash_it_was_and_the_zero_hash_apart() {
        let hash = Hash32::from_bytes([0xab; 32]);
        for (nonce, text) in [
            (Nonce::Neutral, Hash32::ZERO.to_hex()),
            (Nonce::Hash(hash), hash.to_hex()),
            (Nonce::Hash(Hash32::ZERO), ZERO_HASH.to_string()),
        ] {
            let json = serde_json::to_string(&nonce).unwrap();
            assert_eq!(json, format!("\"{text}\""));
            assert_eq!(serde_json::from_str::<Nonce>(&json).unwrap(), nonce);
        }
        // A build that reads a `Hash32` here refuses the new spelling.
        assert!(Hash32::from_hex(ZERO_HASH).is_err());
        assert!(serde_json::from_str::<Nonce>("\"zz\"").is_err());
    }
}
