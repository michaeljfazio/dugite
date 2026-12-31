//! The BLS keys that stake pools vote on endorser blocks with (Leios, from the Dijkstra era on),
//! their votes, and the certificates that votes add up to.
//!
//! cardano-base 12.0.1: the scheme is `BLS12381MinSigDSIGN` (`cardano-crypto-leios`
//! `Cardano/Crypto/Leios.hs`), public keys in G2 and signatures in G1, both uncompressed where a
//! pool registration carries them (`cardano-crypto-class` `DSIGN/BLS12381/Internal.hs` L464-480,
//! L652-666).

use std::collections::BTreeMap;

use blst::min_sig::{AggregatePublicKey, AggregateSignature, PublicKey, Signature};
use blst::BLST_ERROR;
use dugite_primitives::block::LeiosCert;
use dugite_primitives::hash::{blake2b_256, Hash32};
use dugite_primitives::leios::LeiosVote;
use dugite_primitives::transaction::Rational;
use thiserror::Error;

/// `blsSignatureDST` for signatures in G1 (`DSIGN/BLS12381/Internal.hs` L251-284).
const SIGNATURE_DST: &[u8] = b"BLS_SIG_BLS12381G1_XMD:SHA-256_SSWU_RO_POP_";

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

/// `maxLeiosCommitteeSize`: seats are named by a `Word16`.
pub const MAX_COMMITTEE_SIZE: usize = 1 << 16;

/// A seat of the voting committee. A pool without a usable key has one too.
#[derive(Debug, Clone, Copy)]
pub struct Seat<'a> {
    pub stake: u64,
    /// The uncompressed public key. Its possession was proven when it was registered.
    pub public_key: Option<&'a [u8]>,
}

/// Why a certificate is not valid (`VerificationError`).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CertificateError {
    #[error("MalformedCommittee: {0} seats, more than {MAX_COMMITTEE_SIZE}")]
    MalformedCommittee(usize),
    #[error("MalformedSigners: {bytes} bytes of signers for {seats} seats")]
    MalformedSigners { bytes: usize, seats: usize },
    #[error("SignersWithoutKey: seats {0:?}")]
    SignersWithoutKey(Vec<u16>),
    #[error(
        "InsufficientWeight: the signers have a stake of {signed} of {total}, the quorum is {}/{}",
        quorum.numerator, quorum.denominator
    )]
    InsufficientWeight {
        signed: u128,
        total: u64,
        quorum: Rational,
    },
    #[error("InvalidSignature")]
    InvalidSignature,
}

/// `verifyLeiosCert` (cardano-base 12.0.1 `cardano-crypto-leios` `Cardano/Crypto/Leios.hs`), its
/// checks in its order. A seat weighs its share of `total_stake`.
///
/// Bit 7 of the first byte of the signers is seat 0. The bits past the last seat, which fill the
/// last byte, are not looked at. Two seats with one key count twice, and so does their key in the
/// sum of the keys.
///
/// The work is bounded by the committee: a decompressed point is read and added for each signer,
/// and one pairing equation is checked, however the certificate was made.
pub fn verify_certificate(
    committee: &[Seat<'_>],
    total_stake: u64,
    quorum: &Rational,
    message: &[u8],
    certificate: &LeiosCert,
) -> Result<(), CertificateError> {
    let seats = committee.len();
    if seats > MAX_COMMITTEE_SIZE {
        return Err(CertificateError::MalformedCommittee(seats));
    }
    let bits = &certificate.signers;
    if bits.len() != seats.div_ceil(8) {
        return Err(CertificateError::MalformedSigners {
            bytes: bits.len(),
            seats,
        });
    }
    let mut signed = 0u128;
    let mut keys = Vec::new();
    let mut without_key = Vec::new();
    for (id, seat) in (0..=u16::MAX).zip(committee) {
        if bits[usize::from(id / 8)] & (0x80 >> (id % 8)) == 0 {
            continue;
        }
        match seat.public_key {
            Some(key) => keys.push(key),
            None => without_key.push(id),
        }
        signed += u128::from(seat.stake);
    }
    if !without_key.is_empty() {
        return Err(CertificateError::SignersWithoutKey(without_key));
    }
    if !is_quorum(signed, total_stake, quorum) {
        return Err(CertificateError::InsufficientWeight {
            signed,
            total: total_stake,
            quorum: quorum.clone(),
        });
    }
    let valid = sum_of_keys(&keys).is_some_and(|key| {
        Signature::uncompress(&certificate.signature)
            .is_ok_and(|signature| is_signed(&key, message, &signature))
    });
    if valid {
        Ok(())
    } else {
        Err(CertificateError::InvalidSignature)
    }
}

/// Whether seats with a stake of `signed` in all reach the quorum.
pub fn is_quorum(signed: u128, total_stake: u64, quorum: &Rational) -> bool {
    // signed / total >= numerator / denominator, exactly. The right side cannot overflow, and a
    // left side that would is the greater one. Without any stake each weight is 0.
    let weight = signed.saturating_mul(u128::from(quorum.denominator));
    let required = u128::from(quorum.numerator) * u128::from(total_stake.max(1));
    weight >= required
}

/// `uncheckedAggregateVerKeysDSIGN`: the plain sum of one or more uncompressed keys. That it is
/// not at infinity, [`is_signed`] checks.
fn sum_of_keys(keys: &[&[u8]]) -> Option<PublicKey> {
    let (first, others) = keys.split_first()?;
    let mut sum = AggregatePublicKey::from_public_key(&PublicKey::deserialize(first).ok()?);
    for key in others {
        sum.add_public_key(&PublicKey::deserialize(key).ok()?, false)
            .ok()?;
    }
    Some(sum.to_public_key())
}

/// `verifyDSIGN`: refuses points outside the prime-order subgroup and the key at infinity
/// (`coreVerifyPairing`, `DSIGN/BLS12381/Internal.hs` L331-365).
fn is_signed(key: &PublicKey, message: &[u8], signature: &Signature) -> bool {
    signature.verify(true, message, SIGNATURE_DST, &[], key, true) == BLST_ERROR::BLST_SUCCESS
}

/// Why a vote is not valid (`VoteValidationError`, ouroboros-consensus 12.0.1
/// `Leios/VoteState.hs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum VoteError {
    #[error("the committee has no seat {0}")]
    SeatNotResolvable(u16),
    #[error("seat {0} has no key")]
    SeatHasNoKey(u16),
    #[error("the signature is not that of seat {0}")]
    BadSignature(u16),
}

/// `validateVote`: the vote signs the 32 bytes of the hash it names, with the key of its seat.
pub fn verify_vote(committee: &[Seat<'_>], vote: &LeiosVote) -> Result<(), VoteError> {
    let id = vote.seat;
    let seat = committee
        .get(usize::from(id))
        .ok_or(VoteError::SeatNotResolvable(id))?;
    let key = seat.public_key.ok_or(VoteError::SeatHasNoKey(id))?;
    let valid = PublicKey::deserialize(key).is_ok_and(|key| {
        Signature::uncompress(&vote.signature)
            .is_ok_and(|signature| is_signed(&key, vote.announcing_block.as_ref(), &signature))
    });
    if valid {
        Ok(())
    } else {
        Err(VoteError::BadSignature(id))
    }
}

/// Why signatures make no certificate (`AggregationError`).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AggregationError {
    #[error("a committee of {0} seats, more than {MAX_COMMITTEE_SIZE}")]
    TooManySigners(usize),
    #[error("the committee has no seats {0:?}")]
    SeatsOutOfBounds(Vec<u16>),
    #[error("{0}")]
    Signatures(&'static str),
}

/// `aggregateLeiosCert`: the certificate of these compressed signatures, by seat, of one message.
/// It does not verify them: one bad signature makes a certificate that is not valid.
pub fn aggregate_certificate(
    committee_size: usize,
    signatures: &BTreeMap<u16, [u8; 48]>,
) -> Result<LeiosCert, AggregationError> {
    if committee_size > MAX_COMMITTEE_SIZE {
        return Err(AggregationError::TooManySigners(committee_size));
    }
    let outside: Vec<u16> = signatures
        .keys()
        .copied()
        .filter(|id| usize::from(*id) >= committee_size)
        .collect();
    if !outside.is_empty() {
        return Err(AggregationError::SeatsOutOfBounds(outside));
    }
    let mut signers = vec![0u8; committee_size.div_ceil(8)];
    let mut sum: Option<AggregateSignature> = None;
    for (id, signature) in signatures {
        signers[usize::from(id / 8)] |= 0x80 >> (id % 8);
        let signature = Signature::uncompress(signature)
            .map_err(|_| AggregationError::Signatures("a signature is no point of the curve"))?;
        if is_infinite(&signature) {
            return Err(AggregationError::Signatures("a signature is at infinity"));
        }
        match &mut sum {
            Some(sum) => sum
                .add_signature(&signature, false)
                .map_err(|_| AggregationError::Signatures("a signature cannot be added"))?,
            None => sum = Some(AggregateSignature::from_signature(&signature)),
        }
    }
    let sum = sum
        .ok_or(AggregationError::Signatures("no signatures"))?
        .to_signature();
    if is_infinite(&sum) {
        return Err(AggregationError::Signatures(
            "the sum of the signatures is at infinity",
        ));
    }
    Ok(LeiosCert {
        signers,
        signature: sum.compress().to_vec(),
    })
}

/// The second bit of an encoding says "at infinity".
fn is_infinite(signature: &Signature) -> bool {
    signature.compress()[0] & 0x40 != 0
}

/// `signDSIGN`: the compressed signature of `message` by a secret key, 32 bytes, big-endian.
/// `None` if the bytes are no secret key.
pub fn sign(secret: &[u8], message: &[u8]) -> Option<[u8; 48]> {
    let secret = blst::min_sig::SecretKey::from_bytes(secret).ok()?;
    Some(secret.sign(message, SIGNATURE_DST, &[]).compress())
}

/// A key that a pool votes with (`BlsSigningKey`). `Debug` shows the hash of its public key only.
pub struct VotingKey {
    secret: zeroize::Zeroizing<[u8; 32]>,
    public_key: [u8; 192],
}

impl VotingKey {
    /// The `type` of the text envelope of such a key.
    pub const ENVELOPE_TYPE: &'static str =
        "BlsSigningKey_bls12-381-BLS-Signature-Minimal-Signature-Size";

    /// `None` unless `secret` is 32 bytes, big-endian, above 0 and below the order of the group.
    /// (cardano-node reduces a larger number; no tool makes such a key.)
    pub fn from_secret(secret: &[u8]) -> Option<Self> {
        let key = blst::min_sig::SecretKey::from_bytes(secret).ok()?;
        Some(Self {
            secret: zeroize::Zeroizing::new(secret.try_into().ok()?),
            public_key: key.sk_to_pk().serialize(),
        })
    }

    /// The uncompressed public key, as a pool registers it.
    pub fn public_key(&self) -> &[u8; 192] {
        &self.public_key
    }

    /// The compressed signature of `message`.
    pub fn sign(&self, message: &[u8]) -> [u8; 48] {
        sign(&self.secret[..], message).expect("the secret key was read before")
    }
}

impl std::fmt::Debug for VotingKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "VotingKey({})", hash_public_key(&self.public_key))
    }
}

/// `genKeyDSIGN`: the secret key derived from a seed of 32 bytes or more.
pub fn secret_of_seed(seed: &[u8]) -> [u8; 32] {
    blst::min_sig::SecretKey::key_gen(seed, &[])
        .expect("a seed of 32 bytes or more")
        .to_bytes()
}

/// A key pair's public key and proof of possession, both uncompressed. The secret key is derived
/// from `seed`, which must have 32 bytes or more.
#[cfg(any(test, feature = "test-fixtures"))]
pub fn key_with_proof(seed: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let (key, proof) = registration_key(&secret_of_seed(seed)).expect("a secret key");
    (key.to_vec(), proof.to_vec())
}

#[cfg(test)]
mod vote_tests;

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
