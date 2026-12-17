//! `BoundedRatio` (`UnitInterval`, `NonNegativeInterval`) terms below and from decoder version 12.
//!
//! cardano-ledger `95b369053fd32422695a81fb7d5289d6dd35eee2`, `Cardano/Ledger/BaseTypes.hs`:
//!
//! ```haskell
//! decCBOR = ifDecoderVersionAtLeast (natVersion @12)
//!   ( do r <- decodeIntegralRational @a      -- assertTag 30, decodeList (decCBOR @Word64)
//!        case boundRational r of Nothing -> cborError ...; Just u -> pure u )
//!   (fromPlainDecoder fromCBOR)
//! -- fromCBOR: r <- Plain.decodeRationalWithTag; boundRational r
//! -- Plain.decodeRationalWithTag: assertTag 30; decodeCollectionWithLen decodeListLenOrIndef
//! --   decodeInteger; [n, d] -> when (d == 0) fail; pure (n % d)
//! ```
//!
//! So below version 12 (Shelley..Conway) the terms are `Integer`s: `[-1, -2]` is 1/2 and a bignum
//! pair is accepted when it reduces into `Word64`; from 12 (Dijkstra) they are `Word64`s.
//! `boundRational` then refuses a value outside `Word64` or outside the type's range.
//!
//! Every case goes through a whole transaction (the pool registration margin, a Shelley-family
//! parameter update, a Conway `ParameterChange`) and a whole block, never `read_rational` alone.

use dugite_serialization::{decode_block, decode_block_minimal, decode_transaction};

fn load_vector(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/test_vectors/{}.hex",
        env!("CARGO_MANIFEST_DIR"),
        name
    );
    hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap()
}

/// CBOR integer (major 0 / 1) of any size that fits an `i64` magnitude.
fn int(v: i64) -> Vec<u8> {
    let (major, m) = if v >= 0 {
        (0x00u8, v as u64)
    } else {
        (0x20u8, (-1 - v) as u64)
    };
    let mut o = vec![];
    match m {
        0..=23 => o.push(major | m as u8),
        24..=0xff => o.extend([major | 24, m as u8]),
        0x100..=0xffff => {
            o.push(major | 25);
            o.extend((m as u16).to_be_bytes());
        }
        0x1_0000..=0xffff_ffff => {
            o.push(major | 26);
            o.extend((m as u32).to_be_bytes());
        }
        _ => {
            o.push(major | 27);
            o.extend(m.to_be_bytes());
        }
    }
    o
}

/// `2^n` as a tag-2 bignum with a definite mantissa.
fn pow2(n: u32) -> Vec<u8> {
    let bytes = (n / 8) as usize + 1;
    let mut mant = vec![0u8; bytes];
    mant[0] = 1 << (n % 8);
    let mut o = vec![0xc2, 0x40 + bytes as u8];
    o.extend(mant);
    o
}

/// `#6.30([n, d])` over two pre-encoded terms.
fn ratio(n: &[u8], d: &[u8]) -> Vec<u8> {
    let mut r = vec![0xd8, 0x1e, 0x82];
    r.extend_from_slice(n);
    r.extend_from_slice(d);
    r
}

fn cbor_bytes(b: &[u8]) -> Vec<u8> {
    let mut v = vec![0x58, b.len() as u8];
    v.extend_from_slice(b);
    v
}

/// Pool registration certificate with the given margin item, in a transaction body
/// `{0: [], 1: [], 2: 0, 3: 0, 4: [cert]}`.
fn body_with_margin(margin: &[u8]) -> Vec<u8> {
    let mut cert = vec![0x8a, 0x03];
    cert.extend(cbor_bytes(&[0x11; 28])); // operator
    cert.extend(cbor_bytes(&[0x22; 32])); // vrf
    cert.extend([0x00, 0x00]); // pledge, cost
    cert.extend_from_slice(margin);
    cert.extend(cbor_bytes(&{
        let mut a = vec![0xe0];
        a.extend([0x33; 28]);
        a
    })); // reward account
    cert.extend([0x80, 0x80, 0xf6]); // owners, relays, metadata
    let mut b = vec![
        0xa5, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0x03, 0x00, 0x04, 0x81,
    ];
    b.extend(cert);
    b
}

/// Shelley-family update `{0: [], 1: [], 2: 0, 3: 0, 6: [{genesis28: {key: ratio}}, 0]}`.
fn body_with_ppu(key: u8, value: &[u8]) -> Vec<u8> {
    let mut b = vec![
        0xa5, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0x03, 0x00, 0x06, 0x82, 0xa1,
    ];
    b.extend(cbor_bytes(&[0x44; 28]));
    b.extend([0xa1, key]);
    b.extend_from_slice(value);
    b.push(0x00); // epoch
    b
}

/// Conway `ParameterChange` proposal `{... 20: [[0, reward, [0, null, {key: ratio}, null], anchor]]}`.
fn body_with_parameter_change(key: u8, value: &[u8]) -> Vec<u8> {
    let mut proposal = vec![0x84, 0x00];
    proposal.extend(cbor_bytes(&{
        let mut a = vec![0xe0];
        a.extend([0x55; 28]);
        a
    }));
    proposal.extend([0x84, 0x00, 0xf6, 0xa1]);
    proposal.extend(int(i64::from(key)));
    proposal.extend_from_slice(value);
    proposal.push(0xf6); // no guardrail policy
    proposal.extend([0x82, 0x60]); // anchor [url "", hash]
    proposal.extend(cbor_bytes(&[0x66; 32]));
    let mut b = vec![0xa4, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0x14, 0x81];
    b.extend(proposal);
    b
}

fn standalone(era_id: u16, body: &[u8]) -> Vec<u8> {
    let (head, tail): (u8, &[u8]) = match era_id {
        1..=3 => (0x83, &[0xa0, 0xf6]),
        4..=6 => (0x84, &[0xa0, 0xf5, 0xf6]),
        7 => (0x83, &[0xa0, 0xf6]),
        _ => unreachable!(),
    };
    let mut t = vec![head];
    t.extend_from_slice(body);
    t.extend_from_slice(tail);
    t
}

fn block(vector: &str, body: &[u8]) -> Vec<u8> {
    let full = load_vector(vector);
    let mut d = minicbor::Decoder::new(&full);
    d.array().unwrap();
    let era = d.u64().unwrap();
    let n = d.array().unwrap().unwrap();
    let hs = d.position();
    d.skip().unwrap();
    let mut blk = vec![0x82, era as u8, 0x80 + n as u8];
    blk.extend_from_slice(&full[hs..d.position()]);
    blk.push(0x81);
    blk.extend_from_slice(body);
    blk.extend([0x81, 0xa0, 0xa0]);
    if n == 5 {
        blk.push(0x80);
    }
    blk
}

/// (HFC tx era id, block vector or "" for none)
const PRE_DIJKSTRA: &[(u16, &str)] =
    &[(1, "shelley"), (4, "alonzo"), (5, "babbage"), (6, "conway")];

/// Decode `body` as a transaction in `era_id` and, when a vector is given, as a block, expecting
/// the same verdict on every path.
fn verdict(era_id: u16, vector: &str, body: &[u8]) -> bool {
    let tx = decode_transaction(era_id, &standalone(era_id, body)).is_ok();
    if vector.is_empty() {
        return tx;
    }
    let blk = block(vector, body);
    let full = decode_block(&blk).is_ok();
    let minimal = decode_block_minimal(&blk).is_ok();
    assert_eq!(tx, full, "era {era_id}: tx and decode_block disagree");
    // minimal mode skips the witness set only, bodies are read in full
    assert_eq!(full, minimal, "era {era_id}: block modes disagree");
    tx
}

#[test]
fn integer_terms_are_read_below_decoder_version_12() {
    // (label, ratio, accepted below 12, accepted at 12)
    let cases: Vec<(&str, Vec<u8>, bool, bool)> = vec![
        ("plain 1/2", ratio(&int(1), &int(2)), true, true),
        ("non-reduced 9/18", ratio(&int(9), &int(18)), true, true),
        ("zero 0/5", ratio(&int(0), &int(5)), true, true),
        ("[-1, -2] is 1/2", ratio(&int(-1), &int(-2)), true, false),
        ("[0, -5] is 0/1", ratio(&int(0), &int(-5)), true, false),
        ("[1, -2] is -1/2", ratio(&int(1), &int(-2)), false, false),
        ("[-1, 2] is -1/2", ratio(&int(-1), &int(2)), false, false),
        ("zero denominator", ratio(&int(1), &int(0)), false, false),
        (
            "bignum 2^65 / 2^66 reduces to 1/2",
            ratio(&pow2(65), &pow2(66)),
            true,
            false,
        ),
        (
            "numerator 2^64 does not fit Word64",
            ratio(&pow2(64), &int(1)),
            false,
            false,
        ),
        (
            "denominator 2^64 does not fit Word64",
            ratio(&int(1), &pow2(64)),
            false,
            false,
        ),
        (
            "indefinite bignum mantissa (cborg reads definite only)",
            ratio(&[0xc2, 0x5f, 0x41, 0x01, 0xff], &int(2)),
            false,
            false,
        ),
        (
            "bignum behind a wide tag head (cborg reads 0xc2/0xc3 only)",
            ratio(&[0xd8, 0x02, 0x41, 0x01], &int(2)),
            false,
            false,
        ),
        (
            "indefinite pair",
            [&[0xd8, 0x1e, 0x9f][..], &int(1), &int(2), &[0xff]].concat(),
            true,
            true,
        ),
        (
            "three terms",
            [&[0xd8, 0x1e, 0x83][..], &int(1), &int(2), &int(3)].concat(),
            false,
            false,
        ),
        (
            "no tag",
            [&[0x82][..], &int(1), &int(2)].concat(),
            false,
            false,
        ),
    ];
    for (label, r, below, at12) in cases {
        // pool margin: a UnitInterval, in every era whose tx carries a registration
        for &(era_id, vector) in PRE_DIJKSTRA {
            let got = verdict(era_id, vector, &body_with_margin(&r));
            assert_eq!(got, below, "{label}: pool margin, era {era_id}");
        }
        let got = decode_transaction(7, &standalone(7, &body_with_margin(&r))).is_ok();
        assert_eq!(got, at12, "{label}: pool margin, Dijkstra");
    }
}

#[test]
fn the_unit_interval_range_is_enforced_and_the_non_negative_one_is_not() {
    let above_one = ratio(&int(3), &int(2));
    let one = ratio(&int(5), &int(5));
    let big = ratio(&int(1_000_000), &int(1));
    for &(era_id, vector) in PRE_DIJKSTRA {
        // margin and rho are UnitIntervals
        assert!(
            !verdict(era_id, vector, &body_with_margin(&above_one)),
            "{era_id}"
        );
        assert!(verdict(era_id, vector, &body_with_margin(&one)), "{era_id}");
    }
    for &(era_id, vector) in &PRE_DIJKSTRA[..3] {
        // Shelley-family update: a0 (9) NonNegativeInterval, rho (10) / tau (11) UnitInterval
        assert!(
            verdict(era_id, vector, &body_with_ppu(9, &big)),
            "a0 {era_id}"
        );
        assert!(
            !verdict(era_id, vector, &body_with_ppu(10, &above_one)),
            "rho {era_id}"
        );
        assert!(
            !verdict(era_id, vector, &body_with_ppu(11, &above_one)),
            "tau {era_id}"
        );
        assert!(
            verdict(era_id, vector, &body_with_ppu(11, &one)),
            "tau {era_id}"
        );
        // negative and bignum terms reach the parameter update too
        assert!(verdict(
            era_id,
            vector,
            &body_with_ppu(9, &ratio(&int(-3), &int(-2)))
        ));
        assert!(!verdict(
            era_id,
            vector,
            &body_with_ppu(9, &ratio(&int(3), &int(-2)))
        ));
    }
    for era_id in [6u16, 7] {
        let at = |key: u8, v: &[u8]| {
            decode_transaction(
                era_id,
                &standalone(era_id, &body_with_parameter_change(key, v)),
            )
            .is_ok()
        };
        assert!(at(9, &big), "a0 era {era_id}");
        assert!(!at(10, &above_one), "rho era {era_id}");
        assert!(at(10, &one), "rho era {era_id}");
        assert!(
            at(33, &big),
            "min_fee_ref_script_cost_per_byte era {era_id}"
        );
        assert!(!at(11, &ratio(&int(1), &int(-2))), "tau era {era_id}");
    }
    // Conway reads Integer terms, Dijkstra Word64 terms
    let neg = ratio(&int(-1), &int(-2));
    let conway = decode_transaction(6, &standalone(6, &body_with_parameter_change(10, &neg)));
    assert!(conway.is_ok(), "Conway parameter change with [-1, -2]");
    let dijkstra = decode_transaction(7, &standalone(7, &body_with_parameter_change(10, &neg)));
    assert!(dijkstra.is_err(), "Dijkstra reads Word64 terms");
}

/// The cbor-dataset samples of the Conway `unit_interval` / `nonnegative_interval` rules that
/// the rule-level decoders (the node-diversity `cbor-decoding` runner's entry points) refused.
/// Each is the dataset's `*.input.cbor` and the reference's re-encoding.
#[cfg(feature = "conformance-rules")]
#[test]
fn the_dataset_bignum_and_negative_samples_decode_and_reduce() {
    use dugite_serialization::decode::rules;
    // unit_interval/manual-valid/bignum-ratio-reduces-in-range: 2^65 / 2^66, expected d81e820102
    let bignum = hex::decode("d81e82c249020000000000000000c249040000000000000000").unwrap();
    let r = rules::unit_interval(&bignum).expect("2^65/2^66 reduces to 1/2");
    assert_eq!((r.numerator, r.denominator), (1, 2));
    let r = rules::nonnegative_interval(&bignum).expect("nonnegative_interval, same sample");
    assert_eq!((r.numerator, r.denominator), (1, 2));
    // [-1, -2] is 1/2
    let negative = hex::decode("d81e822021").unwrap();
    let r = rules::unit_interval(&negative).expect("[-1, -2] is 1/2");
    assert_eq!((r.numerator, r.denominator), (1, 2));
    // [1, -2] is -1/2: outside Word64, so outside every BoundedRatio
    assert!(rules::unit_interval(&hex::decode("d81e820121").unwrap()).is_err());
    assert!(rules::nonnegative_interval(&hex::decode("d81e820121").unwrap()).is_err());
    // above one: refused as a UnitInterval, fine as a NonNegativeInterval
    let above = hex::decode("d81e820302").unwrap();
    assert!(rules::unit_interval(&above).is_err());
    assert_eq!(rules::nonnegative_interval(&above).unwrap().numerator, 3);
    // from decoder version 12 the terms are Word64s: both samples are refused
    use dugite_primitives::era::Era;
    rules::with_era(Era::Dijkstra, || {
        assert!(rules::unit_interval(&bignum).is_err());
        assert!(rules::unit_interval(&negative).is_err());
        assert!(rules::unit_interval(&hex::decode("d81e820102").unwrap()).is_ok());
    });
}

/// A tag-2 bignum over `mantissa` (big-endian, definite, up to 64 KiB).
fn bignum(mantissa: &[u8]) -> Vec<u8> {
    let mut o = vec![0xc2, 0x59];
    o.extend((mantissa.len() as u16).to_be_bytes());
    o.extend_from_slice(mantissa);
    o
}

fn bignum_of(v: &num_bigint::BigUint) -> Vec<u8> {
    bignum(&v.to_bytes_be())
}

/// `(F(n), F(n+1))` by fast doubling.
fn fib_pair(n: u64) -> (num_bigint::BigUint, num_bigint::BigUint) {
    use num_bigint::BigUint;
    if n == 0 {
        return (BigUint::from(0u8), BigUint::from(1u8));
    }
    let (a, b) = fib_pair(n / 2);
    let c = &a * (&b * 2u8 - &a);
    let d = &a * &a + &b * &b;
    if n.is_multiple_of(2) {
        (c, d)
    } else {
        (d.clone(), c + d)
    }
}

/// Consecutive Fibonacci terms are the worst case for Euclid (every quotient is 1) and their
/// reduced form is nowhere near Word64. With `mantissa_bytes` bytes each, an uncapped gcd does
/// one big remainder per bit: quadratic work on attacker-sized input.
fn fibonacci_ratio(mantissa_bytes: u64) -> Vec<u8> {
    let n = mantissa_bytes * 8 * 1_000 / 694; // F(n) has about 0.694 n bits
    let (a, b) = fib_pair(n);
    assert!(b.to_bytes_be().len() as u64 >= mantissa_bytes - 8);
    ratio(&bignum_of(&b), &bignum_of(&a))
}

/// A reduced pair that FITS Word64 and is Euclid's worst case there (`F92 / F93`, 92 steps),
/// scaled by a multi-kilobyte common factor `g`: Haskell reduces it to `F92 / F93` and accepts.
/// The step cap (128, `MAX_WORD64_EUCLID_STEPS`) must not refuse it.
fn scaled_worst_word64_pair(g_bytes: usize) -> Vec<u8> {
    use num_bigint::BigUint;
    let g = BigUint::from_bytes_be(
        &(0..g_bytes as u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8 | 1)
            .collect::<Vec<u8>>(),
    );
    let f93 = BigUint::from(12_200_160_415_121_876_738u64);
    let f92 = BigUint::from(7_540_113_804_746_346_429u64);
    ratio(&bignum_of(&(&g * f92)), &bignum_of(&(&g * f93)))
}

/// How long each decode in `multi_kilobyte_bignum_terms_reduce_or_fail_quickly` may take: a
/// hang guard (a single cap, not a ratio), so CPU load on the host cannot fail it.
///
/// The runaway it exists to catch: reducing a Fibonacci pair without the Euclid step cap
/// (`MAX_WORD64_EUCLID_STEPS`), one big remainder per bit of the terms. Uncapped, the 40 KB
/// pair does not finish within this guard; the 7 KB pair takes 4.5 s, which it does not
/// catch. That the capped work is close to the accepted worst case's is checked by counting,
/// in `src/decode/reader.rs`. Measured, debug build: every decode here under 0.15 s idle and
/// at most 1.8 s under 36 CPU burners (load 46-58).
const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(30);

/// Runs `f` on its own thread; fails the test if it does not finish within [`HANG_GUARD`].
fn within_hang_guard<R: Send + 'static>(what: &str, f: impl FnOnce() -> R + Send + 'static) -> R {
    use std::sync::mpsc::{self, RecvTimeoutError};
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        let r = f();
        let _ = done.send((r, started.elapsed()));
    });
    match finished.recv_timeout(HANG_GUARD) {
        Ok((r, took)) => {
            eprintln!("{what}: decoded in {took:?}");
            r
        }
        Err(RecvTimeoutError::Timeout) => {
            panic!("{what}: did not finish within the {HANG_GUARD:?} hang guard")
        }
        Err(RecvTimeoutError::Disconnected) => panic!("{what}: the decode thread panicked"),
    }
}

/// Decodes `term` as a pool registration's margin, in a whole transaction or a whole block.
fn decode_ratio(term: &[u8], via_block: bool) -> Result<(), String> {
    let body = body_with_margin(term);
    if via_block {
        decode_block(&block("conway", &body))
            .map(drop)
            .map_err(|e| e.to_string())
    } else {
        decode_transaction(6, &standalone(6, &body))
            .map(drop)
            .map_err(|e| e.to_string())
    }
}

#[test]
fn multi_kilobyte_bignum_terms_reduce_or_fail_quickly() {
    // 3K / 5K reduces to 3/5; 2^8000 / 2^8000 to 1; g*F92 / g*F93 to F92 / F93: all fit Word64.
    let k: Vec<u8> = (0..7000u32)
        .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8 | 1)
        .collect();
    let accepted = [
        (
            "3K/5K",
            ratio(&bignum(&mul_small(&k, 3)), &bignum(&mul_small(&k, 5))),
        ),
        ("2^8000/2^8000", {
            let mut m = vec![0u8; 1001];
            m[0] = 1;
            ratio(&bignum(&m), &bignum(&m))
        }),
        ("7KB g * F92/F93", scaled_worst_word64_pair(7000)),
        ("40KB g * F92/F93", scaled_worst_word64_pair(40_000)),
    ];
    for (label, term) in accepted {
        within_hang_guard(label, move || decode_ratio(&term, false))
            .unwrap_or_else(|e| panic!("{label}: {e}"));
    }
    // Fibonacci terms: ~7 KB each at transaction scale, ~40 KB each through a block. Each
    // is refused with a short error, and the same-size accepted worst case, g * F92/F93,
    // still decodes. That the refusal is cheap (the Euclid step cap) is checked by counting
    // the big-remainder work against that accepted pair, in `src/decode/reader.rs`
    // (`multi_kilobyte_fibonacci_ratio_work_is_capped_near_the_accepted_worst_case`): the
    // counter is compiled into the crate's own unit tests only.
    for (label, bytes, via_block) in [("7KB", 7000u64, false), ("40KB", 40_000, true)] {
        let worst = scaled_worst_word64_pair(bytes as usize);
        within_hang_guard(&format!("{label} g * F92/F93"), move || {
            decode_ratio(&worst, via_block)
        })
        .unwrap_or_else(|e| panic!("{label} g * F92/F93: {e}"));
        let fibonacci = fibonacci_ratio(bytes);
        let msg = within_hang_guard(&format!("{label} Fibonacci"), move || {
            decode_ratio(&fibonacci, via_block)
        })
        .expect_err("a Fibonacci pair does not reduce into Word64");
        assert!(msg.len() < 300, "{label}: error is {} bytes", msg.len());
    }
}

/// `a * k` over big-endian bytes for a small `a`.
fn mul_small(k: &[u8], a: u8) -> Vec<u8> {
    let mut out = vec![0u8; k.len() + 1];
    let mut carry = 0u16;
    for (i, b) in k.iter().enumerate().rev() {
        let v = u16::from(*b) * u16::from(a) + carry;
        out[i + 1] = v as u8;
        carry = v >> 8;
    }
    out[0] = carry as u8;
    out
}
