//! ECVRF-ED25519-SHA512-Elligator2, the two variants Cardano uses, on
//! curve25519-dalek 4.1.3.
//!
//! - [`Suite::Draft03`]: `PraosVRF`, every Shelley+ block header (80-byte proof
//!   `Gamma || c[..16] || s`).
//! - [`Suite::Draft13BatchCompat`]: `PraosBatchCompatVRF` (128-byte proof
//!   `Gamma || U || V || s`).
//!
//! The reference is the C in `cardano-crypto-praos` 2.2.4.0
//! (`IntersectMBO/cardano-base` rev `060819b5`, the version cardano-node 11.2.4
//! resolves), under `cardano-crypto-praos/cbits`. File and line references below
//! are to that revision.
//!
//! # Hash-to-curve
//!
//! dalek 4.x exposes no Elligator map with the sign convention Cardano needs, so
//! the map is implemented here over `fiat-crypto`'s formally verified GF(2^255-19)
//! arithmetic (the crate dalek itself uses for its `fiat` backend). Its input is
//! `pk || alpha`, which is public for prover and verifier alike, so this part may
//! branch on its values.
//!
//! # Secret handling
//!
//! The secrets are the 32-byte seed, the clamped scalar `x`, the nonce prefix, the
//! nonce `k`, and `c*x` (which reveals `x`, and `k` once `s` is published).
//!
//! | operation on a secret | implementation | why it is constant time |
//! |---|---|---|
//! | `SHA-512(seed)`, `SHA-512(prefix \|\| H)` | `sha2` | fixed-length input, no secret-dependent branch or index |
//! | clamping | byte masks | no branch |
//! | `x mod L`, `k mod L` | `Scalar::from_bytes_mod_order{,_wide}` | Montgomery reduction, ending in `Scalar52::sub` / `Scalar29::sub` |
//! | `x*B`, `k*B` | `EdwardsPoint::mul_base` | fixed radix-16 digits, table reads through `LookupTable::select` (scans every entry with `subtle`) |
//! | `x*H`, `k*H` | `&Scalar * &EdwardsPoint` | fixed 64-digit ladder, same `LookupTable::select` |
//! | `c*x`, `k + c*x` | `Scalar` `Mul`, `Add` | limb arithmetic, ending in `Scalar::sub` |
//!
//! `Scalar::sub` is the function of RUSTSEC-2024-0344: before 4.1.3 LLVM could turn
//! its masked add of `L` into a branch on the borrow. 4.1.3 hides the mask behind a
//! volatile read. Nothing on the proving path uses a `vartime_*` function; those
//! appear only in [`verify`], where every input is public.
//!
//! Secrets are held in `Zeroizing` and the SHA-512 states are wiped on drop (`sha2`'s
//! `zeroize` feature). Stack copies made inside dalek (radix-16 digits) are not
//! wiped: dalek offers no hook for that.

use curve25519_dalek::edwards::{CompressedEdwardsY, EdwardsPoint};
use curve25519_dalek::montgomery::MontgomeryPoint;
use curve25519_dalek::scalar::Scalar;
use curve25519_dalek::traits::VartimeMultiscalarMul;
use sha2::{Digest, Sha512};
use zeroize::Zeroizing;

use field::Fe;

/// `SUITE` in `cbits/crypto_vrf.h:24`.
const SUITE: u8 = 0x04;
/// DST passed to `cardano_crypto_core_ed25519_from_string`
/// (`cbits/vrf13_batchcompat/verify.c:172`), with the trailing `I2OSP(len, 1)` byte.
const DST13_PRIME: &[u8] = b"ECVRF_edwards25519_XMD:SHA-512_ELL2_NU_\x04\x28";

/// Which of the two Cardano VRF algorithms to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Suite {
    Draft03,
    Draft13BatchCompat,
}

/// Why a proof was not accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reject {
    PublicKey,
    Gamma,
    Announcement,
    Response,
    Equation,
}

/// Everything a prover produces; each suite serialises a different subset.
pub(crate) struct Transcript {
    pub gamma: [u8; 32],
    pub u: [u8; 32],
    pub v: [u8; 32],
    pub challenge: [u8; 16],
    pub response: [u8; 32],
    pub output: [u8; 64],
}

/// The two halves of `SHA-512(seed)`: clamped scalar (reduced mod L) and nonce prefix.
struct ExpandedKey {
    scalar: Zeroizing<Scalar>,
    prefix: Zeroizing<[u8; 32]>,
}

/// `cbits/vrf03/prove.c:24-27`.
///
/// The C keeps the clamped scalar unreduced; here it is reduced mod L, because dalek
/// 4.x scalars must be. Both are only ever multiplied into `B` and `H`, which have
/// order L, or used mod L in `s`, so every output byte is the same.
fn expand_key(seed: &[u8; 32]) -> ExpandedKey {
    let hash = sha512_secret(&[seed]);
    let mut clamped = Zeroizing::new([0u8; 32]);
    clamped.copy_from_slice(&hash[..32]);
    clamped[0] &= 248;
    clamped[31] &= 127;
    clamped[31] |= 64;
    let mut prefix = Zeroizing::new([0u8; 32]);
    prefix.copy_from_slice(&hash[32..]);
    ExpandedKey {
        scalar: Zeroizing::new(Scalar::from_bytes_mod_order(*clamped)),
        prefix,
    }
}

/// SHA-512 whose digest is secret: written straight into a zeroizing buffer.
fn sha512_secret(parts: &[&[u8]]) -> Zeroizing<[u8; 64]> {
    let mut hasher = Sha512::new();
    for part in parts {
        hasher.update(part);
    }
    let mut out = Zeroizing::new([0u8; 64]);
    hasher.finalize_into((&mut *out).into());
    out
}

fn sha512(parts: &[&[u8]]) -> [u8; 64] {
    let mut hasher = Sha512::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}

/// The VRF verification key of a 32-byte seed.
pub(crate) fn public_key(seed: &[u8; 32]) -> [u8; 32] {
    let key = expand_key(seed);
    EdwardsPoint::mul_base(&key.scalar).compress().to_bytes()
}

/// `cbits/vrf03/prove.c:12-72` and `cbits/vrf13_batchcompat/prove.c:75-137`.
pub(crate) fn prove(suite: Suite, seed: &[u8; 32], alpha: &[u8]) -> Transcript {
    let key = expand_key(seed);
    let x: &Scalar = &key.scalar;
    let pk = EdwardsPoint::mul_base(x).compress().to_bytes();

    let h = hash_to_curve(suite, &pk, alpha);
    let h_bytes = h.compress().to_bytes();
    let gamma = x * h;
    let gamma_bytes = gamma.compress().to_bytes();

    // k = SHA-512(prefix || H) mod L.
    let nonce_hash = sha512_secret(&[&*key.prefix, &h_bytes]);
    let k = Zeroizing::new(Scalar::from_bytes_mod_order_wide(&nonce_hash));
    let k: &Scalar = &k;
    let u = EdwardsPoint::mul_base(k).compress().to_bytes();
    let v = (k * h).compress().to_bytes();

    let challenge = challenge(suite, &pk, &h_bytes, &gamma_bytes, &u, &v);
    // s = k + c*x mod L (`cardano_sc25519_muladd`).
    let cx = Zeroizing::new(challenge_scalar(&challenge) * x);
    let cx: &Scalar = &cx;
    let response = k + cx;

    Transcript {
        gamma: gamma_bytes,
        u,
        v,
        challenge,
        response: response.to_bytes(),
        output: output(suite, &gamma),
    }
}

/// Decode `Gamma`, without judging the rest of the proof.
fn decode_gamma(bytes: &[u8; 32]) -> Result<EdwardsPoint, Reject> {
    CompressedEdwardsY(*bytes).decompress().ok_or(Reject::Gamma)
}

/// `proof_to_hash` for a draft-03 proof that is not being verified.
pub(crate) fn proof_to_hash_draft03(proof: &[u8; 80]) -> Result<[u8; 64], Reject> {
    let gamma = decode_gamma(field32(proof, 0))?;
    Ok(output(Suite::Draft03, &gamma))
}

/// `crypto_vrf_ietfdraft03_verify`, `cbits/vrf03/verify.c:43-120`.
pub(crate) fn verify_draft03(
    pk: &[u8; 32],
    proof: &[u8; 80],
    alpha: &[u8],
) -> Result<[u8; 64], Reject> {
    let suite = Suite::Draft03;
    let gamma = decode_gamma(field32(proof, 0))?;
    let mut c = [0u8; 16];
    c.copy_from_slice(&proof[32..48]);
    let s = Scalar::from_bytes_mod_order(*field32(proof, 48));
    let y = decode_public_key(pk)?;

    let h = hash_to_curve(suite, pk, alpha);
    let (u, v) = announcements(&y, &h, &gamma, &challenge_scalar(&c), &s);
    let expected = challenge(
        suite,
        pk,
        &h.compress().to_bytes(),
        &gamma.compress().to_bytes(),
        &u.compress().to_bytes(),
        &v.compress().to_bytes(),
    );
    if expected != c {
        return Err(Reject::Equation);
    }
    Ok(output(suite, &gamma))
}

/// `crypto_vrf_ietfdraft13_verify_batchcompat`,
/// `cbits/vrf13_batchcompat/verify.c:143-227`.
pub(crate) fn verify_draft13(
    pk: &[u8; 32],
    proof: &[u8; 128],
    alpha: &[u8],
) -> Result<[u8; 64], Reject> {
    let suite = Suite::Draft13BatchCompat;
    let gamma = decode_gamma(field32(proof, 0))?;
    let decode = |bytes: &[u8; 32]| {
        CompressedEdwardsY(*bytes)
            .decompress()
            .ok_or(Reject::Announcement)
    };
    let u_claimed = decode(field32(proof, 32))?;
    let v_claimed = decode(field32(proof, 64))?;
    let s = Option::<Scalar>::from(Scalar::from_canonical_bytes(*field32(proof, 96)))
        .ok_or(Reject::Response)?;
    let y = decode_public_key(pk)?;

    let h = hash_to_curve(suite, pk, alpha);
    let c = challenge(
        suite,
        pk,
        &h.compress().to_bytes(),
        &gamma.compress().to_bytes(),
        &u_claimed.compress().to_bytes(),
        &v_claimed.compress().to_bytes(),
    );
    let (u, v) = announcements(&y, &h, &gamma, &challenge_scalar(&c), &s);
    if u != u_claimed || v != v_claimed {
        return Err(Reject::Equation);
    }
    Ok(output(suite, &gamma))
}

/// `cardano_ge25519_has_small_order` + `cardano_ge25519_frombytes`
/// (`cbits/vrf03/verify.c:114-115`).
fn decode_public_key(pk: &[u8; 32]) -> Result<EdwardsPoint, Reject> {
    let y = CompressedEdwardsY(*pk)
        .decompress()
        .ok_or(Reject::PublicKey)?;
    if y.is_small_order() {
        return Err(Reject::PublicKey);
    }
    Ok(y)
}

/// `U = s*B - c*Y`, `V = s*H - c*Gamma` (`cbits/vrf03/verify.c:86-90`).
///
/// The *scalar* is negated, as in the C (`crypto_core_ed25519_scalar_negate`), not the
/// point. `Y` and `Gamma` may carry an 8-torsion component `T`, and
/// `(L - c)*T != c*(-T)` because `L*T != 0`: negating the point instead would change
/// which mixed-order proofs are accepted.
fn announcements(
    y: &EdwardsPoint,
    h: &EdwardsPoint,
    gamma: &EdwardsPoint,
    c: &Scalar,
    s: &Scalar,
) -> (EdwardsPoint, EdwardsPoint) {
    let minus_c = -c;
    (
        EdwardsPoint::vartime_double_scalar_mul_basepoint(&minus_c, y, s),
        EdwardsPoint::vartime_multiscalar_mul([minus_c, *s], [gamma, h]),
    )
}

/// The first 16 bytes of the Fiat-Shamir hash.
///
/// draft-03 (`cbits/vrf03/verify.c:95-102`) hashes `04 02 H Gamma U V`; draft-13
/// (`cbits/vrf13_batchcompat/verify.c:175-184`) adds `Y` in front and a `00` at the end.
fn challenge(
    suite: Suite,
    pk: &[u8; 32],
    h: &[u8; 32],
    gamma: &[u8; 32],
    u: &[u8; 32],
    v: &[u8; 32],
) -> [u8; 16] {
    let hash = match suite {
        Suite::Draft03 => sha512(&[&[SUITE, 0x02], h, gamma, u, v]),
        Suite::Draft13BatchCompat => sha512(&[&[SUITE, 0x02], pk, h, gamma, u, v, &[0x00]]),
    };
    let mut c = [0u8; 16];
    c.copy_from_slice(&hash[..16]);
    c
}

/// A 128-bit challenge is below L, so this never reduces.
fn challenge_scalar(c: &[u8; 16]) -> Scalar {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(c);
    Scalar::from_bytes_mod_order(bytes)
}

/// `beta = SHA-512(04 03 8*Gamma [00])`: `cbits/vrf03/verify.c:29-38`,
/// `cbits/vrf13_batchcompat/verify.c:34-44`.
fn output(suite: Suite, gamma: &EdwardsPoint) -> [u8; 64] {
    let gamma8 = gamma.mul_by_cofactor().compress().to_bytes();
    match suite {
        Suite::Draft03 => sha512(&[&[SUITE, 0x03], &gamma8]),
        Suite::Draft13BatchCompat => sha512(&[&[SUITE, 0x03], &gamma8, &[0x00]]),
    }
}

/// Hash `pk || alpha` to a point of order L.
fn hash_to_curve(suite: Suite, pk: &[u8; 32], alpha: &[u8]) -> EdwardsPoint {
    match suite {
        // `cbits/vrf03/verify.c:75-83`: SHA-512(04 01 Y alpha), first 32 bytes,
        // sign bit cleared.
        Suite::Draft03 => {
            let hash = sha512(&[&[SUITE, 0x01], pk, alpha]);
            let mut r = [0u8; 32];
            r.copy_from_slice(&hash[..32]);
            r[31] &= 0x7f;
            map_from_uniform(&r)
        }
        Suite::Draft13BatchCompat => map_from_hash(&expand_message_48(pk, alpha)),
    }
}

/// RFC 9380 `expand_message_xmd` with SHA-512 and a 48-byte result, which needs only
/// `b_0` and `b_1` (`cbits/private/core_h2c.c:69-116`).
fn expand_message_48(pk: &[u8; 32], alpha: &[u8]) -> [u8; 48] {
    let b0 = sha512(&[&[0u8; 128], pk, alpha, &[0, 48, 0], DST13_PRIME]);
    let b1 = sha512(&[&b0, &[1], DST13_PRIME]);
    let mut out = [0u8; 48];
    out.copy_from_slice(&b1[..48]);
    out
}

/// `cardano_ge25519_from_uniform` for an input with a clear sign bit
/// (`cbits/private/ed25519_ref10.c:2788-2812`).
///
/// `x_sign` is the input's top bit, which draft-03 always clears, so the *Edwards* `x`
/// is always made non-negative. Upstream dalek takes the sign from the hash instead;
/// that one line is what the retired 3.2.0 fork changed.
fn map_from_uniform(r: &[u8; 32]) -> EdwardsPoint {
    let (x, _) = elligator2(&Fe::from_bytes(r));
    montgomery_to_edwards(&x, 0)
}

/// `cardano_ge25519_from_hash` for a 48-byte big-endian input
/// (`cbits/private/ed25519_ref10.c:791-816, 2836-2858`).
///
/// Here it is the *Montgomery* `y` whose sign is fixed: `y_sign = notsquare ^ 1`.
fn map_from_hash(hash_be: &[u8; 48]) -> EdwardsPoint {
    let mut low = [0u8; 32];
    let mut high = [0u8; 32];
    for (i, byte) in hash_be.iter().rev().enumerate() {
        if i < 32 {
            low[i] = *byte;
        } else {
            high[i - 32] = *byte;
        }
    }
    // low + 2^256 * high, with 2^256 = 38 and bit 255 = 19 (mod p).
    let top_bit = low[31] >> 7;
    low[31] &= 0x7f;
    let r = Fe::from_bytes(&low)
        .add(&Fe::small(19 * u64::from(top_bit)))
        .add(&Fe::from_bytes(&high).mul(&Fe::small(38)));

    let (x, notsquare) = elligator2(&r);
    let (_, mut y) = curve_rhs(&x).sqrt();
    if y.is_negative() == notsquare {
        y = y.neg();
    }
    // `ge25519_mont_to_ed`: x_ed = sqrt(-A-2) * x / y.
    let x_ed = Fe::from_bytes(&field::SQRT_MINUS_486664)
        .mul(&x)
        .mul(&y.invert());
    montgomery_to_edwards(&x, u8::from(x_ed.is_negative()))
}

/// Birational map to Edwards with the given sign of `x`, then multiplication by 8.
fn montgomery_to_edwards(x: &Fe, sign: u8) -> EdwardsPoint {
    MontgomeryPoint(x.to_bytes())
        .to_edwards(sign)
        // Elligator2 always yields the abscissa of a curve point, never of a twist
        // point, and `to_edwards` fails only for the latter.
        .expect("Elligator2 output is on the curve")
        .mul_by_cofactor()
}

/// `ge25519_elligator2` (`cbits/private/ed25519_ref10.c:2750-2786`): the Montgomery
/// abscissa, and whether the first candidate was a non-square.
fn elligator2(r: &Fe) -> (Fe, bool) {
    let a = Fe::small(field::MONTGOMERY_A);
    let rr = r.square();
    // 1 + 2r^2 is never zero: -1/2 is not a square mod p.
    let x1 = a.neg().mul(&Fe::ONE.add(&rr.add(&rr)).invert());
    if curve_rhs(&x1).sqrt().0 {
        (x1, false)
    } else {
        (x1.neg().sub(&a), true)
    }
}

/// `x^3 + A*x^2 + x`.
fn curve_rhs(x: &Fe) -> Fe {
    x.add(&Fe::small(field::MONTGOMERY_A))
        .mul(x)
        .add(&Fe::ONE)
        .mul(x)
}

fn field32<const N: usize>(proof: &[u8; N], at: usize) -> &[u8; 32] {
    proof[at..]
        .first_chunk()
        .expect("proof fields are at fixed offsets inside the proof")
}

/// GF(2^255 - 19) for the Elligator map: a thin wrapper over `fiat-crypto`.
///
/// Every `Fe` is a "tight" (carried) element. Used on public inputs only.
mod field {
    use fiat_crypto::curve25519_64::*;

    pub(super) const MONTGOMERY_A: u64 = 486_662;

    /// sqrt(-1), `cardano_sqrtm1` (`cbits/private/fe_51/constants.h`).
    const SQRT_MINUS_ONE: [u8; 32] = [
        0xb0, 0xa0, 0x0e, 0x4a, 0x27, 0x1b, 0xee, 0xc4, 0x78, 0xe4, 0x2f, 0xad, 0x06, 0x18, 0x43,
        0x2f, 0xa7, 0xd7, 0xfb, 0x3d, 0x99, 0x00, 0x4d, 0x2b, 0x0b, 0xdf, 0xc1, 0x4f, 0x80, 0x24,
        0x83, 0x2b,
    ];

    /// sqrt(-486664), `cardano_ed25519_sqrtam2` (same file). The choice of root matters.
    pub(super) const SQRT_MINUS_486664: [u8; 32] = [
        0x06, 0x7e, 0x45, 0xff, 0xaa, 0x04, 0x6e, 0xcc, 0x82, 0x1a, 0x7d, 0x4b, 0xd1, 0xd3, 0xa1,
        0xc5, 0x7e, 0x4f, 0xfc, 0x03, 0xdc, 0x08, 0x7b, 0xd2, 0xbb, 0x06, 0xa0, 0x60, 0xf4, 0xed,
        0x26, 0x0f,
    ];

    #[derive(Clone, Copy)]
    pub(super) struct Fe(fiat_25519_tight_field_element);

    const ZERO: fiat_25519_tight_field_element = fiat_25519_tight_field_element([0; 5]);
    const LOOSE_ZERO: fiat_25519_loose_field_element = fiat_25519_loose_field_element([0; 5]);

    impl Fe {
        pub(super) const ONE: Fe = Fe::small(1);

        /// A constant below 2^51.
        pub(super) const fn small(n: u64) -> Fe {
            Fe(fiat_25519_tight_field_element([n, 0, 0, 0, 0]))
        }

        /// Little-endian; bit 255 must be clear. Values in `p..2^255` are reduced.
        pub(super) fn from_bytes(bytes: &[u8; 32]) -> Fe {
            debug_assert_eq!(bytes[31] >> 7, 0);
            let mut out = ZERO;
            fiat_25519_from_bytes(&mut out, bytes);
            Fe(out)
        }

        /// The canonical little-endian encoding.
        pub(super) fn to_bytes(self) -> [u8; 32] {
            let mut out = [0u8; 32];
            fiat_25519_to_bytes(&mut out, &self.0);
            out
        }

        fn loose(&self) -> fiat_25519_loose_field_element {
            let mut out = LOOSE_ZERO;
            fiat_25519_relax(&mut out, &self.0);
            out
        }

        fn carry(loose: &fiat_25519_loose_field_element) -> Fe {
            let mut out = ZERO;
            fiat_25519_carry(&mut out, loose);
            Fe(out)
        }

        pub(super) fn add(&self, rhs: &Fe) -> Fe {
            let mut out = LOOSE_ZERO;
            fiat_25519_add(&mut out, &self.0, &rhs.0);
            Fe::carry(&out)
        }

        pub(super) fn sub(&self, rhs: &Fe) -> Fe {
            let mut out = LOOSE_ZERO;
            fiat_25519_sub(&mut out, &self.0, &rhs.0);
            Fe::carry(&out)
        }

        pub(super) fn neg(&self) -> Fe {
            let mut out = LOOSE_ZERO;
            fiat_25519_opp(&mut out, &self.0);
            Fe::carry(&out)
        }

        pub(super) fn mul(&self, rhs: &Fe) -> Fe {
            let mut out = ZERO;
            fiat_25519_carry_mul(&mut out, &self.loose(), &rhs.loose());
            Fe(out)
        }

        pub(super) fn square(&self) -> Fe {
            self.square_times(1)
        }

        /// `self^(2^n)`.
        fn square_times(&self, n: usize) -> Fe {
            let mut out = *self;
            for _ in 0..n {
                let loose = out.loose();
                fiat_25519_carry_square(&mut out.0, &loose);
            }
            out
        }

        /// `(self^(2^250 - 1), self^11)`, the shared part of both exponent chains.
        fn pow_2_250_minus_1(&self) -> (Fe, Fe) {
            let z2 = self.square();
            let z9 = z2.square_times(2).mul(self);
            let z11 = z9.mul(&z2);
            let e5 = z11.square().mul(&z9);
            let e10 = e5.square_times(5).mul(&e5);
            let e20 = e10.square_times(10).mul(&e10);
            let e40 = e20.square_times(20).mul(&e20);
            let e50 = e40.square_times(10).mul(&e10);
            let e100 = e50.square_times(50).mul(&e50);
            let e200 = e100.square_times(100).mul(&e100);
            (e200.square_times(50).mul(&e50), z11)
        }

        /// `self^(p - 2)`; zero maps to zero.
        pub(super) fn invert(&self) -> Fe {
            let (e250, z11) = self.pow_2_250_minus_1();
            e250.square_times(5).mul(&z11)
        }

        /// `(true, root)` if `self` is a square (zero included), else `(false, _)`.
        /// Which of the two roots is returned is unspecified.
        pub(super) fn sqrt(&self) -> (bool, Fe) {
            // self^((p + 3) / 8) = self * self^(2^252 - 3)
            let root = self
                .pow_2_250_minus_1()
                .0
                .square_times(2)
                .mul(self)
                .mul(self);
            let square = root.square();
            if square.to_bytes() == self.to_bytes() {
                (true, root)
            } else {
                let is_square = square.to_bytes() == self.neg().to_bytes();
                (is_square, root.mul(&Fe::from_bytes(&SQRT_MINUS_ONE)))
            }
        }

        /// The low bit of the canonical encoding.
        pub(super) fn is_negative(&self) -> bool {
            self.to_bytes()[0] & 1 == 1
        }
    }
}
