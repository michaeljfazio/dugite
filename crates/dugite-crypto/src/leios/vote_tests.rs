//! Leios votes and certificates against what cardano-ledger 12.0.1 signs in its golden files, and
//! every way in which one is not valid.

use std::collections::BTreeMap;

use super::{
    aggregate_certificate, key_with_proof, secret_of_seed, sign, verify_certificate, verify_vote,
    AggregationError, CertificateError, Seat, VoteError,
};
use blst::min_sig::{AggregatePublicKey, AggregateSignature, PublicKey, Signature};
use dugite_primitives::block::LeiosCert;
use dugite_primitives::hash::Hash32;
use dugite_primitives::leios::LeiosVote;
use dugite_primitives::transaction::Rational;

const MESSAGE: &[u8] = &[7; 32];
const INFINITY: [u8; 48] = {
    let mut point = [0; 48];
    point[0] = 0xc0;
    point
};

/// The order of the subgroup, little-endian. Times a point of the curve it leaves the part of the
/// point that is not in the subgroup.
const GROUP_ORDER: [u8; 32] = [
    0x01, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xfe, 0x5b, 0xfe, 0xff, 0x02, 0xa4, 0xbd, 0x53,
    0x05, 0xd8, 0xa1, 0x09, 0x08, 0xd8, 0x39, 0x33, 0x48, 0x7d, 0x9d, 0x29, 0x53, 0xa7, 0xed, 0x73,
];

fn quorum(numerator: u64, denominator: u64) -> Rational {
    Rational {
        numerator,
        denominator,
    }
}

/// A committee whose seats have the keys of these seeds, all with the same stake.
struct Committee(Vec<(u64, Option<Vec<u8>>)>);

impl Committee {
    fn of(seeds: impl IntoIterator<Item = u8>) -> Self {
        let seat = |seed| (1, Some(key_with_proof(&[seed; 32]).0));
        Committee(seeds.into_iter().map(seat).collect())
    }

    fn seats(&self) -> Vec<Seat<'_>> {
        self.0
            .iter()
            .map(|(stake, key)| Seat {
                stake: *stake,
                public_key: key.as_deref(),
            })
            .collect()
    }

    fn total(&self) -> u64 {
        self.0.iter().map(|(stake, _)| stake).sum()
    }

    fn verify(&self, quorum: Rational, cert: &LeiosCert) -> Result<(), CertificateError> {
        verify_certificate(&self.seats(), self.total().into(), &quorum, MESSAGE, cert)
    }
}

fn signature(seed: u8, message: &[u8]) -> [u8; 48] {
    sign(&secret_of_seed(&[seed; 32]), message).expect("signs")
}

/// The certificate of `(seat, seed of its key)` over [`MESSAGE`].
fn certificate(size: usize, signers: &[(u16, u8)]) -> LeiosCert {
    let signatures = signers
        .iter()
        .map(|(id, seed)| (*id, signature(*seed, MESSAGE)))
        .collect();
    aggregate_certificate(size, &signatures).expect("aggregates")
}

/// `exampleLeiosCert` of cardano-ledger-binary's `GoldenSpec.hs`: a committee of one, key seed 32
/// zero bytes, over "golden". The bytes are `golden/LeiosCertPV12.cbor`.
#[test]
fn the_golden_certificate_of_one_seat_is_made_and_verified() {
    let golden = LeiosCert {
        signers: vec![0x80],
        signature: hex::decode(
            "b71cece5f014c266b1224e32c4489e8a4c04d893a59b76b36f540b7e1f8c579d\
             7448feef86e5507a4d68716b5ca44cbb",
        )
        .unwrap(),
    };
    let made = aggregate_certificate(1, &BTreeMap::from([(0, signature(0, b"golden"))]));
    assert_eq!(made.as_ref(), Ok(&golden));
    let committee = Committee::of([0]);
    let verify =
        |message| verify_certificate(&committee.seats(), 1, &quorum(1, 1), message, &golden);
    assert_eq!(verify(b"golden"), Ok(()));
    assert_eq!(verify(b"golden."), Err(CertificateError::InvalidSignature));
}

/// `exampleCert` there: 1000 seats, all signing. The seed of a seat's key is its number from 1,
/// taken as one byte, so 256 keys fill the 1000 seats. The bytes are `test/golden/LeiosCert`.
#[test]
fn the_golden_certificate_of_a_thousand_seats_is_made_and_verified() {
    let golden = LeiosCert {
        signers: vec![0xff; 125],
        signature: hex::decode(
            "b71ef9732b4fa696a6c0d3dd95f0f61ad8854695a9026e1dde01dbd8a24647d9\
             ee6692ff86d361c56cba00653802441d",
        )
        .unwrap(),
    };
    let message = b"leios-golden-message";
    let seed = |id: u16| (id + 1) as u8;
    let signatures: BTreeMap<u16, [u8; 48]> = (0..1000)
        .map(|id| (id, signature(seed(id), message)))
        .collect();
    assert_eq!(
        aggregate_certificate(1000, &signatures).as_ref(),
        Ok(&golden)
    );
    let committee = Committee::of((0..1000).map(seed));
    let verify = |cert: &LeiosCert| {
        verify_certificate(&committee.seats(), 1000, &quorum(1, 1), message, cert)
    };
    assert_eq!(verify(&golden), Ok(()));
    // A seat fewer, with the quorum lowered to match: the sum of the keys is another.
    let mut one_missing = golden.clone();
    one_missing.signers[124] = 0xfe;
    assert_eq!(
        verify_certificate(
            &committee.seats(),
            1000,
            &quorum(999, 1000),
            message,
            &one_missing
        ),
        Err(CertificateError::InvalidSignature)
    );
}

/// Seat 0 is the highest bit of the first byte, seat 8 that of the second.
#[test]
fn the_signers_are_bits_from_the_highest_on() {
    let committee = Committee::of(1..=10);
    for (id, signers) in [
        (0, [0x80, 0]),
        (1, [0x40, 0]),
        (7, [0x01, 0]),
        (8, [0, 0x80]),
        (9, [0, 0x40]),
    ] {
        let cert = certificate(10, &[(id, id as u8 + 1)]);
        assert_eq!(cert.signers, signers);
        assert_eq!(committee.verify(quorum(1, 10), &cert), Ok(()));
    }
}

#[test]
fn the_bits_past_the_last_seat_are_not_looked_at() {
    let committee = Committee::of([1, 2, 3]);
    let mut cert = certificate(3, &[(0, 1), (2, 3)]);
    cert.signers[0] |= 0x1f;
    assert_eq!(committee.verify(quorum(2, 3), &cert), Ok(()));
    assert_eq!(
        committee.verify(quorum(1, 1), &cert),
        Err(CertificateError::InsufficientWeight {
            signed: 2,
            total: 3,
            quorum: quorum(1, 1)
        })
    );
}

#[test]
fn the_signers_must_have_the_size_of_the_committee() {
    let committee = Committee::of(1..=9);
    let cert = certificate(9, &[(0, 1)]);
    assert_eq!(committee.verify(quorum(1, 9), &cert), Ok(()));
    for bytes in [0, 1, 3, 8192] {
        let mut cert = cert.clone();
        cert.signers.resize(bytes, 0);
        assert_eq!(
            committee.verify(quorum(1, 9), &cert),
            Err(CertificateError::MalformedSigners { bytes, seats: 9 })
        );
    }
    // Without any seat no byte is right, and there is still no signature.
    let nobody = Committee::of([]);
    let mut empty = cert.clone();
    empty.signers.clear();
    assert_eq!(
        nobody.verify(quorum(0, 1), &empty),
        Err(CertificateError::InvalidSignature)
    );
    assert!(matches!(
        nobody.verify(quorum(1, 100), &empty),
        Err(CertificateError::InsufficientWeight { .. })
    ));
}

#[test]
fn a_committee_that_a_word16_cannot_name_is_refused() {
    let seat = Seat {
        stake: 1,
        public_key: None,
    };
    let verify = |seats: usize, signers: usize| {
        let cert = LeiosCert {
            signers: vec![0; signers],
            signature: INFINITY.to_vec(),
        };
        verify_certificate(&vec![seat; seats], 1, &quorum(1, 1), MESSAGE, &cert)
    };
    // The size of the committee is judged before that of the signers.
    assert_eq!(
        verify(65_537, 0),
        Err(CertificateError::MalformedCommittee(65_537))
    );
    assert!(matches!(
        verify(65_536, 8192),
        Err(CertificateError::InsufficientWeight { .. })
    ));
    // The last seat has a bit.
    let mut last = LeiosCert {
        signers: vec![0; 8192],
        signature: INFINITY.to_vec(),
    };
    last.signers[8191] = 1;
    assert_eq!(
        verify_certificate(&vec![seat; 65_536], 1, &quorum(1, 1), MESSAGE, &last),
        Err(CertificateError::SignersWithoutKey(vec![65_535]))
    );
}

/// All of them are named, and before the weight is looked at.
#[test]
fn a_signer_without_a_key_is_refused() {
    let mut committee = Committee::of([1, 2, 3, 4]);
    committee.0[1].1 = None;
    committee.0[3].1 = None;
    let mut cert = certificate(4, &[(0, 1), (2, 3)]);
    assert_eq!(committee.verify(quorum(2, 4), &cert), Ok(()));
    cert.signers[0] = 0xf0;
    for quorum in [quorum(1, 4), quorum(1, 1)] {
        assert_eq!(
            committee.verify(quorum, &cert),
            Err(CertificateError::SignersWithoutKey(vec![1, 3]))
        );
    }
}

/// The stake of all pools is the whole, not that of the committee. A quorum is enough, exactly.
#[test]
fn the_quorum_is_a_share_of_the_stake() {
    let mut committee = Committee::of([1, 2, 3]);
    committee.0[0].0 = 6;
    committee.0[1].0 = 3;
    let total = 12;
    let verify =
        |quorum, cert| verify_certificate(&committee.seats(), total, &quorum, MESSAGE, cert);
    let nine = certificate(3, &[(0, 1), (1, 2)]);
    let seven = certificate(3, &[(0, 1), (2, 3)]);
    assert_eq!(verify(quorum(3, 4), &nine), Ok(()));
    assert_eq!(
        verify(quorum(3, 4), &seven),
        Err(CertificateError::InsufficientWeight {
            signed: 7,
            total: 12,
            quorum: quorum(3, 4)
        })
    );
    // The weight is judged before the signature.
    let mut bad = seven.clone();
    bad.signature = INFINITY.to_vec();
    assert!(matches!(
        verify(quorum(3, 4), &bad),
        Err(CertificateError::InsufficientWeight { .. })
    ));
    // The comparison is exact: one lovelace of the whole supply, and terms near 2^64.
    let whole = 45_000_000_000_000_000u64;
    committee.0[0].0 = whole / 4 * 3 - 1;
    let one = certificate(3, &[(0, 1)]);
    let verify = |quorum, seats: &[Seat<'_>]| {
        verify_certificate(seats, whole.into(), &quorum, MESSAGE, &one)
    };
    assert!(verify(quorum(3, 4), &committee.seats()).is_err());
    committee.0[0].0 += 1;
    assert_eq!(verify(quorum(3, 4), &committee.seats()), Ok(()));
    assert!(verify(quorum(u64::MAX, u64::MAX), &committee.seats()).is_err());
    committee.0[0].0 = whole;
    assert_eq!(
        verify(quorum(u64::MAX, u64::MAX), &committee.seats()),
        Ok(())
    );
    // Without stake every weight is 0.
    committee.0[0].0 = 0;
    let verify = |quorum| verify_certificate(&committee.seats(), 0, &quorum, MESSAGE, &one);
    assert!(verify(quorum(1, u64::MAX)).is_err());
    assert_eq!(verify(quorum(0, 1)), Ok(()));
}

#[test]
fn a_quorum_of_nothing_still_needs_a_signature() {
    let committee = Committee::of([1]);
    let nobody = LeiosCert {
        signers: vec![0],
        signature: INFINITY.to_vec(),
    };
    assert_eq!(
        committee.verify(quorum(0, 1), &nobody),
        Err(CertificateError::InvalidSignature)
    );
}

/// Two seats with one key: both count, and the key is added for each.
#[test]
fn seats_that_share_a_key_each_sign() {
    let committee = Committee::of([1, 1, 2]);
    let both = certificate(3, &[(0, 1), (1, 1)]);
    assert_eq!(committee.verify(quorum(2, 3), &both), Ok(()));
    // The signature of one of them does not do for two.
    let mut one = certificate(3, &[(0, 1)]);
    one.signers = both.signers.clone();
    assert_eq!(
        committee.verify(quorum(2, 3), &one),
        Err(CertificateError::InvalidSignature)
    );
}

fn negated(key: &[u8]) -> Vec<u8> {
    // The compressed form has the sign of y in its third bit.
    let mut compressed = PublicKey::deserialize(key).unwrap().compress();
    compressed[0] ^= 0x20;
    let negated = PublicKey::uncompress(&compressed).unwrap();
    negated.serialize().to_vec()
}

/// Keys that cancel out: the sum is at infinity, for which the signature at infinity would verify.
#[test]
fn keys_that_add_up_to_infinity_are_refused() {
    let mut committee = Committee::of([1, 1]);
    committee.0[1].1 = Some(negated(committee.0[0].1.as_ref().unwrap()));
    let cert = LeiosCert {
        signers: vec![0xc0],
        signature: INFINITY.to_vec(),
    };
    assert_eq!(
        committee.verify(quorum(1, 1), &cert),
        Err(CertificateError::InvalidSignature)
    );
}

/// A point of the curve that is not in the subgroup of prime order.
fn outside_the_subgroup() -> [u8; 48] {
    (0..=255)
        .find_map(|x| {
            let mut point = [0u8; 48];
            point[0] = 0x80;
            point[47] = x;
            let signature = Signature::uncompress(&point).ok()?;
            signature.validate(true).is_err().then_some(point)
        })
        .expect("a point of the curve outside G1")
}

#[test]
fn a_signature_that_is_not_that_of_the_signers_is_refused() {
    let committee = Committee::of([1, 2, 3]);
    let good = certificate(3, &[(0, 1), (1, 2)]);
    assert_eq!(committee.verify(quorum(2, 3), &good), Ok(()));
    let proof_tag = blst::min_sig::SecretKey::key_gen(&[1; 32], &[])
        .unwrap()
        .sign(MESSAGE, b"BLS_POP_BLS12381G1_XMD:SHA-256_SSWU_RO_POP_", &[])
        .compress();
    let refused = |signers: u8, signature: &[u8]| {
        let cert = LeiosCert {
            signers: vec![signers],
            signature: signature.to_vec(),
        };
        assert_eq!(
            committee.verify(quorum(1, 3), &cert),
            Err(CertificateError::InvalidSignature),
            "{signers:x} {}",
            hex::encode(signature)
        );
    };
    refused(0xe0, &good.signature); // a signer more
    refused(0x80, &good.signature); // a signer less
    refused(0xa0, &good.signature); // another signer
    refused(0x80, &signature(1, b"another message"));
    refused(0x80, &proof_tag);
    refused(0x80, &INFINITY);
    refused(0x80, &outside_the_subgroup());
    refused(0x80, &[0xff; 48]);
    refused(0x80, &good.signature[..47]);
    refused(0x80, &[]);
    // A signature plus a point of a small order, to which the pairing is blind.
    let sum = {
        let point = |bytes: &[u8]| Signature::uncompress(bytes).unwrap();
        let small = AggregateSignature::aggregate_with_randomness(
            &[point(&outside_the_subgroup())],
            &GROUP_ORDER,
            255,
            false,
        )
        .unwrap();
        let mut sum = AggregateSignature::from_signature(&point(&signature(1, MESSAGE)));
        sum.add_aggregate(&small);
        sum.to_signature().compress()
    };
    assert_ne!(sum, signature(1, MESSAGE));
    refused(0x80, &sum);
}

#[test]
fn a_key_that_is_no_key_verifies_nothing() {
    let mut committee = Committee::of([1]);
    let cert = certificate(1, &[(0, 1)]);
    for key in [vec![], vec![0xff; 192], {
        let mut infinity = vec![0; 192];
        infinity[0] = 0x40;
        infinity
    }] {
        committee.0[0].1 = Some(key);
        assert_eq!(
            committee.verify(quorum(1, 1), &cert),
            Err(CertificateError::InvalidSignature)
        );
    }
}

/// A key plus a point of a small order. No such key can be registered, but the sum of the keys is
/// checked all the same. (The pairing alone refuses it too: it is not bilinear outside G2.)
#[test]
fn a_sum_of_keys_outside_the_subgroup_is_refused() {
    let outside = (0u8..=255)
        .find_map(|x| {
            let mut point = [0u8; 96];
            point[0] = 0x80;
            point[95] = x;
            let key = PublicKey::uncompress(&point).ok()?;
            key.validate().is_err().then_some(key)
        })
        .expect("a point of the twist outside G2");
    let small = AggregatePublicKey::aggregate_with_randomness(&[outside], &GROUP_ORDER, 255, false)
        .unwrap();
    let mut committee = Committee::of([1]);
    let cert = certificate(1, &[(0, 1)]);
    assert_eq!(committee.verify(quorum(1, 1), &cert), Ok(()));
    let key = PublicKey::deserialize(committee.0[0].1.as_ref().unwrap()).unwrap();
    let mut sum = AggregatePublicKey::from_public_key(&key);
    sum.add_aggregate(&small);
    let sum = sum.to_public_key();
    assert_ne!(sum, key);
    committee.0[0].1 = Some(sum.serialize().to_vec());
    assert_eq!(
        committee.verify(quorum(1, 1), &cert),
        Err(CertificateError::InvalidSignature)
    );
}

#[test]
fn a_vote_is_good_for_its_seat_and_its_block() {
    let mut committee = Committee::of([1, 2, 3]);
    committee.0[2].1 = None;
    let block = Hash32::from_bytes([7; 32]);
    let vote = |seat, signature| LeiosVote {
        announcing_block: block,
        seat,
        signature,
    };
    let verify = |vote: &LeiosVote| verify_vote(&committee.seats(), vote);
    let good = vote(1, signature(2, &[7; 32]));
    assert_eq!(verify(&good), Ok(()));
    let of_another_block = LeiosVote {
        announcing_block: Hash32::from_bytes([8; 32]),
        ..good.clone()
    };
    assert_eq!(verify(&of_another_block), Err(VoteError::BadSignature(1)));
    assert_eq!(
        verify(&vote(0, good.signature)),
        Err(VoteError::BadSignature(0))
    );
    for bad in [INFINITY, outside_the_subgroup(), [0xff; 48]] {
        assert_eq!(verify(&vote(1, bad)), Err(VoteError::BadSignature(1)));
    }
    assert_eq!(
        verify(&vote(2, good.signature)),
        Err(VoteError::SeatHasNoKey(2))
    );
    assert_eq!(
        verify(&vote(3, good.signature)),
        Err(VoteError::SeatNotResolvable(3))
    );
}

#[test]
fn signatures_that_make_no_certificate_are_refused() {
    let good = signature(1, MESSAGE);
    let negated = {
        let mut point = good;
        point[0] ^= 0x20;
        point
    };
    let aggregate = |size, signatures: &[(u16, [u8; 48])]| {
        aggregate_certificate(size, &signatures.iter().copied().collect())
    };
    assert!(aggregate(65_536, &[(65_535, good)]).is_ok());
    assert_eq!(
        aggregate(65_537, &[(0, good)]),
        Err(AggregationError::TooManySigners(65_537))
    );
    assert_eq!(
        aggregate(2, &[(1, good), (2, good), (9, good)]),
        Err(AggregationError::SeatsOutOfBounds(vec![2, 9]))
    );
    for signatures in [
        &[][..],
        &[(0, INFINITY)],
        &[(0, good), (1, INFINITY)],
        &[(0, good), (1, negated)],
        &[(0, [0xff; 48])],
    ] {
        assert!(matches!(
            aggregate(2, signatures),
            Err(AggregationError::Signatures(_))
        ));
    }
}
