//! Native-script outer-array size (`matchSize`) and the Shelley tag set, in every era and at
//! every site a native script can occur.
//!
//! cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5:
//!
//! ```haskell
//! -- libs/cardano-ledger-binary/src/Cardano/Ledger/Binary/Decoding/Decoder.hs:670-675
//! decodeRecordSum name decoder =
//!   snd <$> do
//!     decodeListLike name (decodeWord >>= decoder) $ \(size, _) n ->
//!       matchSize (Text.pack "Sum " <> name) size n
//! -- Decoder.hs:1408-1416: matchSize fails unless the two sizes are equal.
//! ```
//!
//! * Allegra's `Timelock` is `decode (Summands "TimelockRaw" decRaw)`
//!   (`Allegra/Scripts.hs:235-245`), and `Summands` is `decodeRecordSum`
//!   (`Decoding/Coders.hs:479,514`), so a definite outer array must declare exactly the
//!   constructor's element count. Mary, Alonzo, Babbage and Conway use the same type
//!   (`type NativeScript <Era> = Timelock <Era>`), with no era or version branch.
//! * Shelley's `MultiSig` is `decodeRecordSum "MultiSig"` (`Shelley/Scripts.hs:264-277`)
//!   with cases 0-3 and `k -> invalidKey k`: tags 4 and 5 are Allegra constructors.
//! * Auxiliary-data scripts reach the same decoder: `decodeStrictSeq decCBOR`
//!   (`Alonzo/TxAuxData.hs:245-257`, `Allegra/TxAuxData.hs:189-210`).
//!
//! The scripts are driven through `decode_transaction` at the three sites (witness set,
//! both auxiliary-data forms, output reference script). The generated corpus is checked
//! against an independent model of the grammar, and can be dumped (set
//! `DUGITE_NS_CORPUS_OUT`) to compare two decoders on the same bytes.

use dugite_serialization::decode_transaction;

const SHELLEY: u16 = 1;
const ALONZO: u16 = 4;
const BABBAGE: u16 = 5;
const CONWAY: u16 = 6;
const DIJKSTRA: u16 = 7;
const ERAS: [u16; 7] = [SHELLEY, 2, 3, ALONZO, BABBAGE, CONWAY, DIJKSTRA];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Site {
    Witness,
    ReferenceScript,
    AuxShelleyMa,
    AuxPostAlonzo,
}

const SITES: [Site; 4] = [
    Site::Witness,
    Site::ReferenceScript,
    Site::AuxShelleyMa,
    Site::AuxPostAlonzo,
];

/// Whether `site` exists in `era` (a reference script needs Babbage's output map form; the
/// post-Alonzo auxiliary-data form needs Alonzo; Shelley's auxiliary data has no scripts).
fn site_exists(era: u16, site: Site) -> bool {
    match site {
        Site::Witness => true,
        Site::ReferenceScript => era >= BABBAGE,
        Site::AuxShelleyMa => era >= 2,
        Site::AuxPostAlonzo => era >= ALONZO,
    }
}

// ── CBOR helpers ────────────────────────────────────────────────────────────────────────

fn head(major: u8, n: u64) -> Vec<u8> {
    let m = major << 5;
    match n {
        0..=23 => vec![m | n as u8],
        24..=0xff => vec![m | 24, n as u8],
        0x100..=0xffff => vec![m | 25, (n >> 8) as u8, n as u8],
        _ => {
            let mut v = vec![m | 26];
            v.extend_from_slice(&(n as u32).to_be_bytes());
            v
        }
    }
}

fn bytes_item(b: &[u8]) -> Vec<u8> {
    let mut v = head(2, b.len() as u64);
    v.extend_from_slice(b);
    v
}

// ── scripts ─────────────────────────────────────────────────────────────────────────────

/// How a node's outer array is written.
#[derive(Clone, Copy, Debug)]
enum Outer {
    /// Declared exactly as the constructor requires.
    Right,
    /// Indefinite length, closed by a break.
    Indef,
    /// Declared `actual + delta`. With `pad`, `delta > 0` is backed by that many filler
    /// elements (`00`), so the array is well-formed CBOR; without, the elements are the
    /// constructor's own and the header lies.
    Wrong { delta: i8, pad: bool },
}

#[derive(Clone, Debug)]
enum Kind {
    Pubkey([u8; 28]),
    All(Vec<Node>),
    Any(Vec<Node>),
    NOf(u32, Vec<Node>),
    Before(u64),
    After(u64),
    Guard([u8; 28]),
}

#[derive(Clone, Debug)]
struct Node {
    kind: Kind,
    outer: Outer,
    /// Whether the CHILDREN list of a container is indefinite (always legal).
    children_indef: bool,
}

impl Node {
    fn new(kind: Kind) -> Self {
        Node {
            kind,
            outer: Outer::Right,
            children_indef: false,
        }
    }

    /// The number of elements the constructor's array holds, tag included.
    fn actual(&self) -> u64 {
        match self.kind {
            Kind::NOf(..) => 3,
            _ => 2,
        }
    }

    fn tag(&self) -> u64 {
        match self.kind {
            Kind::Pubkey(_) => 0,
            Kind::All(_) => 1,
            Kind::Any(_) => 2,
            Kind::NOf(..) => 3,
            Kind::Before(_) => 4,
            Kind::After(_) => 5,
            Kind::Guard(_) => 6,
        }
    }

    fn encode(&self) -> Vec<u8> {
        let actual = self.actual();
        let mut out = Vec::new();
        let mut filler = 0u64;
        match self.outer {
            Outer::Right => out.extend(head(4, actual)),
            Outer::Indef => out.push(0x9f),
            Outer::Wrong { delta, pad } => {
                let declared = (actual as i64 + delta as i64).max(0) as u64;
                out.extend(head(4, declared));
                if pad && delta > 0 {
                    filler = delta as u64;
                }
            }
        }
        out.extend(head(0, self.tag()));
        match &self.kind {
            Kind::Pubkey(h) => out.extend(bytes_item(h)),
            Kind::All(c) | Kind::Any(c) => out.extend(Self::children(c, self.children_indef)),
            Kind::NOf(n, c) => {
                out.extend(head(0, *n as u64));
                out.extend(Self::children(c, self.children_indef));
            }
            Kind::Before(s) | Kind::After(s) => out.extend(head(0, *s)),
            Kind::Guard(h) => {
                out.push(0x82);
                out.push(0x00);
                out.extend(bytes_item(h));
            }
        }
        out.extend(std::iter::repeat_n(0x00, filler as usize));
        if matches!(self.outer, Outer::Indef) {
            out.push(0xff);
        }
        out
    }

    fn children(c: &[Node], indef: bool) -> Vec<u8> {
        let mut v = if indef {
            vec![0x9f]
        } else {
            head(4, c.len() as u64)
        };
        for n in c {
            v.extend(n.encode());
        }
        if indef {
            v.push(0xff);
        }
        v
    }

    /// The model: does the Haskell decoder of `era_id` accept this script?
    fn accepted_by(&self, era_id: u16) -> bool {
        let tag_ok = match self.tag() {
            0..=3 => true,
            4 | 5 => era_id != SHELLEY,
            _ => era_id == DIJKSTRA,
        };
        let size_ok = match self.outer {
            Outer::Right | Outer::Indef => true,
            Outer::Wrong { delta, .. } => delta == 0,
        };
        let kids_ok = match &self.kind {
            Kind::All(c) | Kind::Any(c) | Kind::NOf(_, c) => {
                c.iter().all(|n| n.accepted_by(era_id))
            }
            _ => true,
        };
        tag_ok && size_ok && kids_ok
    }

    /// Whether any node declares the wrong size.
    fn has_size_violation(&self) -> bool {
        let here = matches!(self.outer, Outer::Wrong { delta, .. } if delta != 0);
        here || match &self.kind {
            Kind::All(c) | Kind::Any(c) | Kind::NOf(_, c) => c.iter().any(Node::has_size_violation),
            _ => false,
        }
    }

    /// Whether any node is a tag-4/5 timelock.
    fn has_timelock(&self) -> bool {
        matches!(self.kind, Kind::Before(_) | Kind::After(_))
            || match &self.kind {
                Kind::All(c) | Kind::Any(c) | Kind::NOf(_, c) => c.iter().any(Node::has_timelock),
                _ => false,
            }
    }
}

// ── transactions ────────────────────────────────────────────────────────────────────────

/// An output `{0: addr, 1: 0, 3: #6.24(bytes .cbor [0, script])}`.
fn ref_script_output(script: &[u8]) -> Vec<u8> {
    let mut inner = vec![0x82, 0x00];
    inner.extend_from_slice(script);
    let mut o = vec![0xa3, 0x00, 0x58, 0x1d, 0x61];
    o.extend_from_slice(&[0xbb; 28]);
    o.extend_from_slice(&[0x01, 0x00, 0x03, 0xd8, 0x18]);
    o.extend(bytes_item(&inner));
    o
}

/// `(body, witness set, aux data or None)` for a transaction carrying `script` at `site`.
fn parts(script: &[u8], site: Site) -> (Vec<u8>, Vec<u8>, Option<Vec<u8>>) {
    let mut body = vec![0xa4, 0x00, 0x80, 0x01];
    let mut wits = vec![0xa0];
    let mut aux = None;
    match site {
        Site::Witness => {
            body.push(0x80);
            wits = vec![0xa1, 0x01, 0x81];
            wits.extend_from_slice(script);
        }
        Site::ReferenceScript => {
            body.push(0x81);
            body.extend(ref_script_output(script));
        }
        Site::AuxShelleyMa => {
            body.push(0x80);
            let mut a = vec![0x82, 0xa0, 0x81];
            a.extend_from_slice(script);
            aux = Some(a);
        }
        Site::AuxPostAlonzo => {
            body.push(0x80);
            let mut a = vec![0xd9, 0x01, 0x03, 0xa1, 0x01, 0x81];
            a.extend_from_slice(script);
            aux = Some(a);
        }
    }
    body.extend_from_slice(&[0x02, 0x00, 0x03, 0x00]); // fee, then the Shelley-required ttl (#1219)
    (body, wits, aux)
}

fn tx_bytes(era_id: u16, script: &[u8], site: Site) -> Vec<u8> {
    let (body, wits, aux) = parts(script, site);
    // `isValid` exists from Alonzo to Conway; Shelley..Mary (`ShelleyTx`) and Dijkstra have none.
    let has_is_valid = (4..=6).contains(&era_id);
    let mut v = vec![if has_is_valid { 0x84 } else { 0x83 }];
    v.extend(body);
    v.extend(wits);
    if has_is_valid {
        v.push(0xf5);
    }
    v.extend(aux.unwrap_or_else(|| vec![0xf6]));
    v
}

fn decodes(era_id: u16, script: &[u8], site: Site) -> bool {
    decode_transaction(era_id, &tx_bytes(era_id, script, site)).is_ok()
}

fn leaf_after(slot: u64) -> Node {
    Node::new(Kind::After(slot))
}

fn with_outer(mut n: Node, outer: Outer) -> Node {
    n.outer = outer;
    n
}

// ── the reported defect ─────────────────────────────────────────────────────────────────

/// `83 05 19 07d0 00` is `[5, 2000, 0]`: `InvalidHereafter` declared with three elements.
const ISSUE_SCRIPT: [u8; 5] = [0x83, 0x05, 0x19, 0x07, 0xd0];

fn issue_script() -> Vec<u8> {
    let mut v = ISSUE_SCRIPT.to_vec();
    v.push(0x00);
    v
}

/// The Conway transaction that was admitted: the over-long script sits in the auxiliary
/// data, in both of its forms.
#[test]
fn conway_aux_data_script_with_a_wrong_declared_size_is_refused() {
    for site in [Site::AuxShelleyMa, Site::AuxPostAlonzo] {
        let r = decode_transaction(CONWAY, &tx_bytes(CONWAY, &issue_script(), site));
        let err = r.expect_err(&format!("Conway {site:?}: [5, 2000, 0] must not decode"));
        assert!(
            err.to_string().contains("declared array(3)"),
            "Conway {site:?}: expected the matchSize error, got: {err}"
        );
    }
    // Control: the same transaction with the correctly sized script decodes.
    let ok = leaf_after(2000).encode();
    for site in [Site::AuxShelleyMa, Site::AuxPostAlonzo] {
        assert!(decodes(CONWAY, &ok, site), "Conway {site:?} control");
    }
}

/// Every era refuses a wrong declared size at every site that exists in it, whether the
/// header is too small, or too large with or without elements to back it.
#[test]
fn every_era_and_site_refuses_a_wrong_declared_size() {
    let bad: Vec<(&str, Node)> = vec![
        (
            "leaf declared 3 with a filler element",
            with_outer(
                leaf_after(2000),
                Outer::Wrong {
                    delta: 1,
                    pad: true,
                },
            ),
        ),
        (
            "leaf declared 3, no filler",
            with_outer(
                leaf_after(2000),
                Outer::Wrong {
                    delta: 1,
                    pad: false,
                },
            ),
        ),
        (
            "leaf declared 1",
            with_outer(
                leaf_after(2000),
                Outer::Wrong {
                    delta: -1,
                    pad: false,
                },
            ),
        ),
        (
            "pubkey declared 3",
            with_outer(
                Node::new(Kind::Pubkey([7; 28])),
                Outer::Wrong {
                    delta: 1,
                    pad: true,
                },
            ),
        ),
        (
            "all declared 3",
            with_outer(
                Node::new(Kind::All(vec![])),
                Outer::Wrong {
                    delta: 1,
                    pad: true,
                },
            ),
        ),
        (
            "any declared 1",
            with_outer(
                Node::new(Kind::Any(vec![])),
                Outer::Wrong {
                    delta: -1,
                    pad: false,
                },
            ),
        ),
        (
            "n-of-k declared 2",
            with_outer(
                Node::new(Kind::NOf(1, vec![])),
                Outer::Wrong {
                    delta: -1,
                    pad: false,
                },
            ),
        ),
        (
            "n-of-k declared 4",
            with_outer(
                Node::new(Kind::NOf(1, vec![])),
                Outer::Wrong {
                    delta: 1,
                    pad: true,
                },
            ),
        ),
        (
            "nested leaf declared 3",
            Node::new(Kind::All(vec![with_outer(
                leaf_after(5),
                Outer::Wrong {
                    delta: 1,
                    pad: true,
                },
            )])),
        ),
    ];
    for era in ERAS {
        for site in SITES {
            if !site_exists(era, site) {
                continue;
            }
            for (name, n) in &bad {
                assert!(
                    !decodes(era, &n.encode(), site),
                    "era {era} {site:?}: {name} must be refused"
                );
            }
        }
    }
}

/// The checks above refuse for the size alone: the same shapes with the right size decode
/// in every era and at every site (Shelley has no tag 4/5, so its control is tag 2).
#[test]
fn correctly_sized_scripts_decode_in_every_era_and_site() {
    let good = |era: u16| -> Vec<Node> {
        let mut v = vec![
            Node::new(Kind::Pubkey([7; 28])),
            Node::new(Kind::All(vec![])),
            Node::new(Kind::Any(vec![Node::new(Kind::Pubkey([1; 28]))])),
            Node::new(Kind::NOf(1, vec![Node::new(Kind::Pubkey([1; 28]))])),
            with_outer(Node::new(Kind::Pubkey([7; 28])), Outer::Indef),
            Node {
                kind: Kind::All(vec![Node::new(Kind::Pubkey([2; 28]))]),
                outer: Outer::Indef,
                children_indef: true,
            },
        ];
        if era != SHELLEY {
            v.push(leaf_after(2000));
            v.push(Node::new(Kind::Before(7)));
            v.push(Node::new(Kind::All(vec![
                leaf_after(1),
                Node::new(Kind::Before(2)),
            ])));
        }
        if era == DIJKSTRA {
            v.push(Node::new(Kind::Guard([3; 28])));
        }
        v
    };
    for era in ERAS {
        for site in SITES {
            if !site_exists(era, site) {
                continue;
            }
            for n in good(era) {
                assert!(
                    decodes(era, &n.encode(), site),
                    "era {era} {site:?}: {n:?} must decode"
                );
            }
        }
    }
}

/// Shelley's `MultiSig` has tags 0-3 only; Allegra and every later era accept 4 and 5.
#[test]
fn shelley_refuses_timelock_tags_and_allegra_accepts_them() {
    for node in [Node::new(Kind::Before(100)), leaf_after(200)] {
        let s = node.encode();
        assert!(
            !decodes(SHELLEY, &s, Site::Witness),
            "Shelley must refuse {node:?}"
        );
        // Nested, so a refusal cannot come from the top-level shape.
        let nested = Node::new(Kind::Any(vec![node.clone()])).encode();
        assert!(
            !decodes(SHELLEY, &nested, Site::Witness),
            "Shelley must refuse {node:?} when nested"
        );
        for era in [2, 3, ALONZO, BABBAGE, CONWAY, DIJKSTRA] {
            for site in SITES {
                if site_exists(era, site) {
                    assert!(
                        decodes(era, &s, site),
                        "era {era} {site:?} accepts {node:?}"
                    );
                    assert!(
                        decodes(era, &nested, site),
                        "era {era} {site:?} accepts nested {node:?}"
                    );
                }
            }
        }
    }
}

// ── the generated corpus ────────────────────────────────────────────────────────────────

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn gen_node(rng: &mut Rng, depth: u32) -> Node {
    let container = depth > 0 && rng.below(10) < 4;
    let kind = if container {
        let kids = (0..rng.below(4))
            .map(|_| gen_node(rng, depth - 1))
            .collect::<Vec<_>>();
        match rng.below(3) {
            0 => Kind::All(kids),
            1 => Kind::Any(kids),
            _ => Kind::NOf(rng.below(4) as u32, kids),
        }
    } else {
        let mut h = [0u8; 28];
        for b in &mut h {
            *b = rng.below(256) as u8;
        }
        match rng.below(7) {
            0 | 1 => Kind::Pubkey(h),
            2 | 3 => Kind::Before(rng.below(100_000)),
            4 | 5 => Kind::After(rng.below(100_000)),
            _ => Kind::Guard(h),
        }
    };
    let outer = match rng.below(20) {
        0..=13 => Outer::Right,
        14 | 15 => Outer::Indef,
        16 => Outer::Wrong {
            delta: 1,
            pad: true,
        },
        17 => Outer::Wrong {
            delta: 1,
            pad: false,
        },
        18 => Outer::Wrong {
            delta: -1,
            pad: false,
        },
        _ => Outer::Wrong {
            delta: 2,
            pad: true,
        },
    };
    Node {
        kind,
        outer,
        children_indef: rng.below(4) == 0,
    }
}

/// The corpus: every script, at every site that exists in every era. Each verdict is
/// compared with the model of the Haskell grammar. Set `DUGITE_NS_CORPUS_OUT` to dump
/// `era \t site \t flags \t verdict \t hex` lines for a decoder-to-decoder comparison.
#[test]
fn generated_corpus_matches_the_grammar() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut dump = String::new();
    let mut mismatches: Vec<String> = Vec::new();
    let (mut accepted, mut refused, mut by_size, mut by_tag) = (0u32, 0u32, 0u32, 0u32);
    for _ in 0..1500 {
        let node = gen_node(&mut rng, 3);
        let script = node.encode();
        for era in ERAS {
            for site in SITES {
                if !site_exists(era, site) {
                    continue;
                }
                let got = decodes(era, &script, site);
                let want = node.accepted_by(era);
                if got != want {
                    mismatches.push(format!(
                        "era {era} {site:?}: model says accepted={want}, decoder accepted={got}\nscript {}",
                        hex::encode(&script)
                    ));
                }
                if want {
                    accepted += 1;
                } else {
                    refused += 1;
                    if node.has_size_violation() {
                        by_size += 1;
                    }
                }
                if node.has_timelock() && era == SHELLEY {
                    by_tag += 1;
                }
                dump.push_str(&format!(
                    "{era}\t{site:?}\tsize={}\ttimelock={}\t{}\t{}\n",
                    u8::from(node.has_size_violation()),
                    u8::from(node.has_timelock()),
                    if got { "accept" } else { "refuse" },
                    hex::encode(&script)
                ));
            }
        }
    }
    if let Ok(path) = std::env::var("DUGITE_NS_CORPUS_OUT") {
        std::fs::write(path, dump).unwrap();
    }
    assert!(
        mismatches.is_empty(),
        "{} verdicts differ from the grammar; first: {}",
        mismatches.len(),
        mismatches[0]
    );
    // The corpus must exercise both verdicts and both rejection causes.
    assert!(accepted > 5000, "accepted cases: {accepted}");
    assert!(refused > 5000, "refused cases: {refused}");
    assert!(by_size > 1000, "size-violation cases: {by_size}");
    assert!(by_tag > 100, "Shelley timelock cases: {by_tag}");
}
