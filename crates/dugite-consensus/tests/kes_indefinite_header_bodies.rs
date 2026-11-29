//! A header whose body is in a newly accepted indefinite form must pass the REAL KES check.
//!
//! The KES signature covers `serialize' (pvMajor ..) headerBody`, the canonical re-encoding of
//! the decoded body (`TPraos/BlockHeader.hs:170-171`, `Praos/BlockHeader.hs:117`), not the wire
//! bytes. A body in `9f <15 fields> ff` (TPraos) or `9f ff <10 fields>` (Praos) therefore
//! carries no wire bytes, and verification re-encodes: the 15-field TPraos array for a header
//! with a nonce VRF proof, the 10-field Praos array otherwise. Each real fixture header is
//! rewritten to every such form and the same signature must verify.

use dugite_consensus::praos::OuroborosPraos;
use dugite_serialization::{decode_block, decode_wrapped_block_header};

fn vector(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/../dugite-serialization/tests/test_vectors/{name}.hex",
        env!("CARGO_MANIFEST_DIR")
    );
    hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap()
}

fn fixture_cbor(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/../dugite-serialization/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(path).unwrap()
}

/// `(header_start, header_end, body_start, body_end, body_len)` of the block's header.
fn locate(full: &[u8]) -> (usize, usize, usize, usize, u64) {
    let mut d = minicbor::Decoder::new(full);
    d.array().unwrap();
    d.u64().unwrap();
    d.array().unwrap();
    let hs = d.position();
    let mut h = d.clone();
    d.skip().unwrap();
    let he = d.position();
    h.array().unwrap();
    let bs = h.position();
    let n = h.array().unwrap().unwrap();
    let mut b = minicbor::Decoder::new(full);
    b.set_position(bs);
    b.skip().unwrap();
    (hs, he, bs, b.position(), n)
}

/// Splice `[header' ]` into the block: `header_forms` returns the new header bytes.
fn rewrite(full: &[u8], form: usize) -> Vec<u8> {
    let (hs, he, bs, be, n) = locate(full);
    let body = &full[bs..be];
    let sig = &full[be..he];
    let fields = {
        // skip the array head byte(s) of the body (0x8f, 0x8a: one byte)
        assert!(body[0] == 0x8f || body[0] == 0x8a, "body head");
        &body[1..]
    };
    let tpraos = n == 15;
    let indef_body: Vec<u8> = if tpraos {
        [&[0x9f][..], fields, &[0xff]].concat()
    } else {
        [&[0x9f, 0xff][..], fields].concat()
    };
    let header = match form {
        // body in the new indefinite form
        0 => [&[0x82][..], &indef_body, sig].concat(),
        // header record in its indefinite form around a definite body
        1 => {
            if tpraos {
                [&[0x9f][..], body, sig, &[0xff]].concat()
            } else {
                [&[0x9f, 0xff][..], body, sig].concat()
            }
        }
        // both
        _ => {
            if tpraos {
                [&[0x9f][..], &indef_body, sig, &[0xff]].concat()
            } else {
                [&[0x9f, 0xff][..], &indef_body, sig].concat()
            }
        }
    };
    [&full[..hs], &header, &full[he..]].concat()
}

fn verify(consensus: &OuroborosPraos, block: &[u8]) -> Result<(), String> {
    let b = decode_block(block).map_err(|e| format!("decode: {e}"))?;
    consensus
        .verify_kes_signature(&b.header)
        .map_err(|e| format!("kes: {e}"))
}

#[test]
fn rewritten_headers_still_pass_the_real_kes_check() {
    let mut consensus = OuroborosPraos::new(10);
    consensus.set_strict_verification(true);

    let mut fixtures: Vec<(String, Vec<u8>)> = ["shelley", "mary", "alonzo", "babbage", "conway"]
        .iter()
        .map(|n| (n.to_string(), vector(n)))
        .collect();
    fixtures.push((
        "shelley_indef_txbodies".into(),
        fixture_cbor("shelley_indef_txbodies_block.cbor"),
    ));

    let mut verified = 0;
    for (name, full) in fixtures {
        // the baseline: the fixture's own KES signature verifies over the canonical bytes
        let base = verify(&consensus, &full);
        assert!(base.is_ok(), "{name}: baseline {base:?}");
        let (_, _, _, _, n) = locate(&full);
        for form in 0..3 {
            let rewritten = rewrite(&full, form);
            assert_ne!(rewritten, full);
            let b = decode_block(&rewritten).unwrap_or_else(|e| panic!("{name}/{form}: {e}"));
            if form != 1 {
                assert!(
                    b.header.raw_header_body.is_none(),
                    "{name}/{form}: wire bytes"
                );
            }
            let r = verify(&consensus, &rewritten);
            assert!(r.is_ok(), "{name} ({n} fields) form {form}: {r:?}");
            verified += 1;
        }
    }
    assert_eq!(verified, 18);
}

/// The wrapped (ChainSync) header path decodes the same rewritten bytes.
#[test]
fn rewritten_praos_header_decodes_through_the_wrapped_path() {
    let full = vector("conway");
    let rewritten = rewrite(&full, 2);
    let (hs, he, ..) = locate(&full);
    let he = he + (rewritten.len() - full.len());
    let header = &rewritten[hs..he];
    let mut w = vec![0x82, 0x07, 0xd8, 0x18, 0x59];
    w.extend((header.len() as u16).to_be_bytes());
    w.extend_from_slice(header);
    decode_wrapped_block_header(&w).expect("wrapped header");
}
