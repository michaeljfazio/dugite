//! The BLS keys that stake pools vote on endorser blocks with (Leios, from the Dijkstra era on).
//!
//! cardano-base 12.0.1: the scheme is `BLS12381MinSigDSIGN` (`cardano-crypto-leios`
//! `Cardano/Crypto/Leios.hs`), public keys in G2 and signatures in G1, both uncompressed where a
//! pool registration carries them (`cardano-crypto-class` `DSIGN/BLS12381/Internal.hs` L464-480,
//! L652-666).

use blst::min_sig::{PublicKey, Signature};
use blst::BLST_ERROR;
use dugite_primitives::hash::{blake2b_256, Hash32};

/// `blsPopDST` for signatures in G1 (`DSIGN/BLS12381/Internal.hs` L272-284). Signatures have
/// another, `BLS_SIG_..`, so that none can pass for a proof.
const POSSESSION_DST: &[u8] = b"BLS_POP_BLS12381G1_XMD:SHA-256_SSWU_RO_POP_";

/// `verifyLeiosPossessionProof`: whether `proof` shows possession of the secret key of
/// `public_key`, both uncompressed points.
///
/// The proof is a signature of the COMPRESSED public key (L559-583, L639). As
/// `coreVerifyPairing` does (L331-365), a point outside the prime-order subgroup and the public
/// key at infinity are refused.
pub fn proves_possession(public_key: &[u8], proof: &[u8]) -> bool {
    let (Ok(key), Ok(proof)) = (
        PublicKey::deserialize(public_key),
        Signature::deserialize(proof),
    ) else {
        return false;
    };
    let message = key.compress();
    proof.verify(true, &message, POSSESSION_DST, &[], &key, true) == BLST_ERROR::BLST_SUCCESS
}

/// Whether the bytes decode as a public key and a proof of possession: uncompressed points of the
/// curve other than that at infinity (L464-480, L652-672). The subgroup is not checked there.
pub fn are_points(public_key: &[u8], proof: &[u8]) -> bool {
    // The second bit of an encoding says "at infinity".
    let finite = |point: &[u8]| point.first().is_some_and(|first| first & 0x40 == 0);
    finite(public_key)
        && finite(proof)
        && PublicKey::deserialize(public_key).is_ok()
        && Signature::deserialize(proof).is_ok()
}

/// `hashLeiosVerificationKey` (cardano-ledger-core 12.0.1 `State/StakePool.hs` L549): Blake2b-256
/// of the uncompressed public key.
pub fn hash_public_key(public_key: &[u8]) -> Hash32 {
    blake2b_256(public_key)
}

/// What a pool registers for its secret key, 32 bytes, big-endian: the public key and the proof of
/// possession, both uncompressed (`toLedgerBlsKey`, cardano-api 12.0.0.0
/// `Cardano/Api/Key/Internal/Leios.hs`). `None` if the bytes are no secret key.
pub fn registration_key(secret: &[u8]) -> Option<([u8; 192], [u8; 96])> {
    let secret = blst::min_sig::SecretKey::from_bytes(secret).ok()?;
    let key = secret.sk_to_pk();
    let proof = secret.sign(&key.compress(), POSSESSION_DST, &[]);
    Some((key.serialize(), proof.serialize()))
}

/// A key pair's public key and proof of possession, both uncompressed. The secret key is derived
/// from `seed`, which must have 32 bytes or more.
#[cfg(any(test, feature = "test-fixtures"))]
pub fn key_with_proof(seed: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let secret = blst::min_sig::SecretKey::key_gen(seed, &[]).expect("a seed of 32 bytes or more");
    let (key, proof) = registration_key(&secret.to_bytes()).expect("a secret key");
    (key.to_vec(), proof.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proof_is_good_for_its_own_key_only() {
        let (key, proof) = key_with_proof(&[1; 32]);
        let (other_key, other_proof) = key_with_proof(&[2; 32]);
        assert_eq!((key.len(), proof.len()), (192, 96));
        assert!(proves_possession(&key, &proof));
        assert!(are_points(&key, &proof));
        let infinity = |size: usize| [&[0x40u8][..], &vec![0; size - 1]].concat();
        assert!(!are_points(&infinity(192), &proof));
        assert!(!are_points(&key, &infinity(96)));
        assert!(!are_points(&[1; 192], &proof));
        assert!(!are_points(&key, &[1; 96]));
        assert!(proves_possession(&other_key, &other_proof));
        assert!(!proves_possession(&key, &other_proof));
        assert!(!proves_possession(&other_key, &proof));
    }

    #[test]
    fn a_signature_under_the_signature_tag_is_no_proof() {
        let secret = blst::min_sig::SecretKey::key_gen(&[1; 32], &[]).unwrap();
        let key = secret.sk_to_pk();
        let signature = secret.sign(
            &key.compress(),
            b"BLS_SIG_BLS12381G1_XMD:SHA-256_SSWU_RO_POP_",
            &[],
        );
        assert!(!proves_possession(&key.serialize(), &signature.serialize()));
    }

    /// A point of the curve outside the subgroup, in either place.
    #[test]
    fn points_outside_the_subgroup_are_refused() {
        let (key, proof) = key_with_proof(&[1; 32]);
        // Compressed points with a small x that are on the curve are outside the subgroup but for
        // a chance of one in the cofactor.
        let outside_g1 = (0u8..=255)
            .find_map(|x| {
                let mut c = [0u8; 48];
                c[0] = 0x80;
                c[47] = x;
                let p = Signature::uncompress(&c).ok()?;
                p.validate(true).is_err().then(|| p.serialize())
            })
            .expect("a point of the curve outside G1");
        assert!(!proves_possession(&key, &outside_g1));
        let outside_g2 = (0u8..=255)
            .find_map(|x| {
                let mut c = [0u8; 96];
                c[0] = 0x80;
                c[95] = x;
                let p = PublicKey::uncompress(&c).ok()?;
                p.validate().is_err().then(|| p.serialize())
            })
            .expect("a point of the twist outside G2");
        assert!(!proves_possession(&outside_g2, &proof));
    }

    #[test]
    fn bytes_that_are_no_points_are_refused() {
        let (key, proof) = key_with_proof(&[1; 32]);
        assert!(!proves_possession(&key[..191], &proof));
        assert!(!proves_possession(&key, &proof[..95]));
        assert!(!proves_possession(&[0xff; 192], &proof));
        let mut infinity = [0u8; 192];
        infinity[0] = 0x40;
        assert!(!proves_possession(&infinity, &proof));
    }
}
