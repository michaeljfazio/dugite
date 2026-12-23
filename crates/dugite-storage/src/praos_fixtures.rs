//! Test support: REAL, decodable Conway blocks that differ in exactly the fields
//! `comparePraos` reads.
//!
//! Restart recovery decodes stored blocks (`decode_block_minimal`) and orders
//! equal-length tips by their VRF output and opcert counter, so a test of that
//! path needs blocks the decoder accepts. The base is the real preview Conway
//! block the serialization crate's test vectors hold; a variant overwrites
//! fixed-width byte strings in place (parent hash, issuer key, VRF output, body
//! hash), which keeps every CBOR length and re-derives the header hash from the
//! changed header bytes.

use dugite_primitives::hash::Hash32;

/// A stored block: what `VolatileDB::add_block` takes.
#[derive(Clone)]
pub(crate) struct Fixture {
    pub hash: Hash32,
    pub slot: u64,
    pub block_no: u64,
    pub cbor: Vec<u8>,
    pub vrf: Vec<u8>,
}

fn hex_decode(s: &str) -> Vec<u8> {
    let s = s.trim();
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

/// The real Conway block's CBOR.
pub(crate) fn base_cbor() -> Vec<u8> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../dugite-serialization/tests/test_vectors/conway.hex"
    );
    hex_decode(&std::fs::read_to_string(path).expect("conway test vector"))
}

fn replace_first(cbor: &mut [u8], from: &[u8], to: &[u8]) {
    assert_eq!(from.len(), to.len());
    let at = cbor
        .windows(from.len())
        .position(|w| w == from)
        .expect("field bytes present in the block");
    cbor[at..at + from.len()].copy_from_slice(to);
}

/// A variant of the base block.
///
/// - `parent`: the block's parent hash.
/// - `pool`: a different issuer key (a different pool) when it differs from 0.
/// - `vrf_first`: the first byte of the VRF output (lower sorts first).
/// - `body_tweak`: changes the body hash only, so two variants with the same
///   other arguments are distinct blocks that tie on every Praos key.
pub(crate) fn variant(parent: Hash32, pool: u8, vrf_first: u8, body_tweak: u8) -> Fixture {
    let base = base_cbor();
    let b = dugite_serialization::decode_block_minimal(&base).expect("base decodes");
    let h = &b.header;
    let mut cbor = base.clone();

    replace_first(&mut cbor, h.prev_hash.as_bytes(), parent.as_bytes());
    if pool != 0 {
        let mut issuer = h.issuer_vkey.clone();
        issuer[0] ^= pool;
        replace_first(&mut cbor, &h.issuer_vkey, &issuer);
    }
    let mut vrf = h.vrf_result.output.clone();
    vrf[0] = vrf_first;
    replace_first(&mut cbor, &h.vrf_result.output, &vrf);
    let mut body_hash = h.body_hash.as_bytes().to_vec();
    body_hash[0] ^= body_tweak;
    replace_first(&mut cbor, h.body_hash.as_bytes(), &body_hash);

    let d = dugite_serialization::decode_block_minimal(&cbor).expect("variant decodes");
    assert_eq!(
        d.header.vrf_result.output, vrf,
        "the VRF output is the one set"
    );
    assert_eq!(d.header.prev_hash, parent);
    Fixture {
        hash: d.header.header_hash,
        slot: d.header.slot.0,
        block_no: d.header.block_number.0,
        cbor,
        vrf,
    }
}

/// Two blocks of one height and parent from different pools: the first has the
/// LOWER VRF output and the LARGER hash. On a full tie Haskell's enumeration
/// order takes the smaller hash, so the lower VRF block is selected only if the
/// stored CBOR is decoded and the VRF outputs compared. Returns
/// `(lower_vrf, higher_vrf)`.
pub(crate) fn lower_vrf_with_larger_hash(parent: Hash32) -> (Fixture, Fixture) {
    let high = variant(parent, 1, 0xF0, 0);
    for tweak in 0..=255u8 {
        let low = variant(parent, 2, 0x10, tweak);
        if low.hash > high.hash {
            return (low, high);
        }
    }
    panic!("no variant with a larger hash found");
}

/// Everything `comparePraos` reads from a header, the era of the ENVELOPE, and
/// the protocol version the header STATES, which the producer picks freely.
#[derive(Clone, Copy)]
pub(crate) struct Spec {
    pub parent: Hash32,
    /// Slot and block number are written as four-byte integers, like the base
    /// block's, so both must be at least 65536 to stay canonical.
    pub slot: u32,
    pub block_no: u32,
    pub pool: u8,
    pub vrf_first: u8,
    /// The major protocol version stated in the header (0 to 23).
    pub major: u8,
}

/// The real block of `era`'s test vector, rewritten to `spec`. The envelope's era
/// tag is left alone, whatever `spec.major` says.
pub(crate) fn restated(era: dugite_primitives::era::Era, spec: Spec) -> Fixture {
    use dugite_primitives::era::Era;
    let name = match era {
        Era::Babbage => "babbage",
        Era::Conway => "conway",
        other => panic!("no Praos test vector for {other:?}"),
    };
    let path = format!(
        "{}/../dugite-serialization/tests/test_vectors/{name}.hex",
        env!("CARGO_MANIFEST_DIR")
    );
    let mut cbor = hex_decode(&std::fs::read_to_string(path).expect("test vector"));
    let base = dugite_serialization::decode_block_minimal(&cbor).expect("base decodes");
    let h = &base.header;

    // [era, [[[block_no, slot, prev_hash, ...
    assert_eq!(
        &cbor[2..5],
        [0x85, 0x82, 0x8a],
        "block, header, header body"
    );
    assert!(spec.slot >= 65536 && spec.block_no >= 65536 && spec.major < 24);
    let mut numbers = vec![0x1a];
    numbers.extend(spec.block_no.to_be_bytes());
    numbers.push(0x1a);
    numbers.extend(spec.slot.to_be_bytes());
    let prev_at = cbor
        .windows(32)
        .position(|w| w == h.prev_hash.as_bytes())
        .expect("prev hash present");
    // The two integers end where the prev hash's two-byte head starts.
    cbor.splice(5..prev_at - 2, numbers);

    replace_first(&mut cbor, h.prev_hash.as_bytes(), spec.parent.as_bytes());
    let mut issuer = h.issuer_vkey.clone();
    issuer[0] ^= spec.pool;
    replace_first(&mut cbor, &h.issuer_vkey, &issuer);
    let mut vrf = h.vrf_result.output.clone();
    vrf[0] = spec.vrf_first;
    replace_first(&mut cbor, &h.vrf_result.output, &vrf);

    // The protocol version pair follows the operational certificate's signature.
    let sigma = &h.operational_cert.sigma;
    let version_at = cbor
        .windows(sigma.len())
        .position(|w| w == sigma.as_slice())
        .expect("opcert signature present")
        + sigma.len();
    assert_eq!(
        &cbor[version_at..version_at + 2],
        [0x82, h.protocol_version.major as u8]
    );
    cbor[version_at + 1] = spec.major;

    let d = dugite_serialization::decode_block_minimal(&cbor).expect("rewritten block decodes");
    assert_eq!(d.era, era, "the envelope's era");
    assert_eq!(d.header.protocol_version.major, u64::from(spec.major));
    assert_eq!(d.header.slot.0, u64::from(spec.slot));
    assert_eq!(d.header.block_number.0, u64::from(spec.block_no));
    assert_eq!(d.header.prev_hash, spec.parent);
    Fixture {
        hash: d.header.header_hash,
        slot: d.header.slot.0,
        block_no: d.header.block_number.0,
        cbor,
        vrf,
    }
}

/// The real Conway block with another block number and at slot 113 (both written
/// in the same width, so every CBOR length stays). Its own slot is above 100
/// million, and an ImmutableDB would begin with the empty chunks of all slots before it.
pub(crate) fn numbered(block_no: u32) -> Fixture {
    let base = dugite_serialization::decode_block_minimal(&base_cbor()).expect("base decodes");
    numbered_after(block_no, base.header.prev_hash)
}

/// As [`numbered`], with `parent` as the previous hash. An ImmutableDB sets its
/// last chunk aside at open if the first block in it does not name the last block
/// of the chunk before, so a stored block has to name the one it follows.
pub(crate) fn numbered_after(block_no: u32, parent: Hash32) -> Fixture {
    numbered_at(block_no, 113, parent)
}

/// As [`numbered_after`], in the slot `slot`: blocks made so follow each other as the
/// check of the last chunk at every open wants it. Without a parent (the zero hash) it
/// is the first block of a chain, whose previous hash is null.
pub(crate) fn numbered_at(block_no: u32, slot: u32, parent: Hash32) -> Fixture {
    let mut cbor = base_cbor();
    let b = dugite_serialization::decode_block_minimal(&cbor).expect("base decodes");
    if parent == Hash32::ZERO {
        let head = [&[0x58, 0x20], &b.header.prev_hash.as_bytes()[..]].concat();
        let at = cbor.windows(34).position(|w| w == head).expect("prev hash");
        cbor.splice(at..at + 34, [0xf6]);
    } else {
        replace_first(&mut cbor, b.header.prev_hash.as_bytes(), parent.as_bytes());
    }
    let field = |n: u32| {
        let mut bytes = vec![0x1a];
        bytes.extend_from_slice(&n.to_be_bytes());
        bytes
    };
    let old = u32::try_from(b.header.block_number.0).expect("a 4-byte number");
    replace_first(&mut cbor, &field(old), &field(block_no));
    let old = u32::try_from(b.header.slot.0).expect("a 4-byte slot");
    replace_first(&mut cbor, &field(old), &field(slot));
    let d = dugite_serialization::decode_block_minimal(&cbor).expect("decodes");
    let fields = (d.header.block_number.0, d.header.slot.0);
    assert_eq!(fields, (u64::from(block_no), u64::from(slot)));
    assert_eq!(d.header.prev_hash, parent);
    Fixture {
        hash: d.header.header_hash,
        slot: d.header.slot.0,
        block_no: u64::from(block_no),
        vrf: d.header.vrf_result.output,
        cbor,
    }
}
