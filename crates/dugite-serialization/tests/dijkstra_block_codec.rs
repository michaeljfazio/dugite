//! The header and the block of the Dijkstra era against real preview blocks and the golden
//! files of ouroboros-consensus and cardano-ledger (cardano-node 12.0.1), and what of them is
//! refused.
//!
//! Hashes, numbers and counts of the real blocks come from Koios (`fixtures/dijkstra/README.md`).

use dugite_primitives::block::{BlockHeader, EbReferencesAnnouncement};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash32};
use dugite_primitives::transaction::{Certificate, PoolBlsKey};
use dugite_serialization::{
    decode_block, decode_block_minimal, decode_endorser_block, decode_wire_wrapped_block_header,
    decode_wrapped_block_header, dijkstra_header_hash, encode_block, encode_block_header,
    encode_dijkstra_block_body, encode_dijkstra_certificate, encode_dijkstra_header_body,
    encode_endorser_block, encode_header_body_for_kes, header_hash, header_size, split_block,
};

struct Real {
    name: String,
    slot: u64,
    block_no: u64,
    hash: Hash32,
    body_size: u64,
    transactions: usize,
    cbor: Vec<u8>,
}

fn fixture(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/fixtures/dijkstra/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn real_blocks() -> Vec<Real> {
    let table = String::from_utf8(fixture("expected.tsv")).unwrap();
    let blocks: Vec<Real> = table
        .lines()
        .skip(1)
        .map(|line| {
            let c: Vec<&str> = line.split('\t').collect();
            Real {
                name: c[0].into(),
                slot: c[1].parse().unwrap(),
                block_no: c[2].parse().unwrap(),
                hash: Hash32::from_hex(c[3]).unwrap(),
                body_size: c[4].parse().unwrap(),
                transactions: c[5].parse().unwrap(),
                cbor: fixture(c[0]),
            }
        })
        .collect();
    assert_eq!(blocks.len(), 6);
    blocks
}

fn dijkstra_blocks() -> Vec<Real> {
    let mut blocks = real_blocks();
    blocks.retain(|b| b.name.starts_with("dijkstra_"));
    assert_eq!(blocks.len(), 5);
    blocks
}

/// The pool registration of this block has a BLS key.
const BLS_BLOCK: &str = "dijkstra_131770082.cbor";
const EMPTY_BLOCK: &str = "dijkstra_131760054.cbor";

fn golden_n2n(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/../dugite-network/tests/fixtures/consensus-golden-n2n/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// The bytes in `#6.24(bytes)` at the start of `cbor`.
fn in_tag24(cbor: &[u8]) -> Vec<u8> {
    let mut d = minicbor::Decoder::new(cbor);
    assert_eq!(d.tag().unwrap().as_u64(), 24);
    d.bytes().unwrap().to_vec()
}

fn wire_header(index: u8, header: &[u8]) -> Vec<u8> {
    let mut e = minicbor::Encoder::new(Vec::new());
    e.array(2).unwrap().u8(index).unwrap();
    e.tag(minicbor::data::Tag::new(24)).unwrap();
    e.bytes(header).unwrap();
    e.into_writer()
}

fn bytes(b: &[u8]) -> Vec<u8> {
    minicbor::to_vec(minicbor::bytes::ByteVec::from(b.to_vec())).unwrap()
}

fn array(items: &[Vec<u8>]) -> Vec<u8> {
    let mut e = minicbor::Encoder::new(Vec::new());
    e.array(items.len() as u64).unwrap();
    let mut out = e.into_writer();
    items.iter().for_each(|i| out.extend(i));
    out
}

fn indefinite(items: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![0x9f];
    items.iter().for_each(|i| out.extend(i));
    out.push(0xff);
    out
}

/// The items of the definite array at the start of `cbor`.
fn items(cbor: &[u8]) -> Vec<Vec<u8>> {
    let mut d = minicbor::Decoder::new(cbor);
    let n = d.array().unwrap().unwrap();
    (0..n)
        .map(|_| {
            let start = d.position();
            d.skip().unwrap();
            cbor[start..d.position()].to_vec()
        })
        .collect()
}

/// `[header_body fields]`, signature item and body of the empty block.
fn empty_block() -> (Vec<Vec<u8>>, Vec<u8>, Vec<u8>) {
    let block = items(&fixture(EMPTY_BLOCK)[2..]);
    let header = items(&block[0]);
    (items(&header[0]), header[1].clone(), block[1].clone())
}

fn header_of(fields: &[Vec<u8>], signature: &[u8]) -> Vec<u8> {
    array(&[array(fields), signature.to_vec()])
}

fn read_header(header: &[u8]) -> Result<BlockHeader, dugite_serialization::SerializationError> {
    decode_wire_wrapped_block_header(&wire_header(7, header))
}

// ── real blocks ─────────────────────────────────────────────────────────────────────────────

#[test]
fn real_blocks_have_the_hash_of_the_chain() {
    let mut previous = None;
    for b in real_blocks() {
        let header = if b.name == BLS_BLOCK {
            split_block(&b.cbor[2..]).unwrap().header
        } else {
            decode_block(&b.cbor).unwrap().header
        };
        assert_eq!(header.header_hash, b.hash, "{}", b.name);
        assert_eq!(header.slot.0, b.slot, "{}", b.name);
        assert_eq!(header.block_number.0, b.block_no, "{}", b.name);
        assert_eq!(header.body_size, b.body_size, "{}", b.name);
        assert_eq!(header.protocol_version.major, 12);
        // The software tag of cardano-node 12.0.1.
        assert_eq!(header.protocol_version.minor, 0x000c_0110, "{}", b.name);

        // The first three of the table follow each other on the chain, across the hard fork.
        if b.slot <= 131_760_054 {
            if let Some(previous) = previous.replace(b.hash) {
                assert_eq!(header.prev_hash, previous, "{}", b.name);
            }
        }

        // The measure of the header that storage and the ChainSync server use.
        let (start, end) = dugite_serialization::block_header_span(&b.cbor).unwrap();
        let era = if b.cbor[1] == 8 {
            Era::Dijkstra
        } else {
            Era::Conway
        };
        let raw = &b.cbor[start..end];
        assert_eq!(header_hash(era, raw), Some(b.hash), "{}", b.name);
        assert_eq!(header.leios.is_some(), era == Era::Dijkstra);
        // `headerSize`: without the head of the array and of the signature's byte string.
        let framing = if era == Era::Dijkstra { 4 } else { 0 };
        assert_eq!(header_size(era, raw), Some((raw.len() - framing) as u64));
    }
}

#[test]
fn a_real_header_arrives_the_same_over_chainsync_and_from_a_block() {
    for b in dijkstra_blocks() {
        let parts = split_block(&b.cbor[2..]).unwrap();
        let raw = &b.cbor[2..][parts.header_span.clone()];
        assert_eq!(read_header(raw).unwrap(), parts.header);
        assert_eq!(
            decode_wrapped_block_header(&wire_header(8, raw)).unwrap(),
            parts.header
        );
        // Conway's index: another header.
        assert!(decode_wire_wrapped_block_header(&wire_header(6, raw)).is_err());

        let leios = parts.header.leios.as_ref().unwrap();
        assert!(!leios.contains_leios_cert);
        assert_eq!(leios.eb_announcement, None);
        // The KES message is the original body, and encoding the fields gives it back.
        assert_eq!(encode_header_body_for_kes(&parts.header), leios.body_cbor);
        assert_eq!(
            encode_dijkstra_header_body(&parts.header, false, None),
            leios.body_cbor
        );
        assert_eq!(
            encode_block_header(&parts.header, &parts.header.kes_signature),
            raw
        );
    }
    let conway = fixture("conway_131759954.cbor");
    let (start, end) = dugite_serialization::block_header_span(&conway).unwrap();
    assert!(read_header(&conway[start..end]).is_err());
}

#[test]
fn a_real_block_body_has_the_hash_and_the_size_of_its_header() {
    for b in dijkstra_blocks() {
        let parts = split_block(&b.cbor[2..]).unwrap();
        let body = &b.cbor[2..][parts.body_span.clone()];
        assert_eq!(blake2b_256(body), parts.header.body_hash, "{}", b.name);
        assert_eq!(body.len() as u64, b.body_size, "{}", b.name);
        assert_eq!(parts.transactions.len(), b.transactions, "{}", b.name);
        assert_eq!(parts.certs, Default::default());

        assert_eq!(
            dugite_serialization::compute_block_body_size_from_cbor(&b.cbor),
            Some(b.body_size)
        );
        assert_eq!(
            dugite_serialization::extract_block_body_components(&b.cbor),
            Some(vec![body])
        );
    }
}

#[test]
fn a_real_block_round_trips_to_the_same_bytes() {
    for b in dijkstra_blocks() {
        let block = decode_block(&b.cbor).unwrap_or_else(|e| panic!("{}: {e}", b.name));
        assert_eq!(block.era, Era::Dijkstra);
        assert_eq!(block.raw_cbor.as_deref(), Some(&b.cbor[..]));
        assert_eq!(block.transactions.len(), b.transactions);
        assert_eq!(
            encode_block(&block, &block.header.kes_signature),
            b.cbor,
            "{}",
            b.name
        );
        let certs = block.dijkstra.as_deref().unwrap();
        assert_eq!(
            blake2b_256(&encode_dijkstra_block_body(&block.transactions, certs)),
            block.header.body_hash
        );

        let minimal = decode_block_minimal(&b.cbor).unwrap();
        assert_eq!(minimal.header, block.header);
        for (m, t) in minimal.transactions.iter().zip(&block.transactions) {
            assert_eq!(m.hash, t.hash);
            assert_eq!(m.raw_witness_cbor, t.raw_witness_cbor);
        }
    }
}

/// The key and the proof of possession of a real registration, and the certificate written again
/// from the decoded fields.
#[test]
fn a_real_bls_pool_registration_is_decoded_and_encoded() {
    let block = decode_block(&fixture(BLS_BLOCK)).unwrap();
    let tx = &block.transactions[0];
    let [Certificate::PoolRegistration(pool)] = &tx.body.certificates[..] else {
        panic!("{:?}", tx.body.certificates);
    };
    let key = pool.bls_key.as_ref().expect("a BLS key");
    assert_eq!(key.public_key.len(), PoolBlsKey::PUBLIC_KEY_SIZE);
    assert_eq!(
        key.possession_proof.len(),
        PoolBlsKey::POSSESSION_PROOF_SIZE
    );
    let body = tx.raw_body_cbor.as_deref().unwrap();
    let certificate = encode_dijkstra_certificate(&tx.body.certificates[0]);
    assert_eq!(certificate[0], 0x8b, "eleven items");
    assert!(
        body.windows(certificate.len()).any(|w| w == certificate),
        "the certificate is in the original body"
    );
}

// ── golden files ────────────────────────────────────────────────────────────────────────────

#[test]
fn the_golden_header_and_block_of_consensus_decode() {
    let wire = golden_n2n("Header_Dijkstra");
    let header = decode_wire_wrapped_block_header(&wire).unwrap();
    let leios = header.leios.as_deref().unwrap();
    assert!(!leios.contains_leios_cert);
    let announced = EbReferencesAnnouncement {
        hash: Hash32::from_hex("5329b24a7688be59aa7dff62bd44b81b92e220fbe6c3fe2616702b9b78bcd26e")
            .unwrap(),
        size: 123,
    };
    assert_eq!(leios.eb_announcement, Some(announced));
    assert_eq!(
        encode_dijkstra_header_body(&header, false, Some(&announced)),
        leios.body_cbor
    );

    let block = in_tag24(&golden_n2n("Block_Dijkstra"));
    let parts = split_block(&block[2..]).unwrap();
    assert_eq!(parts.header, header, "the header of the golden block");
    assert_eq!(wire_header(7, &block[2..][parts.header_span.clone()]), wire);
    assert_eq!(parts.transactions.len(), 1);
    // (The golden `HeaderHash_Dijkstra` is a dummy, the same in every era.)
}

/// cardano-ledger `libs/cardano-ledger-binary/golden/LeiosCertPV12.cbor`.
fn golden_cert() -> Vec<u8> {
    hex::decode(
        "8241805830b71cece5f014c266b1224e32c4489e8a4c04d893a59b76b36f540b\
         7e1f8c579d7448feef86e5507a4d68716b5ca44cbb",
    )
    .unwrap()
}

// ── certificates ────────────────────────────────────────────────────────────────────────────

/// The empty block with these certificates in its body.
fn with_certs(leios: &[u8], peras: &[u8]) -> Vec<u8> {
    let (fields, signature, _) = empty_block();
    array(&[
        header_of(&fields, &signature),
        array(&[vec![0x80], leios.to_vec(), peras.to_vec()]),
    ])
}

const NULL: &[u8] = &[0xf6];

fn cert(signers: usize, signature: &[u8]) -> Vec<u8> {
    array(&[bytes(&vec![0x80; signers]), bytes(signature)])
}

#[test]
fn certificates_are_decoded_and_kept() {
    let peras = bytes(&[7; 5]);
    let cbor = with_certs(&golden_cert(), &peras);
    let certs = split_block(&cbor).unwrap().certs;
    let leios = certs.leios.clone().unwrap();
    assert_eq!(leios.signers, [0x80]);
    assert_eq!(leios.signature, golden_cert()[5..]);
    assert_eq!(certs.peras, Some(vec![7; 5]));
    assert_eq!(
        encode_dijkstra_block_body(&[], &certs),
        array(&[vec![0x80], golden_cert(), peras])
    );

    let block = decode_block(&[&[0x82, 0x08], &cbor[..]].concat()).unwrap();
    assert_eq!(block.dijkstra.as_deref(), Some(&certs));
    assert_eq!(
        encode_block(&block, &block.header.kes_signature)[2..],
        cbor[..]
    );
    // An empty Peras certificate is one.
    assert_eq!(
        split_block(&with_certs(NULL, &[0x40])).unwrap().certs.peras,
        Some(vec![])
    );
}

#[test]
fn a_leios_certificate_is_bounded_and_its_signature_is_a_point() {
    let good = golden_cert()[5..].to_vec();
    let accepted = |leios: Vec<u8>| split_block(&with_certs(&leios, NULL)).is_ok();
    assert!(accepted(cert(1, &good)));
    assert!(accepted(cert(0, &good)));
    assert!(accepted(cert(8_192, &good)));
    assert!(!accepted(cert(8_193, &good)));
    assert!(accepted(indefinite(&items(&golden_cert()))));

    assert!(!accepted(cert(1, &good[..47])));
    assert!(!accepted(cert(1, &[&good[..], &[0]].concat())));
    // Uncompressed form.
    let mut flag = good.clone();
    flag[0] &= 0x7f;
    assert!(!accepted(cert(1, &flag)));

    // Small x coordinates: some are of a point on the curve and some are not. None of the
    // points is in the subgroup, which decoding does not ask for.
    let (mut on, mut off) = (0, 0);
    for x in 1..40u8 {
        let mut point = [0u8; 48];
        point[0] = 0x80;
        point[47] = x;
        match blst::min_sig::Signature::uncompress(&point) {
            Ok(p) => {
                assert!(p.validate(false).is_err(), "{x} is in the subgroup");
                assert!(accepted(cert(1, &point)), "{x}");
                on += 1;
            }
            Err(_) => {
                assert!(!accepted(cert(1, &point)), "{x}");
                off += 1;
            }
        }
    }
    assert!(on > 5 && off > 5, "{on} {off}");

    let parts = items(&golden_cert());
    assert!(!accepted(array(&parts[..1])));
    assert!(!accepted(array(&[parts.clone(), vec![vec![0]]].concat())));
    // Chunked byte strings.
    assert!(!accepted(array(&[
        vec![0x5f, 0x41, 0x80, 0xff],
        parts[1].clone()
    ])));
    assert!(split_block(&with_certs(NULL, &[0x5f, 0x41, 0x80, 0xff])).is_err());
    assert!(split_block(&with_certs(NULL, &[0x80])).is_err());
}

// ── what the header hash covers ─────────────────────────────────────────────────────────────

/// Only the original bytes of the body and the raw signature.
#[test]
fn the_header_hash_does_not_depend_on_the_cbor_around_body_and_signature() {
    let (fields, signature, _) = empty_block();
    let body = array(&fields);
    let raw_signature = signature[3..].to_vec();
    let hash = read_header(&header_of(&fields, &signature))
        .unwrap()
        .header_hash;
    assert_eq!(hash, dijkstra_header_hash(&body, &raw_signature));

    let wide = [&[0x5a, 0, 0, 1, 0xc0], &raw_signature[..]].concat();
    for header in [
        indefinite(&[body.clone(), signature.clone()]),
        [&[0x98, 2], &body[..], &signature[..]].concat(),
        array(&[body.clone(), wide]),
    ] {
        assert_eq!(read_header(&header).unwrap().header_hash, hash);
        assert_eq!(header_hash(Era::Dijkstra, &header), Some(hash));
        assert_eq!(
            header_size(Era::Dijkstra, &header),
            Some(body.len() as u64 + 448)
        );
    }

    // Another encoding of the same body is another header, and is what was signed.
    for body in [indefinite(&fields), [&[0x98, 12], &body[1..]].concat()] {
        let header = read_header(&array(&[body.clone(), signature.clone()])).unwrap();
        assert_ne!(header.header_hash, hash);
        assert_eq!(
            header.header_hash,
            dijkstra_header_hash(&body, &raw_signature)
        );
        assert_eq!(encode_header_body_for_kes(&header), body);
        assert_eq!(
            encode_block_header(&header, &header.kes_signature),
            array(&[body, signature.clone()])
        );
    }
}

// ── refused headers ─────────────────────────────────────────────────────────────────────────

#[test]
fn a_header_with_a_wrong_field_is_refused() {
    let (fields, signature, _) = empty_block();
    let announcement = |size: &[u8]| array(&[bytes(&[9; 32]), size.to_vec()]);
    let word33 = vec![0x1b, 0, 0, 0, 1, 0, 0, 0, 0];
    let version = |major: u32, tag: u32| minicbor::to_vec((major, tag)).unwrap();
    let vrf = items(&fields[5]);
    let output = |n: usize| array(&[bytes(&vec![1; n]), vrf[1].clone()]);
    let opcert = items(&fields[8]);

    let accept: Vec<(&str, usize, Vec<u8>)> = vec![
        ("the genesis predecessor", 2, vec![0xf6]),
        ("a certificate flag", 10, vec![0xf5]),
        ("an announcement", 11, announcement(&[0x18, 0x7b])),
        (
            "an indefinite announcement",
            11,
            indefinite(&items(&announcement(&[1]))),
        ),
        (
            "a version that no node knows",
            9,
            version(u32::MAX, u32::MAX),
        ),
        ("version 0", 9, version(0, 0)),
        ("an indefinite version", 9, indefinite(&items(&fields[9]))),
        ("an indefinite VRF certificate", 5, indefinite(&vrf)),
        (
            "an indefinite operational certificate",
            8,
            indefinite(&opcert),
        ),
        ("a wide integer", 1, vec![0x1b, 0, 0, 0, 0, 0, 0, 0, 1]),
    ];
    for (what, field, value) in accept {
        let mut f = fields.clone();
        f[field] = value;
        read_header(&header_of(&f, &signature)).unwrap_or_else(|e| panic!("{what}: {e}"));
    }

    let refuse: Vec<(&str, usize, Vec<u8>)> = vec![
        ("a negative block number", 0, vec![0x20]),
        ("a slot that is bytes", 1, vec![0x40]),
        ("a previous hash of 31 bytes", 2, bytes(&[1; 31])),
        ("an issuer key of 33 bytes", 3, bytes(&[1; 33])),
        (
            "a chunked issuer key",
            3,
            [&[0x5f][..], &fields[3], &[0xff]].concat(),
        ),
        ("a VRF key of 31 bytes", 4, bytes(&[1; 31])),
        ("a VRF output of 63 bytes", 5, output(63)),
        ("a VRF output of 65 bytes", 5, output(65)),
        (
            "a VRF proof of 79 bytes",
            5,
            array(&[vrf[0].clone(), bytes(&[1; 79])]),
        ),
        ("a body size over 32 bits", 6, word33.clone()),
        (
            "a chunked body hash",
            7,
            [&[0x5f][..], &fields[7], &[0xff]].concat(),
        ),
        (
            "an operational certificate of three",
            8,
            array(&opcert[..3]),
        ),
        ("a major over 32 bits", 9, array(&[word33.clone(), vec![0]])),
        ("a tag over 32 bits", 9, array(&[vec![12], word33.clone()])),
        (
            "a version of three",
            9,
            array(&[vec![12], vec![0], vec![0]]),
        ),
        ("a flag that is null", 10, vec![0xf6]),
        ("a flag that is a number", 10, vec![0]),
        ("an announcement that is false", 11, vec![0xf4]),
        ("an undefined announcement", 11, vec![0xf7]),
        ("an announced size over 32 bits", 11, announcement(&word33)),
        (
            "an announced hash of 31 bytes",
            11,
            array(&[bytes(&[9; 31]), vec![1]]),
        ),
        (
            "an announcement of three",
            11,
            array(&[bytes(&[9; 32]), vec![1], vec![1]]),
        ),
    ];
    for (what, field, value) in refuse {
        let mut f = fields.clone();
        f[field] = value;
        assert!(read_header(&header_of(&f, &signature)).is_err(), "{what}");
    }
}

#[test]
fn a_header_of_another_shape_is_refused() {
    let (fields, signature, _) = empty_block();
    let body = array(&fields);
    let good = header_of(&fields, &signature);
    let short_signature = bytes(&[0; 447]);
    let long_signature = bytes(&[0; 449]);
    let chunked = [&[0x5f][..], &signature, &[0xff]].concat();
    let refuse: Vec<(&str, Vec<u8>)> = vec![
        ("11 fields", header_of(&fields[..11], &signature)),
        (
            "10 fields, as in Conway",
            header_of(&fields[..10], &signature),
        ),
        (
            "13 fields",
            header_of(&[&fields[..], &[vec![0xf6]]].concat(), &signature),
        ),
        (
            "11 fields in an indefinite array",
            array(&[indefinite(&fields[..11]), signature.clone()]),
        ),
        (
            "13 in an indefinite array",
            array(&[
                indefinite(&[&fields[..], &[vec![0xf6]]].concat()),
                signature.clone(),
            ]),
        ),
        // `9f ff` and the fields after it: how `RecD` read a record below version 12.
        (
            "a body that ends before its fields",
            array(&[[&[0x9f, 0xff], &body[1..]].concat(), signature.clone()]),
        ),
        (
            "a header that ends before its fields",
            [&[0x9f, 0xff], &good[1..]].concat(),
        ),
        ("no signature", array(std::slice::from_ref(&body))),
        (
            "a third item",
            array(&[body.clone(), signature.clone(), vec![0xf6]]),
        ),
        (
            "a signature of 447 bytes",
            header_of(&fields, &short_signature),
        ),
        (
            "a signature of 449 bytes",
            header_of(&fields, &long_signature),
        ),
        ("a chunked signature", header_of(&fields, &chunked)),
        ("a byte after the header", [&good[..], &[0xf6]].concat()),
        ("nothing", vec![]),
    ];
    for (what, header) in refuse {
        assert!(read_header(&header).is_err(), "{what}");
    }
    assert!(read_header(&good).is_ok());
}

// ── refused blocks ──────────────────────────────────────────────────────────────────────────

/// A transaction as far as the split of a block looks into it.
fn tx(is_valid: u8) -> Vec<u8> {
    vec![0x84, 0xa0, 0xa0, 0xf6, is_valid]
}

fn block_with_body(body: &[u8]) -> Vec<u8> {
    let (fields, signature, _) = empty_block();
    array(&[header_of(&fields, &signature), body.to_vec()])
}

#[test]
fn a_block_of_another_shape_is_refused() {
    let null = || NULL.to_vec();
    let txs = |t: Vec<Vec<u8>>| array(&[array(&t), null(), null()]);
    let accept: Vec<(&str, Vec<u8>)> = vec![
        ("no transactions", txs(vec![])),
        (
            "a valid one and one that failed",
            txs(vec![tx(0xf5), tx(0xf4)]),
        ),
        (
            "an indefinite list",
            array(&[indefinite(&[tx(0xf5)]), null(), null()]),
        ),
        (
            "an empty indefinite list",
            array(&[vec![0x9f, 0xff], null(), null()]),
        ),
        (
            "an indefinite body",
            indefinite(&[vec![0x80], null(), null()]),
        ),
        (
            "an indefinite transaction",
            txs(vec![indefinite(&items(&tx(0xf5)))]),
        ),
        (
            "auxiliary data",
            txs(vec![vec![0x84, 0xa0, 0xa0, 0xa0, 0xf5]]),
        ),
    ];
    for (what, body) in &accept {
        let block = block_with_body(body);
        let parts = split_block(&block).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert_eq!(&block[parts.body_span.clone()], &body[..], "{what}");
        let stored = [&[0x82, 0x08], &block[..]].concat();
        assert_eq!(
            dugite_serialization::extract_block_body_cbor(&stored),
            Some(&body[..]),
            "{what}"
        );
    }
    let failed = split_block(&block_with_body(&accept[1].1)).unwrap();
    assert_eq!(
        failed
            .transactions
            .iter()
            .map(|t| t.is_valid)
            .collect::<Vec<_>>(),
        [true, false]
    );

    let refuse: Vec<(&str, Vec<u8>)> = vec![
        ("a body of two", array(&[vec![0x80], null()])),
        (
            "a body of four",
            array(&[vec![0x80], null(), null(), null()]),
        ),
        (
            "transactions in a map",
            array(&[vec![0xa0], null(), null()]),
        ),
        (
            "transactions in a tagged set",
            array(&[vec![0xd9, 1, 2, 0x80], null(), null()]),
        ),
        // The mempool's form, with and without the flag in the third place.
        (
            "a transaction of three",
            txs(vec![vec![0x83, 0xa0, 0xa0, 0xf6]]),
        ),
        (
            "the flag before the auxiliary data",
            txs(vec![vec![0x84, 0xa0, 0xa0, 0xf5, 0xf6]]),
        ),
        (
            "a transaction of five",
            txs(vec![vec![0x85, 0xa0, 0xa0, 0xf6, 0xf5, 0xf6]]),
        ),
        ("a flag that is a number", txs(vec![tx(0x01)])),
        ("a flag that is null", txs(vec![tx(0xf6)])),
    ];
    for (what, body) in &refuse {
        assert!(split_block(&block_with_body(body)).is_err(), "{what}");
    }

    let (fields, signature, body) = empty_block();
    let header = header_of(&fields, &signature);
    for (what, block) in [
        ("only a header", array(std::slice::from_ref(&header))),
        (
            "three items",
            array(&[header.clone(), body.clone(), null()]),
        ),
        // A Conway block has the four segments of its body beside the header.
        (
            "a block of five",
            array(&[
                header.clone(),
                vec![0x80],
                vec![0x80],
                vec![0xa0],
                vec![0x80],
            ]),
        ),
        (
            "a byte after it",
            [&array(&[header.clone(), body.clone()])[..], &[0]].concat(),
        ),
    ] {
        assert!(split_block(&block).is_err(), "{what}");
        let stored = [&[0x82, 0x08], &block[..]].concat();
        assert!(decode_block(&stored).is_err(), "{what}");
        if what != "a byte after it" {
            assert!(
                dugite_serialization::extract_block_body_components(&stored).is_none(),
                "{what}"
            );
        }
    }
    assert!(split_block(&indefinite(&[header, body])).is_ok());

    // The blocks of the two eras do not decode as each other.
    let mut conway = fixture("conway_131759954.cbor");
    conway[1] = 8;
    assert!(decode_block(&conway).is_err());
    let mut dijkstra = fixture(EMPTY_BLOCK);
    dijkstra[1] = 7;
    assert!(decode_block(&dijkstra).is_err());
}

#[test]
fn a_block_has_at_most_65535_transactions() {
    let of = |n: usize| {
        let list = indefinite(&vec![tx(0xf5); n]);
        block_with_body(&array(&[list, NULL.to_vec(), NULL.to_vec()]))
    };
    assert_eq!(split_block(&of(65_535)).unwrap().transactions.len(), 65_535);
    assert!(split_block(&of(65_536)).is_err());
}

/// Nothing is allocated by a length that the input only declares.
#[test]
fn declared_lengths_are_not_believed() {
    for head in [0x9b_u8, 0xbb, 0x5b] {
        let huge = [&[head][..], &[0x7f; 8]].concat();
        for body in [
            array(&[huge.clone(), NULL.to_vec(), NULL.to_vec()]),
            array(&[vec![0x80], huge.clone(), NULL.to_vec()]),
            array(&[vec![0x80], NULL.to_vec(), huge.clone()]),
            huge.clone(),
        ] {
            assert!(split_block(&block_with_body(&body)).is_err());
        }
        assert!(split_block(&huge).is_err());
        assert!(read_header(&huge).is_err());
    }
}

#[test]
fn a_damaged_block_is_an_error_or_another_block() {
    let cbor = fixture(EMPTY_BLOCK);
    let good = decode_block(&cbor).unwrap();
    for end in 0..cbor.len() {
        assert!(decode_block(&cbor[..end]).is_err(), "cut at {end}");
    }
    let header_end = split_block(&cbor[2..]).unwrap().header_span.end + 2;
    for at in 2..cbor.len() {
        for bit in 0..8 {
            let mut damaged = cbor.clone();
            damaged[at] ^= 1 << bit;
            let Ok(block) = decode_block(&damaged) else {
                continue;
            };
            if at < header_end {
                assert_ne!(block.header.header_hash, good.header.header_hash, "{at}");
            } else {
                let body = dugite_serialization::extract_block_body_cbor(&damaged).unwrap();
                assert_ne!(blake2b_256(body), good.header.body_hash, "{at}");
            }
        }
    }
}

/// The first endorser block that preview certified: its hash is that of its bytes, and they are
/// what we write for it.
#[test]
fn a_real_endorser_block_is_read_and_written() {
    let body = fixture("endorser_block_132019278.cbor");
    let hash = "b5b1a54f6352c02e87e5e12ced3ff3a3784f385d640e7e4275f3c5f1ce4e57e7";
    assert_eq!(blake2b_256(&body).to_hex(), hash);
    let references = decode_endorser_block(&body).unwrap();
    assert_eq!(references.len(), 197);
    // The bytes of the transactions that the node had stored with it.
    let bytes: u64 = references.iter().map(|r| u64::from(r.size)).sum();
    assert_eq!(bytes, 256_297);
    assert_eq!(encode_endorser_block(&references), body);
}
