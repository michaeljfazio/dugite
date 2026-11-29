//! A real header re-encoded non-canonically must still pass the REAL KES check.
//!
//! The KES signature covers `serialize' (pvMajor ..) body`, the canonical re-encoding of the
//! DECODED header body (`Praos/BlockHeader.hs:117`, `TPraos/BlockHeader.hs:170-171`), not its
//! wire bytes. The wire encoding is not signed, so anyone can re-encode an honest header in a
//! form Haskell's decoder still accepts (cborg 0.2.10.0's `decodeWord64`, `decodeWord`,
//! `decodeWord32`, `decodeBytes`, `decodeListLen` and `decodeListLenOrIndef` never check that a
//! head is minimal; records may be indefinite where `decodeRecordNamed` / `RecD` allow it), and
//! Haskell accepts it as a new block with a new header hash and the same signature. dugite must
//! accept the same headers, hash the NEW wire bytes, and refuse at decode every form Haskell's
//! decoder refuses.
//!
//! Every real fixture header (5 test vectors, 6 mainnet/preview fixture blocks; 4 TPraos,
//! 7 Praos) is rewritten field by field.

use dugite_consensus::praos::OuroborosPraos;
use dugite_primitives::hash::blake2b_256;
use dugite_serialization::{decode_block, decode_wire_wrapped_block_header};

// ---------------------------------------------------------------------------
// fixtures
// ---------------------------------------------------------------------------

fn fixtures() -> Vec<(&'static str, Vec<u8>)> {
    let dir = format!(
        "{}/../dugite-serialization/tests",
        env!("CARGO_MANIFEST_DIR")
    );
    let hex = |n: &str| {
        let s = std::fs::read_to_string(format!("{dir}/test_vectors/{n}.hex")).unwrap();
        hex::decode(s.trim()).unwrap()
    };
    let raw = |n: &str| std::fs::read(format!("{dir}/fixtures/{n}")).unwrap();
    vec![
        ("shelley", hex("shelley")),
        ("mary", hex("mary")),
        ("alonzo", hex("alonzo")),
        ("babbage", hex("babbage")),
        ("conway", hex("conway")),
        (
            "shelley_indef_txbodies",
            raw("shelley_indef_txbodies_block.cbor"),
        ),
        (
            "babbage_indef_aux_data",
            raw("babbage_indef_aux_data_block_5940834.cbor"),
        ),
        (
            "babbage_indef_bignum_bytes",
            raw("babbage_indef_bignum_bytes_block_17764772.cbor"),
        ),
        (
            "babbage_indef_tx_bodies",
            raw("babbage_indef_tx_bodies_block33760.cbor"),
        ),
        (
            "conway_indef_bignum",
            raw("conway_indef_bignum_via_read_bigint_block_70806465.cbor"),
        ),
        (
            "preview_deep_metadata",
            raw("preview_deep_metadata_block_4821137.cbor"),
        ),
    ]
}

/// `(storage_era_tag, header_start, header_end)` of a `[era, [header, ..]]` block.
fn header_span(block: &[u8]) -> (u8, usize, usize) {
    let mut d = minicbor::Decoder::new(block);
    d.array().unwrap();
    let era = d.u8().unwrap();
    d.array().unwrap();
    let hs = d.position();
    d.skip().unwrap();
    (era, hs, d.position())
}

// ---------------------------------------------------------------------------
// a tiny CBOR tree, re-emitted with chosen non-canonical heads
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum Item {
    Uint(u64),
    Bytes(Vec<u8>),
    Null,
    Array(Vec<Item>),
}

/// Total head size (1, 2, 3, 5 or 9 bytes) of the minimal head for `v`.
fn minimal_width(v: u64) -> usize {
    match v {
        0..=23 => 1,
        24..=0xff => 2,
        0x100..=0xffff => 3,
        0x1_0000..=0xffff_ffff => 5,
        _ => 9,
    }
}

fn head(major: u8, v: u64, width: usize) -> Vec<u8> {
    let m = major << 5;
    assert!(width >= minimal_width(v), "width {width} too small for {v}");
    match width {
        1 => vec![m | v as u8],
        2 => vec![m | 24, v as u8],
        3 => [&[m | 25][..], &(v as u16).to_be_bytes()].concat(),
        5 => [&[m | 26][..], &(v as u32).to_be_bytes()].concat(),
        9 => [&[m | 27][..], &v.to_be_bytes()].concat(),
        _ => unreachable!(),
    }
}

/// Read one head: `(major, value, head size)`; `value` is `None` for an indefinite head.
fn read_head(buf: &[u8], pos: usize) -> (u8, Option<u64>, usize) {
    let b = buf[pos];
    let (major, info) = (b >> 5, b & 0x1f);
    let (v, n) = match info {
        0..=23 => (Some(info as u64), 1),
        24 => (Some(buf[pos + 1] as u64), 2),
        25 => (
            Some(u16::from_be_bytes([buf[pos + 1], buf[pos + 2]]) as u64),
            3,
        ),
        26 => (
            Some(u32::from_be_bytes(buf[pos + 1..pos + 5].try_into().unwrap()) as u64),
            5,
        ),
        27 => (
            Some(u64::from_be_bytes(
                buf[pos + 1..pos + 9].try_into().unwrap(),
            )),
            9,
        ),
        31 => (None, 1),
        _ => panic!("reserved additional info"),
    };
    (major, v, n)
}

/// Parse a canonical (definite, minimal) item: every fixture header is one.
fn parse(buf: &[u8], pos: &mut usize) -> Item {
    let (major, v, n) = read_head(buf, *pos);
    let start = *pos;
    *pos += n;
    let v = v.expect("fixture headers are definite");
    assert_eq!(n, minimal_width(v), "fixture head at {start} is minimal");
    match major {
        0 => Item::Uint(v),
        2 => {
            let b = buf[*pos..*pos + v as usize].to_vec();
            *pos += v as usize;
            Item::Bytes(b)
        }
        4 => Item::Array((0..v).map(|_| parse(buf, pos)).collect()),
        7 if v == 22 => Item::Null,
        _ => panic!("unexpected major {major} at {start}"),
    }
}

/// How one node is written.
#[derive(Clone, Copy, Debug)]
enum Form {
    /// the head (integer value, byte length or array length) at this total width
    Wide(usize),
    /// field-reading indefinite record `9f <items> ff` (`decodeRecordNamed`)
    Indef,
    /// `RecD` indefinite record `9f ff <items>` (fields as siblings)
    IndefRecD,
    /// indefinite byte string `5f <bytes> ff`
    IndefBytes,
}

type Plan = Vec<(Vec<usize>, Form)>;

fn emit(item: &Item, path: &mut Vec<usize>, plan: &Plan, out: &mut Vec<u8>) {
    let form = plan.iter().find(|(p, _)| p == path).map(|(_, f)| *f);
    match item {
        Item::Null => out.push(0xf6),
        Item::Uint(v) => {
            let w = match form {
                Some(Form::Wide(w)) => w,
                None => minimal_width(*v),
                f => panic!("{f:?} on an integer"),
            };
            out.extend(head(0, *v, w));
        }
        Item::Bytes(b) => match form {
            Some(Form::IndefBytes) => {
                out.push(0x5f);
                out.extend(head(2, b.len() as u64, minimal_width(b.len() as u64)));
                out.extend(b);
                out.push(0xff);
            }
            Some(Form::Wide(w)) => {
                out.extend(head(2, b.len() as u64, w));
                out.extend(b);
            }
            None => {
                out.extend(head(2, b.len() as u64, minimal_width(b.len() as u64)));
                out.extend(b);
            }
            f => panic!("{f:?} on bytes"),
        },
        Item::Array(items) => {
            let close = match form {
                Some(Form::Indef) => {
                    out.push(0x9f);
                    true
                }
                Some(Form::IndefRecD) => {
                    out.extend([0x9f, 0xff]);
                    false
                }
                Some(Form::Wide(w)) => {
                    out.extend(head(4, items.len() as u64, w));
                    false
                }
                None => {
                    out.extend(head(4, items.len() as u64, 1));
                    false
                }
                f => panic!("{f:?} on an array"),
            };
            for (i, it) in items.iter().enumerate() {
                path.push(i);
                emit(it, path, plan, out);
                path.pop();
            }
            if close {
                out.push(0xff);
            }
        }
    }
}

fn get<'a>(item: &'a Item, path: &[usize]) -> &'a Item {
    path.iter().fold(item, |it, &i| match it {
        Item::Array(v) => &v[i],
        _ => panic!("path through a leaf"),
    })
}

fn get_mut<'a>(item: &'a mut Item, path: &[usize]) -> &'a mut Item {
    path.iter().fold(item, |it, &i| match it {
        Item::Array(v) => &mut v[i],
        _ => panic!("path through a leaf"),
    })
}

/// One real fixture header, parsed.
struct Fixture {
    name: &'static str,
    block: Vec<u8>,
    era: u8,
    span: (usize, usize),
    header: Item,
    tpraos: bool,
}

impl Fixture {
    fn new(name: &'static str, block: Vec<u8>) -> Self {
        let (era, hs, he) = header_span(&block);
        let mut pos = hs;
        let header = parse(&block, &mut pos);
        assert_eq!(pos, he, "{name}: header parsed to its end");
        let tpraos = match get(&header, &[0]) {
            Item::Array(f) if f.len() == 15 => true,
            Item::Array(f) if f.len() == 10 => false,
            _ => panic!("{name}: header body shape"),
        };
        Fixture {
            name,
            block,
            era,
            span: (hs, he),
            header,
            tpraos,
        }
    }

    fn header_bytes(&self) -> &[u8] {
        &self.block[self.span.0..self.span.1]
    }

    fn body_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        emit(get(&self.header, &[0]), &mut vec![0], &Vec::new(), &mut out);
        out
    }

    /// The header written by `plan` (paths from the header root: `[0]` is the body).
    fn rewrite(&self, header: &Item, plan: &Plan) -> Vec<u8> {
        let mut out = Vec::new();
        emit(header, &mut Vec::new(), plan, &mut out);
        out
    }

    fn splice(&self, header: &[u8]) -> Vec<u8> {
        [
            &self.block[..self.span.0],
            header,
            &self.block[self.span.1..],
        ]
        .concat()
    }

    /// Paths of the integer fields: block number, slot, body size, opcert counter, KES
    /// period, protocol major, protocol minor.
    fn int_paths(&self) -> Vec<Vec<usize>> {
        if self.tpraos {
            [0, 1, 7, 10, 11, 13, 14]
                .iter()
                .map(|&i| vec![0, i])
                .collect()
        } else {
            vec![
                vec![0, 0],
                vec![0, 1],
                vec![0, 6],
                vec![0, 8, 1],
                vec![0, 8, 2],
                vec![0, 9, 0],
                vec![0, 9, 1],
            ]
        }
    }

    /// Paths of every array (the header, the body, the VRF certificates; Praos also the
    /// operational certificate and protocol version records).
    fn array_paths(&self) -> Vec<Vec<usize>> {
        if self.tpraos {
            vec![vec![], vec![0], vec![0, 5], vec![0, 6]]
        } else {
            vec![vec![], vec![0], vec![0, 5], vec![0, 8], vec![0, 9]]
        }
    }

    /// Paths of every byte string (a `null` prev hash has none).
    fn bytes_paths(&self) -> Vec<Vec<usize>> {
        let mut out = Vec::new();
        walk_bytes(&self.header, &mut Vec::new(), &mut out);
        out
    }

    /// The indefinite record forms Haskell accepts, by path.
    fn indef_forms(&self) -> Plan {
        if self.tpraos {
            // `decodeRecordNamed "BHeaderRaw"` and `"BHBody"`: field-reading
            vec![(vec![], Form::Indef), (vec![0], Form::Indef)]
        } else {
            // `RecD HeaderRaw`, `RecD HeaderBody` (ungated); the operational certificate and
            // protocol version are `CBORGroup` (`decodeRecordNamed`)
            vec![
                (vec![], Form::IndefRecD),
                (vec![0], Form::IndefRecD),
                (vec![0, 8], Form::Indef),
                (vec![0, 9], Form::Indef),
            ]
        }
    }

    /// Everything at once: every integer, length and array head at 9 bytes, then the
    /// indefinite records.
    fn everything(&self) -> Plan {
        let mut plan: Plan = self
            .int_paths()
            .into_iter()
            .chain(self.bytes_paths())
            .map(|p| (p, Form::Wide(9)))
            .collect();
        let indef = self.indef_forms();
        for p in self.array_paths() {
            if !indef.iter().any(|(q, _)| *q == p) {
                plan.push((p, Form::Wide(9)));
            }
        }
        plan.extend(indef);
        plan
    }
}

fn walk_bytes(item: &Item, path: &mut Vec<usize>, out: &mut Vec<Vec<usize>>) {
    match item {
        Item::Bytes(_) => out.push(path.clone()),
        Item::Array(v) => {
            for (i, it) in v.iter().enumerate() {
                path.push(i);
                walk_bytes(it, path, out);
                path.pop();
            }
        }
        _ => {}
    }
}

fn wider(min: usize) -> impl Iterator<Item = usize> {
    [2usize, 3, 5, 9].into_iter().filter(move |&w| w > min)
}

fn consensus() -> OuroborosPraos {
    let mut c = OuroborosPraos::new(10);
    c.set_strict_verification(true);
    c
}

/// Decode the block with `header` spliced in; the KES verdict, after checking the decoded
/// header's hash is over the NEW wire bytes and its KES message is the canonical body.
fn check(fx: &Fixture, header: &[u8]) -> Result<(), String> {
    let block = fx.splice(header);
    let b = decode_block(&block).map_err(|e| format!("decode: {e}"))?;
    assert_eq!(
        b.header.header_hash,
        blake2b_256(header),
        "{}: header hash over the new wire bytes",
        fx.name
    );
    if header != fx.header_bytes() {
        assert_ne!(b.header.header_hash, blake2b_256(fx.header_bytes()));
    }
    // the ChainSync path decodes the same header to the same value
    let mut wrapped = vec![0x82, fx.era - 1, 0xd8, 0x18, 0x5a];
    wrapped.extend((header.len() as u32).to_be_bytes());
    wrapped.extend_from_slice(header);
    let w = decode_wire_wrapped_block_header(&wrapped).map_err(|e| format!("wrapped: {e}"))?;
    assert_eq!(w, b.header, "{}: wrapped header", fx.name);
    consensus()
        .verify_kes_signature(&b.header)
        .map_err(|e| format!("kes: {e}"))
}

fn all() -> Vec<Fixture> {
    let f: Vec<Fixture> = fixtures()
        .into_iter()
        .map(|(n, b)| Fixture::new(n, b))
        .collect();
    assert_eq!(f.len(), 11);
    assert_eq!(f.iter().filter(|f| f.tpraos).count(), 4);
    f
}

// ---------------------------------------------------------------------------
// accepted forms
// ---------------------------------------------------------------------------

/// The baseline: each fixture verifies, and its canonical re-encoding IS its wire body.
#[test]
fn every_fixture_verifies_and_reencodes_to_its_wire_body() {
    for fx in all() {
        check(&fx, fx.header_bytes()).unwrap_or_else(|e| panic!("{}: {e}", fx.name));
        let b = decode_block(&fx.block).unwrap();
        assert_eq!(
            dugite_serialization::encode_header_body_for_kes(&b.header),
            fx.body_bytes(),
            "{}",
            fx.name
        );
    }
}

/// Each integer field with every non-minimal head width.
#[test]
fn non_minimal_integer_heads_verify() {
    let mut cases = 0;
    for fx in all() {
        for p in fx.int_paths() {
            let Item::Uint(v) = get(&fx.header, &p) else {
                panic!("{}: {p:?} is not an integer", fx.name)
            };
            for w in wider(minimal_width(*v)) {
                let h = fx.rewrite(&fx.header, &vec![(p.clone(), Form::Wide(w))]);
                check(&fx, &h).unwrap_or_else(|e| panic!("{} {p:?} width {w}: {e}", fx.name));
                cases += 1;
            }
        }
    }
    eprintln!("non-minimal integer heads: {cases} cases");
    assert!(cases >= 11 * 7 * 2, "{cases} cases");
}

/// Each byte-string length head and array length head, at every non-minimal width.
#[test]
fn non_minimal_length_heads_verify() {
    let mut cases = 0;
    for fx in all() {
        let mut paths: Vec<(Vec<usize>, usize)> = Vec::new();
        for p in fx.bytes_paths() {
            let Item::Bytes(b) = get(&fx.header, &p) else {
                unreachable!()
            };
            paths.push((p, minimal_width(b.len() as u64)));
        }
        for p in fx.array_paths() {
            let Item::Array(a) = get(&fx.header, &p) else {
                panic!("{}: {p:?} is not an array", fx.name)
            };
            paths.push((p, minimal_width(a.len() as u64)));
        }
        for (p, min) in paths {
            for w in wider(min) {
                let h = fx.rewrite(&fx.header, &vec![(p.clone(), Form::Wide(w))]);
                check(&fx, &h).unwrap_or_else(|e| panic!("{} {p:?} width {w}: {e}", fx.name));
                cases += 1;
            }
        }
    }
    eprintln!("non-minimal length heads: {cases} cases");
    assert!(cases > 11 * 10, "{cases} cases");
}

/// Each inner record made indefinite where Haskell's decoder allows it, alone and all
/// together.
#[test]
fn indefinite_records_verify_where_allowed() {
    let mut cases = 0;
    for fx in all() {
        let forms = fx.indef_forms();
        for f in &forms {
            let h = fx.rewrite(&fx.header, &vec![f.clone()]);
            check(&fx, &h).unwrap_or_else(|e| panic!("{} {f:?}: {e}", fx.name));
            cases += 1;
        }
        let h = fx.rewrite(&fx.header, &forms);
        check(&fx, &h).unwrap_or_else(|e| panic!("{} all indefinite: {e}", fx.name));
        cases += 1;
    }
    assert_eq!(cases, 4 * 3 + 7 * 5);
}

/// Every non-canonical form at once.
#[test]
fn every_noncanonical_form_at_once_verifies() {
    for fx in all() {
        let h = fx.rewrite(&fx.header, &fx.everything());
        assert!(h.len() > fx.header_bytes().len());
        check(&fx, &h).unwrap_or_else(|e| panic!("{}: {e}", fx.name));
    }
}

/// Every non-canonical form at once, with the header and header-body records kept DEFINITE
/// (at a non-minimal head): the body's wire bytes are never its canonical encoding, so a
/// check over the wire bytes fails every case.
#[test]
fn every_noncanonical_form_inside_a_definite_body_verifies() {
    for fx in all() {
        let plan: Plan = fx
            .everything()
            .into_iter()
            .map(|(p, f)| {
                if p.len() <= 1 {
                    (p, Form::Wide(9))
                } else {
                    (p, f)
                }
            })
            .collect();
        let h = fx.rewrite(&fx.header, &plan);
        check(&fx, &h).unwrap_or_else(|e| panic!("{}: {e}", fx.name));
    }
}

// ---------------------------------------------------------------------------
// tampering is still caught
// ---------------------------------------------------------------------------

/// A non-canonical header with one field changed decodes and fails KES.
#[test]
fn a_tampered_field_fails_kes() {
    for fx in all() {
        let plan = fx.everything();
        // the block number (kept at the same 9-byte head width)
        let mut t = fx.header.clone();
        let Item::Uint(v) = get_mut(&mut t, &[0, 0]) else {
            unreachable!()
        };
        *v += 1;
        let r = check(&fx, &fx.rewrite(&t, &plan));
        assert!(
            matches!(&r, Err(e) if e.starts_with("kes")),
            "{}: block number +1: {r:?}",
            fx.name
        );
        // one byte of the body hash
        let mut t = fx.header.clone();
        let hash_at = if fx.tpraos { 8 } else { 7 };
        let Item::Bytes(b) = get_mut(&mut t, &[0, hash_at]) else {
            unreachable!()
        };
        b[0] ^= 1;
        let r = check(&fx, &fx.rewrite(&t, &plan));
        assert!(
            matches!(&r, Err(e) if e.starts_with("kes")),
            "{}: body hash: {r:?}",
            fx.name
        );
        // the protocol minor
        let mut t = fx.header.clone();
        let minor = fx.int_paths()[6].clone();
        let Item::Uint(v) = get_mut(&mut t, &minor) else {
            unreachable!()
        };
        *v += 1;
        let r = check(&fx, &fx.rewrite(&t, &plan));
        assert!(
            matches!(&r, Err(e) if e.starts_with("kes")),
            "{}: protocol minor +1: {r:?}",
            fx.name
        );
    }
}

// ---------------------------------------------------------------------------
// forms Haskell's decoder refuses are refused at decode
// ---------------------------------------------------------------------------

fn decode_err(fx: &Fixture, header: &[u8], what: &str) {
    let r = decode_block(&fx.splice(header));
    assert!(r.is_err(), "{}: {what} must not decode", fx.name);
    let mut wrapped = vec![0x82, fx.era - 1, 0xd8, 0x18, 0x5a];
    wrapped.extend((header.len() as u32).to_be_bytes());
    wrapped.extend_from_slice(header);
    assert!(
        decode_wire_wrapped_block_header(&wrapped).is_err(),
        "{}: {what} must not decode as a wrapped header",
        fx.name
    );
}

/// `decodeBytes` below decoder version 12 is definite only (`decodeBytesDefinite`): no
/// header byte string (keys, hashes, VRF output and proof, opcert sigma, KES signature) may
/// be indefinite in any era up to Conway.
#[test]
fn indefinite_byte_strings_are_refused_below_version_12() {
    for fx in all() {
        for p in fx.bytes_paths() {
            let h = fx.rewrite(&fx.header, &vec![(p.clone(), Form::IndefBytes)]);
            decode_err(&fx, &h, &format!("indefinite bytes at {p:?}"));
        }
    }
}

/// `CertifiedVRF` is `enforceSize 2` (`decodeListLen`): definite only.
#[test]
fn an_indefinite_vrf_certificate_is_refused() {
    for fx in all() {
        let vrf: &[usize] = if fx.tpraos { &[5, 6] } else { &[5] };
        for &i in vrf {
            for form in [Form::Indef, Form::IndefRecD] {
                let h = fx.rewrite(&fx.header, &vec![(vec![0, i], form)]);
                decode_err(&fx, &h, &format!("{form:?} VRF certificate {i}"));
            }
        }
    }
}

/// The record forms the other decoder family uses are refused: a TPraos record is
/// field-reading (`9f ff <fields>` fails), a Praos `RecD` record is break-first
/// (`9f <fields> ff` fails).
#[test]
fn the_wrong_indefinite_record_form_is_refused() {
    for fx in all() {
        let wrong = if fx.tpraos {
            Form::IndefRecD
        } else {
            Form::Indef
        };
        for p in [vec![], vec![0]] {
            let h = fx.rewrite(&fx.header, &vec![(p.clone(), wrong)]);
            decode_err(&fx, &h, &format!("{wrong:?} at {p:?}"));
        }
    }
}

/// `decodeWord32` refuses a value above `0xffffffff` (body size, protocol minor), and
/// `mkVersion32` a protocol major above `MaxVersion` (13).
#[test]
fn word32_and_version_bounds_are_enforced_at_decode() {
    for fx in all() {
        let ints = fx.int_paths();
        let set = |path: &Vec<usize>, v: u64| {
            let mut t = fx.header.clone();
            *get_mut(&mut t, path) = Item::Uint(v);
            fx.rewrite(&t, &Vec::new())
        };
        // body size and protocol minor: 2^32 does not decode, 2^32 - 1 does (and fails KES)
        for (path, what) in [(&ints[2], "body size"), (&ints[6], "protocol minor")] {
            decode_err(&fx, &set(path, 1 << 32), &format!("{what} 2^32"));
            let r = check(&fx, &set(path, u64::from(u32::MAX)));
            assert!(
                matches!(&r, Err(e) if e.starts_with("kes")),
                "{}: {what} u32::MAX decodes: {r:?}",
                fx.name
            );
        }
        // protocol major: 14 does not decode, 13 does (and fails KES)
        decode_err(&fx, &set(&ints[5], 14), "protocol major 14");
        let r = check(&fx, &set(&ints[5], 13));
        assert!(
            matches!(&r, Err(e) if e.starts_with("kes")),
            "{}: protocol major 13 decodes: {r:?}",
            fx.name
        );
    }
}

/// From decoder version 12 (Dijkstra) `decodeBytes` also takes the indefinite chunked form:
/// a Praos header decoded as Dijkstra accepts indefinite byte strings, and the re-encoded
/// body still verifies.
#[test]
fn indefinite_byte_strings_decode_from_version_12() {
    for fx in all().into_iter().filter(|f| !f.tpraos) {
        let plan: Plan = fx
            .bytes_paths()
            .into_iter()
            .map(|p| (p, Form::IndefBytes))
            .collect();
        let h = fx.rewrite(&fx.header, &plan);
        // HFC index 7 is Dijkstra
        let mut wrapped = vec![0x82, 0x07, 0xd8, 0x18, 0x5a];
        wrapped.extend((h.len() as u32).to_be_bytes());
        wrapped.extend_from_slice(&h);
        let d = decode_wire_wrapped_block_header(&wrapped)
            .unwrap_or_else(|e| panic!("{}: Dijkstra indefinite bytes: {e}", fx.name));
        assert_eq!(d.header_hash, blake2b_256(&h));
        consensus()
            .verify_kes_signature(&d)
            .unwrap_or_else(|e| panic!("{}: {e}", fx.name));
        // and the same bytes as Conway (HFC index 6) do not decode
        wrapped[1] = 0x06;
        assert!(decode_wire_wrapped_block_header(&wrapped).is_err());
    }
}

fn wrap(hfc: u8, header: &[u8]) -> Vec<u8> {
    let mut w = vec![0x82, hfc, 0xd8, 0x18, 0x5a];
    w.extend((header.len() as u32).to_be_bytes());
    w.extend_from_slice(header);
    w
}

/// The pinned Praos `HeaderBody` has exactly ten fields in every era, Dijkstra included
/// (`ShelleyBlock (Praos c) DijkstraEra`, ouroboros-consensus 82ecba32 `Cardano/Block.hs:256`;
/// `RecD HeaderBody`, `Praos/BlockHeader.hs:203-216`). An 11th element (a `prevNonce`, null
/// or a hash) appended to an honest header would sit outside the ten-field KES message, so it
/// must be refused at decode, under the Conway and the Dijkstra tag alike.
#[test]
fn an_eleventh_header_body_element_is_refused() {
    for fx in all().into_iter().filter(|f| !f.tpraos) {
        for extra in [Item::Null, Item::Bytes(vec![0x42; 32])] {
            let mut t = fx.header.clone();
            let Item::Array(fields) = get_mut(&mut t, &[0]) else {
                unreachable!()
            };
            fields.push(extra.clone());
            for plan in [Vec::new(), vec![(vec![0], Form::Wide(2))]] {
                let h = fx.rewrite(&t, &plan);
                decode_err(&fx, &h, &format!("an 11th element {extra:?}"));
                for hfc in [6u8, 7] {
                    assert!(
                        decode_wire_wrapped_block_header(&wrap(hfc, &h)).is_err(),
                        "{}: hfc {hfc}: an 11th element {extra:?}",
                        fx.name
                    );
                }
            }
            // and the honest ten-field header still decodes under both tags
            for hfc in [6u8, 7] {
                let d = decode_wire_wrapped_block_header(&wrap(hfc, fx.header_bytes())).unwrap();
                consensus().verify_kes_signature(&d).unwrap();
            }
        }
    }
}

/// The decode → re-encode round trip is injective over every accepted shape: `PrevHash`
/// distinguishes `null` (genesis) from a block hash, so a 32-zero-byte block hash, which
/// dugite's `Hash32::ZERO` sentinel would collapse into `null`, is refused; and a genesis
/// `null` substituted for a real predecessor decodes but fails KES.
#[test]
fn prev_hash_null_and_zero_bytes_are_not_confused() {
    for fx in all() {
        let mut zero = fx.header.clone();
        *get_mut(&mut zero, &[0, 2]) = Item::Bytes(vec![0; 32]);
        decode_err(
            &fx,
            &fx.rewrite(&zero, &Vec::new()),
            "an all-zero prev hash",
        );

        if *get(&fx.header, &[0, 2]) == Item::Null {
            continue; // the fixture already follows genesis
        }
        let mut null = fx.header.clone();
        *get_mut(&mut null, &[0, 2]) = Item::Null;
        let r = check(&fx, &fx.rewrite(&null, &Vec::new()));
        assert!(
            matches!(&r, Err(e) if e.starts_with("kes")),
            "{}: null prev hash: {r:?}",
            fx.name
        );
    }
}
