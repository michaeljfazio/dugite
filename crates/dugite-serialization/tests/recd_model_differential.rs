//! An independent byte-level model of Haskell's record combinators, differential-tested against
//! every dugite decoder the `RecD` fix touches.
//!
//! The model below is written from `cardano-ledger-binary` at `f649f975` (`Coders.hs:482`,
//! `Decoder.hs:700-740`) and shares no code with dugite. It parses BYTES against a type
//! schema, with these combinators:
//!
//! ```text
//! decodeRecordNamed / decodeRecordSum  field-reading:  9f <fields> ff, or array(n)
//! RecD (decoder version < 12)          break first:    9f ff <fields>, or array(n)
//! RecD (version >= 12 where gated)     field-reading
//! decodeListLenOf n                    definite array(n) only; the fields are NOT counted
//! ```
//!
//! Each case builds one wire encoding from a schema tree by choosing, per record node, the
//! definite form, the indefinite field-reading form (`9f <fields> ff`) or the indefinite
//! break-first form (`9f ff <fields>`). The model decides accept or reject by parsing the
//! bytes; dugite decides through `decode_transaction`, `decode_block`, `decode_block_minimal`
//! and `decode_wrapped_block_header`. The two must agree on every case: a case the model
//! accepts and dugite rejects is the replay wedge this test exists to exclude, the converse is
//! a leniency Haskell does not have.

use dugite_serialization::{
    decode_block, decode_block_minimal, decode_transaction, decode_wrapped_block_header,
};

// ---------------------------------------------------------------------------
// The schema
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum K {
    /// `decodeRecordNamed` / `decodeRecordSum` / `CBORGroup` / `Summands`: field-reading.
    Named,
    /// `RecD` Haskell does NOT version-gate: always break-first.
    RecD,
    /// `RecD` below decoder version 12, a field-reading `decodeRecordNamed` from it.
    RecDGated,
    /// `decodeListLenOf n`: a definite head only; the fields are not counted.
    Exact,
}

#[derive(Clone, Debug)]
enum Ty {
    /// One opaque, complete CBOR item (no record inside it).
    Leaf(Vec<u8>),
    Rec(K, Vec<Ty>),
    /// A plain list (`decodeList`): definite here.
    Seq(Vec<Ty>),
    /// A plain map: definite here.
    MapOf(Vec<(Ty, Ty)>),
    /// A SparseKeyed map: uint key to value, definite here.
    Sparse(Vec<(u64, Ty)>),
    /// `tag(24) bytes(<encoding of the inner type>)`.
    Embedded(Box<Ty>),
}

fn leaf(b: Vec<u8>) -> Ty {
    Ty::Leaf(b)
}
fn rec(k: K, f: Vec<Ty>) -> Ty {
    Ty::Rec(k, f)
}

// ---------------------------------------------------------------------------
// Encoding: one form per record node
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Form {
    /// `array(n) <fields>`
    Definite,
    /// `9f <fields> ff`
    IndefAfter,
    /// `9f ff <fields>`
    IndefBreakFirst,
}

fn head(major: u8, n: u64) -> Vec<u8> {
    let m = major << 5;
    if n < 24 {
        vec![m | n as u8]
    } else if n < 256 {
        vec![m | 24, n as u8]
    } else {
        let mut v = vec![m | 25];
        v.extend((n as u16).to_be_bytes());
        v
    }
}

/// Number of record nodes in `t`, in the order `encode` consumes forms.
fn count_recs(t: &Ty) -> usize {
    match t {
        Ty::Leaf(_) => 0,
        Ty::Rec(_, f) => 1 + f.iter().map(count_recs).sum::<usize>(),
        Ty::Seq(f) => f.iter().map(count_recs).sum(),
        Ty::MapOf(p) => p.iter().map(|(k, v)| count_recs(k) + count_recs(v)).sum(),
        Ty::Sparse(p) => p.iter().map(|(_, v)| count_recs(v)).sum(),
        Ty::Embedded(i) => count_recs(i),
    }
}

fn encode(t: &Ty, forms: &[Form], next: &mut usize, out: &mut Vec<u8>) {
    match t {
        Ty::Leaf(b) => out.extend_from_slice(b),
        Ty::Seq(items) => {
            out.extend(head(4, items.len() as u64));
            for i in items {
                encode(i, forms, next, out);
            }
        }
        Ty::MapOf(pairs) => {
            out.extend(head(5, pairs.len() as u64));
            for (k, v) in pairs {
                encode(k, forms, next, out);
                encode(v, forms, next, out);
            }
        }
        Ty::Sparse(pairs) => {
            out.extend(head(5, pairs.len() as u64));
            for (k, v) in pairs {
                out.extend(head(0, *k));
                encode(v, forms, next, out);
            }
        }
        Ty::Embedded(inner) => {
            let mut b = Vec::new();
            encode(inner, forms, next, &mut b);
            out.extend([0xd8, 0x18]);
            out.extend(head(2, b.len() as u64));
            out.extend(b);
        }
        Ty::Rec(k, fields) => {
            let form = forms[*next];
            *next += 1;
            // `Exact` has no indefinite form at all: it keeps its definite head.
            let form = if *k == K::Exact { Form::Definite } else { form };
            match form {
                Form::Definite => out.extend(head(4, fields.len() as u64)),
                Form::IndefAfter => out.push(0x9f),
                Form::IndefBreakFirst => out.extend([0x9f, 0xff]),
            }
            for f in fields {
                encode(f, forms, next, out);
            }
            if form == Form::IndefAfter {
                out.push(0xff);
            }
        }
    }
}

fn encode_all(t: &Ty, forms: &[Form]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut next = 0;
    encode(t, forms, &mut next, &mut out);
    assert_eq!(next, forms.len(), "every form consumed");
    out
}

// ---------------------------------------------------------------------------
// The model: a byte-level parser of the combinators
// ---------------------------------------------------------------------------

struct Cur<'a> {
    b: &'a [u8],
    p: usize,
    /// The Haskell decoder version of this run.
    version: u8,
}

type R<T> = Result<T, String>;

enum Arg {
    Def(u64),
    Indef,
}

impl<'a> Cur<'a> {
    fn byte(&mut self) -> R<u8> {
        let v = *self.b.get(self.p).ok_or("eof")?;
        self.p += 1;
        Ok(v)
    }

    fn take(&mut self, n: usize) -> R<&'a [u8]> {
        let end = self.p.checked_add(n).ok_or("overflow")?;
        let s = self.b.get(self.p..end).ok_or("eof")?;
        self.p = end;
        Ok(s)
    }

    fn head(&mut self) -> R<(u8, Arg)> {
        let b = self.byte()?;
        let major = b >> 5;
        let info = b & 0x1f;
        let arg = match info {
            0..=23 => Arg::Def(info as u64),
            24 => Arg::Def(self.byte()? as u64),
            25 => Arg::Def(u16::from_be_bytes(self.take(2)?.try_into().unwrap()) as u64),
            26 => Arg::Def(u32::from_be_bytes(self.take(4)?.try_into().unwrap()) as u64),
            27 => Arg::Def(u64::from_be_bytes(self.take(8)?.try_into().unwrap())),
            31 => Arg::Indef,
            _ => return Err("reserved additional info".into()),
        };
        Ok((major, arg))
    }

    /// A generic structural skip of one item (no record semantics): used for leaves only.
    fn skip_item(&mut self) -> R<()> {
        let (major, arg) = self.head()?;
        match (major, arg) {
            (0 | 1, Arg::Def(_)) => Ok(()),
            (2 | 3, Arg::Def(n)) => self.take(n as usize).map(|_| ()),
            (4, Arg::Def(n)) => (0..n).try_for_each(|_| self.skip_item()),
            (5, Arg::Def(n)) => (0..n).try_for_each(|_| {
                self.skip_item()?;
                self.skip_item()
            }),
            (6, Arg::Def(_)) => self.skip_item(),
            (7, Arg::Def(_)) => Ok(()),
            (2..=5, Arg::Indef) => {
                while !self.break_or()? {
                    self.skip_item()?;
                    if major == 5 {
                        self.skip_item()?;
                    }
                }
                Ok(())
            }
            _ => Err("not an item".into()),
        }
    }

    // ---- cardano-binary / cardano-ledger-binary combinators ----

    /// `decodeBreakOr`
    fn break_or(&mut self) -> R<bool> {
        if self.b.get(self.p) == Some(&0xff) {
            self.p += 1;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// `decodeListLenOrIndef`
    fn list_len_or_indef(&mut self) -> R<Option<u64>> {
        match self.head()? {
            (4, Arg::Def(n)) => Ok(Some(n)),
            (4, Arg::Indef) => Ok(None),
            _ => Err("expected an array".into()),
        }
    }

    /// `decodeListLen` / `decodeListLenOf`: a definite head only.
    fn list_len(&mut self) -> R<u64> {
        match self.list_len_or_indef()? {
            Some(n) => Ok(n),
            None => Err("indefinite array where a definite one is required".into()),
        }
    }

    /// `decodeListLikeT` with a decoder that reads the fields AFTER the head is closed
    /// (`RecD`): the break is read before any field.
    fn parse_recd(&mut self, fields: &[Ty]) -> R<()> {
        match self.list_len_or_indef()? {
            Some(n) => {
                if n as usize != fields.len() {
                    return Err("matchSize".into());
                }
            }
            None => {
                if !self.break_or()? {
                    return Err("Excess terms in array".into());
                }
            }
        }
        fields.iter().try_for_each(|f| self.parse(f))
    }

    /// `decodeListLikeT` with a decoder that reads the fields inside the record
    /// (`decodeRecordNamed`, `decodeRecordSum`).
    fn parse_named(&mut self, fields: &[Ty]) -> R<()> {
        let len = self.list_len_or_indef()?;
        fields.iter().try_for_each(|f| self.parse(f))?;
        match len {
            Some(n) if n as usize == fields.len() => Ok(()),
            Some(_) => Err("matchSize".into()),
            None => {
                if self.break_or()? {
                    Ok(())
                } else {
                    Err("Excess terms in array".into())
                }
            }
        }
    }

    fn parse(&mut self, t: &Ty) -> R<()> {
        match t {
            Ty::Leaf(_) => self.skip_item(),
            Ty::Seq(items) => {
                let len = self.list_len_or_indef()?;
                if let Some(n) = len {
                    if n as usize != items.len() {
                        return Err("list length".into());
                    }
                }
                items.iter().try_for_each(|i| self.parse(i))?;
                if len.is_none() && !self.break_or()? {
                    return Err("list break".into());
                }
                Ok(())
            }
            Ty::MapOf(pairs) => match self.head()? {
                (5, Arg::Def(n)) if n as usize == pairs.len() => {
                    pairs.iter().try_for_each(|(k, v)| {
                        self.parse(k)?;
                        self.parse(v)
                    })
                }
                _ => Err("map".into()),
            },
            Ty::Sparse(pairs) => match self.head()? {
                (5, Arg::Def(n)) if n as usize == pairs.len() => {
                    pairs.iter().try_for_each(|(k, v)| match self.head()? {
                        (0, Arg::Def(got)) if got == *k => self.parse(v),
                        _ => Err("sparse key".into()),
                    })
                }
                _ => Err("sparse map".into()),
            },
            Ty::Embedded(inner) => {
                // `decodeNestedCborBytes` + `decodeFullDecoder`: tag 24, a byte string, and the
                // inner value must consume it exactly.
                match self.head()? {
                    (6, Arg::Def(24)) => {}
                    _ => return Err("tag 24".into()),
                }
                let n = match self.head()? {
                    (2, Arg::Def(n)) => n as usize,
                    _ => return Err("embedded bytes".into()),
                };
                let body = self.take(n)?;
                let mut c = Cur {
                    b: body,
                    p: 0,
                    version: self.version,
                };
                c.parse(inner)?;
                if c.p != body.len() {
                    return Err("DecoderErrorLeftover".into());
                }
                Ok(())
            }
            Ty::Rec(K::Named, f) => self.parse_named(f),
            Ty::Rec(K::RecD, f) => self.parse_recd(f),
            Ty::Rec(K::RecDGated, f) => {
                if self.version >= 12 {
                    self.parse_named(f)
                } else {
                    self.parse_recd(f)
                }
            }
            Ty::Rec(K::Exact, f) => {
                // `decodeListLenOf n` reads the head and checks the number. It never checks
                // that the fields consumed exactly n items.
                if self.list_len()? as usize != f.len() {
                    return Err("decodeListLenOf".into());
                }
                f.iter().try_for_each(|x| self.parse(x))
            }
        }
    }
}

fn model_accepts(t: &Ty, bytes: &[u8], version: u8) -> bool {
    let mut c = Cur {
        b: bytes,
        p: 0,
        version,
    };
    c.parse(t).is_ok() && c.p == bytes.len()
}

// ---------------------------------------------------------------------------
// Byte builders for the opaque leaves
// ---------------------------------------------------------------------------

fn uint(n: u64) -> Vec<u8> {
    head(0, n)
}
fn bstr(b: &[u8]) -> Vec<u8> {
    let mut v = head(2, b.len() as u64);
    v.extend_from_slice(b);
    v
}
fn tstr(s: &str) -> Vec<u8> {
    let mut v = head(3, s.len() as u64);
    v.extend_from_slice(s.as_bytes());
    v
}
fn hash(fill: u8) -> Vec<u8> {
    bstr(&[fill; 32])
}
fn hash28(fill: u8) -> Vec<u8> {
    bstr(&[fill; 28])
}
fn rat() -> Vec<u8> {
    vec![0xd8, 0x1e, 0x82, 0x01, 0x02]
}
fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.iter().flat_map(|p| p.iter().copied()).collect()
}

// ---------------------------------------------------------------------------
// The types (schema builders), each cited to its Haskell decoder
// ---------------------------------------------------------------------------

/// `Credential`: `decodeRecordSum "Credential"` (`Credential.hs:336`).
fn cred(kind: u64, fill: u8) -> Ty {
    rec(K::Named, vec![leaf(uint(kind)), leaf(hash28(fill))])
}

/// `Anchor`: `RecD` below 12 (`BaseTypes.hs:996`).
fn anchor() -> Ty {
    rec(
        K::RecDGated,
        vec![leaf(tstr("https://example.invalid/a")), leaf(hash(0x44))],
    )
}

fn opt_anchor(some: bool) -> Ty {
    if some {
        anchor()
    } else {
        leaf(vec![0xf6])
    }
}

/// `TxIn`: `decodeRecordNamed "TxIn" (const 2)` (`TxIn.hs:105`).
fn txin(fill: u8) -> Ty {
    rec(K::Named, vec![leaf(hash(fill)), leaf(uint(0))])
}

/// `MaryValue` pair: `RecD` below 12 (`Mary/Value.hs:298`).
fn mary_value() -> Ty {
    let ma = cat(&[&[0xa1], &hash28(0x22), &[0xa1, 0x41, 0x41, 0x01]]);
    rec(K::RecDGated, vec![leaf(uint(2_000_000)), leaf(ma)])
}

fn exunits() -> Ty {
    // `ExUnits` (`Plutus/ExUnits.hs:195`).
    rec(K::RecDGated, vec![leaf(uint(5)), leaf(uint(6))])
}

fn addr() -> Vec<u8> {
    let mut a = vec![0x61];
    a.extend([0x11u8; 28]);
    bstr(&a)
}

fn reward_addr() -> Vec<u8> {
    let mut a = vec![0xe1];
    a.extend([0x11u8; 28]);
    bstr(&a)
}

/// A native script: `decodeRecordSum "TimelockRaw"` / `"MultiSig"` (`Allegra/Scripts.hs:236`).
fn native_script() -> Ty {
    let sig = rec(K::Named, vec![leaf(uint(0)), leaf(hash28(0x33))]);
    let after = rec(K::Named, vec![leaf(uint(4)), leaf(uint(99))]);
    let mof = rec(
        K::Named,
        vec![
            leaf(uint(3)),
            leaf(uint(1)),
            Ty::Seq(vec![sig.clone(), after]),
        ],
    );
    rec(K::Named, vec![leaf(uint(1)), Ty::Seq(vec![sig, mof])])
}

/// Conway `TxOut`, map form, every field.
fn out_map_full() -> Ty {
    Ty::Sparse(vec![
        (0, leaf(addr())),
        (1, mary_value()),
        // datum_option: `decodeRecordSum "Datum"` (`Plutus/Data.hs:311`)
        (
            2,
            rec(
                K::Named,
                vec![leaf(uint(1)), Ty::Embedded(Box::new(leaf(uint(7))))],
            ),
        ),
        // script_ref: `#6.24 [0, native_script]`
        (
            3,
            Ty::Embedded(Box::new(rec(
                K::Named,
                vec![leaf(uint(0)), native_script()],
            ))),
        ),
    ])
}

/// Legacy array output (`decodeRecordNamed`-shaped), value a Mary pair.
fn out_legacy() -> Ty {
    rec(K::Named, vec![leaf(addr()), mary_value()])
}

fn drep(kind: u64) -> Ty {
    match kind {
        0 | 1 => rec(K::Named, vec![leaf(uint(kind)), leaf(hash28(0x66))]),
        _ => rec(K::Named, vec![leaf(uint(kind))]),
    }
}

fn relays() -> Ty {
    Ty::Seq(vec![
        rec(
            K::Named,
            vec![
                leaf(uint(0)),
                leaf(uint(3001)),
                leaf(vec![0xf6]),
                leaf(vec![0xf6]),
            ],
        ),
        rec(
            K::Named,
            vec![leaf(uint(1)), leaf(uint(3001)), leaf(tstr("r.example"))],
        ),
        rec(K::Named, vec![leaf(uint(2)), leaf(tstr("m.example"))]),
    ])
}

/// Certificates of Conway, or of Dijkstra, one of each shape that holds a record.
fn conway_certs(dijkstra: bool) -> Vec<Ty> {
    let c = |n| cred(0, n);
    vec![
        // 0 stake_registration, which Dijkstra has with a deposit only (7)
        if dijkstra {
            rec(K::Named, vec![leaf(uint(7)), c(1), leaf(uint(5))])
        } else {
            rec(K::Named, vec![leaf(uint(0)), c(1)])
        },
        // 3 pool_registration: `1 + 9` flat fields, relays, metadata
        rec(
            K::Named,
            vec![
                leaf(uint(3)),
                leaf(hash28(0x50)),
                leaf(hash(0x51)),
                leaf(uint(1)),
                leaf(uint(2)),
                leaf(rat()),
                leaf(reward_addr()),
                leaf(vec![0x80]),
                relays(),
                rec(
                    K::Named,
                    vec![leaf(tstr("https://p.invalid")), leaf(hash(0x52))],
                ),
            ],
        ),
        // 9 vote_deleg
        rec(K::Named, vec![leaf(uint(9)), c(2), drep(0)]),
        rec(K::Named, vec![leaf(uint(9)), c(3), drep(2)]),
        // 10 stake_vote_deleg
        rec(
            K::Named,
            vec![leaf(uint(10)), c(4), leaf(hash28(0x53)), drep(1)],
        ),
        // 14 auth_committee_hot
        rec(K::Named, vec![leaf(uint(14)), cred(1, 5), cred(0, 6)]),
        // 15 resign_committee_cold (anchor)
        rec(K::Named, vec![leaf(uint(15)), cred(0, 7), opt_anchor(true)]),
        // 16 reg_drep (anchor)
        rec(
            K::Named,
            vec![leaf(uint(16)), c(8), leaf(uint(500)), opt_anchor(true)],
        ),
        // 18 update_drep (anchor)
        rec(K::Named, vec![leaf(uint(18)), c(9), opt_anchor(true)]),
    ]
}

fn gov_action_id() -> Ty {
    // `GovActionId` (`Procedures.hs:182`)
    rec(K::RecDGated, vec![leaf(hash(0x55)), leaf(uint(0))])
}

fn proposal(action: Ty) -> Ty {
    // `ProposalProcedure` (`Procedures.hs:522`)
    rec(
        K::RecDGated,
        vec![leaf(uint(1_000_000)), leaf(reward_addr()), action, anchor()],
    )
}

fn ppu_with_records() -> Ty {
    let prices = rec(K::RecDGated, vec![leaf(rat()), leaf(rat())]);
    Ty::Sparse(vec![
        (19, prices),
        (20, exunits()),
        (21, exunits()),
        // PoolVotingThresholds (`PParams.hs:368`), DRepVotingThresholds (`PParams.hs:521`)
        (25, rec(K::Named, (0..5).map(|_| leaf(rat())).collect())),
        (26, rec(K::Named, (0..10).map(|_| leaf(rat())).collect())),
    ])
}

fn gov_actions() -> Vec<Ty> {
    let gid_or_null = || leaf(vec![0xf6]);
    vec![
        // 0 ParameterChange
        rec(
            K::Named,
            vec![
                leaf(uint(0)),
                gid_or_null(),
                ppu_with_records(),
                leaf(vec![0xf6]),
            ],
        ),
        // 1 HardForkInitiation [major, minor]
        rec(
            K::Named,
            vec![
                leaf(uint(1)),
                gov_action_id(),
                rec(K::Named, vec![leaf(uint(11)), leaf(uint(0))]),
            ],
        ),
        // 3 NoConfidence
        rec(K::Named, vec![leaf(uint(3)), gov_action_id()]),
        // 5 NewConstitution: `Constitution` (`Procedures.hs:985`)
        rec(
            K::Named,
            vec![
                leaf(uint(5)),
                gid_or_null(),
                rec(K::RecDGated, vec![anchor(), leaf(vec![0xf6])]),
            ],
        ),
        // 6 InfoAction
        rec(K::Named, vec![leaf(uint(6))]),
    ]
}

fn conway_body() -> Ty {
    body_with(conway_certs(false))
}

fn dijkstra_body() -> Ty {
    body_with(conway_certs(true))
}

fn body_with(certificates: Vec<Ty>) -> Ty {
    let voter = rec(K::Named, vec![leaf(uint(0)), leaf(hash28(0x66))]);
    // `VotingProcedure` (`Procedures.hs:456`)
    let vp = rec(K::RecDGated, vec![leaf(uint(1)), anchor()]);
    Ty::Sparse(vec![
        (0, Ty::Seq(vec![txin(0xa1), txin(0xa2)])),
        (1, Ty::Seq(vec![out_map_full(), out_legacy()])),
        (2, leaf(uint(200_000))),
        (4, Ty::Seq(certificates)),
        (13, Ty::Seq(vec![txin(0xa3)])),
        (16, out_map_full()),
        (18, Ty::Seq(vec![txin(0xa4)])),
        (
            19,
            Ty::MapOf(vec![(voter, Ty::MapOf(vec![(gov_action_id(), vp)]))]),
        ),
        (
            20,
            Ty::Seq(gov_actions().into_iter().map(proposal).collect()),
        ),
    ])
}

fn redeemers_list() -> Ty {
    // `decodeRecordNamed "Redeemer" redeemerLen` (`Alonzo/TxWits.hs:592`)
    Ty::Seq(vec![rec(
        K::Named,
        vec![leaf(uint(0)), leaf(uint(0)), leaf(uint(1)), exunits()],
    )])
}

fn redeemers_map() -> Ty {
    // key: the purpose-as-index record; value: `decodeListLenOf 2` over `(Data, ExUnits)`
    Ty::MapOf(vec![(
        rec(K::Named, vec![leaf(uint(0)), leaf(uint(0))]),
        rec(K::Exact, vec![leaf(uint(1)), exunits()]),
    )])
}

fn witness_set(redeemers: Ty) -> Ty {
    Ty::Sparse(vec![
        // `WitVKey`: `decodeRecordNamed "WitVKey" (const 2)`
        (
            0,
            Ty::Seq(vec![rec(
                K::Named,
                vec![leaf(bstr(&[0x01; 32])), leaf(bstr(&[0x02; 64]))],
            )]),
        ),
        (1, Ty::Seq(vec![native_script()])),
        // `BootstrapWitness`: `decodeRecordNamed ... (const 4)`
        (
            2,
            Ty::Seq(vec![rec(
                K::Named,
                vec![
                    leaf(bstr(&[0x03; 32])),
                    leaf(bstr(&[0x04; 64])),
                    leaf(bstr(&[0x05; 32])),
                    leaf(bstr(&[0xa0])),
                ],
            )]),
        ),
        (5, redeemers),
    ])
}

/// A tx root: `decodeRecordNamed "AlonzoTx" fst` (`Alonzo/Tx.hs:541`) with `n` present
/// children (the `isValid` flag omitted), or for Dijkstra `decodeDijkstraTopTx`.
fn conway_tx(body: Ty, ws: Ty) -> Ty {
    rec(K::Named, vec![body, ws, leaf(vec![0xf6])])
}

// ---------------------------------------------------------------------------
// The harness
// ---------------------------------------------------------------------------

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

const FORMS: [Form; 3] = [Form::Definite, Form::IndefAfter, Form::IndefBreakFirst];

/// Every form assignment worth running: all definite, every single record flipped to each
/// indefinite form, every record flipped to the SAME form at once, and seeded random mixes.
fn assignments(n: usize, seed: u64, randoms: usize) -> Vec<Vec<Form>> {
    let mut v = vec![vec![Form::Definite; n]];
    for i in 0..n {
        for f in [Form::IndefAfter, Form::IndefBreakFirst] {
            let mut a = vec![Form::Definite; n];
            a[i] = f;
            v.push(a);
        }
    }
    v.push(vec![Form::IndefAfter; n]);
    v.push(vec![Form::IndefBreakFirst; n]);
    let mut rng = Lcg(seed);
    for _ in 0..randoms {
        v.push((0..n).map(|_| FORMS[(rng.next() % 3) as usize]).collect());
    }
    v
}

#[derive(Default)]
struct Tally {
    cases: usize,
    model_accepts: usize,
    dugite_accepts: usize,
    /// model accepts, dugite rejects: the replay wedge
    wedge: Vec<String>,
    /// model rejects, dugite accepts: a leniency Haskell does not have
    lenient: Vec<String>,
}

impl Tally {
    fn record(&mut self, what: &str, forms: &[Form], model: bool, dugite: Result<(), String>) {
        self.cases += 1;
        self.model_accepts += model as usize;
        self.dugite_accepts += dugite.is_ok() as usize;
        let tag = |f: &[Form]| {
            f.iter()
                .map(|f| match f {
                    Form::Definite => 'D',
                    Form::IndefAfter => 'A',
                    Form::IndefBreakFirst => 'B',
                })
                .collect::<String>()
        };
        match (model, dugite) {
            (true, Err(e)) => self
                .wedge
                .push(format!("{what} forms={} dugite: {e}", tag(forms))),
            (false, Ok(())) => self.lenient.push(format!("{what} forms={}", tag(forms))),
            _ => {}
        }
    }

    fn assert_clean(&self, label: &str) {
        eprintln!(
            "{label}: {} cases, model accepts {}, dugite accepts {}, model-accept/dugite-reject {}, \
             model-reject/dugite-accept {}",
            self.cases,
            self.model_accepts,
            self.dugite_accepts,
            self.wedge.len(),
            self.lenient.len()
        );
        assert!(
            self.wedge.is_empty(),
            "{label}: the model accepts and dugite rejects (replay wedge), first:\n{}",
            self.wedge
                .iter()
                .take(12)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert!(
            self.lenient.is_empty(),
            "{label}: the model rejects and dugite accepts, first:\n{}",
            self.lenient
                .iter()
                .take(12)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert!(
            self.model_accepts > 3,
            "{label}: the model accepted almost nothing"
        );
        assert!(
            self.model_accepts < self.cases,
            "{label}: the model rejected nothing, the harness proves nothing"
        );
    }
}

fn load_vector(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/test_vectors/{}.hex",
        env!("CARGO_MANIFEST_DIR"),
        name
    );
    hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap()
}

/// The Conway fixture's Praos header, as a schema: `RecDGated [Named [10 fields], sig]`.
fn fixture_header() -> (u8, Ty) {
    let full = load_vector("conway");
    let mut d = minicbor::Decoder::new(&full);
    d.array().unwrap();
    let era = d.u64().unwrap() as u8;
    d.array().unwrap();
    let hs = d.position();
    d.skip().unwrap();
    let header = &full[hs..d.position()];
    let mut h = minicbor::Decoder::new(header);
    h.array().unwrap();
    let bs = h.position();
    h.skip().unwrap();
    let be = h.position();
    let sig = header[be..].to_vec();
    let mut b = minicbor::Decoder::new(&header[bs..be]);
    assert_eq!(b.array().unwrap(), Some(10));
    let mut items: Vec<Vec<u8>> = Vec::new();
    for _ in 0..10 {
        let s = b.position();
        b.skip().unwrap();
        items.push(header[bs + s..bs + b.position()].to_vec());
    }
    // 5: vrf_result `decodeListLenOf 2`; 8: operational cert (CBORGroup); 9: protocol version
    let mut fields: Vec<Ty> = items.iter().cloned().map(leaf).collect();
    let ocert = {
        let mut o = minicbor::Decoder::new(&items[8]);
        assert_eq!(o.array().unwrap(), Some(4));
        let mut parts = Vec::new();
        for _ in 0..4 {
            let s = o.position();
            o.skip().unwrap();
            parts.push(leaf(items[8][s..o.position()].to_vec()));
        }
        rec(K::Named, parts)
    };
    let protver = {
        let mut o = minicbor::Decoder::new(&items[9]);
        assert_eq!(o.array().unwrap(), Some(2));
        let mut parts = Vec::new();
        for _ in 0..2 {
            let s = o.position();
            o.skip().unwrap();
            parts.push(leaf(items[9][s..o.position()].to_vec()));
        }
        rec(K::Named, parts)
    };
    let vrf = {
        let mut o = minicbor::Decoder::new(&items[5]);
        assert_eq!(o.array().unwrap(), Some(2));
        let mut parts = Vec::new();
        for _ in 0..2 {
            let s = o.position();
            o.skip().unwrap();
            parts.push(leaf(items[5][s..o.position()].to_vec()));
        }
        rec(K::Exact, parts)
    };
    fields[5] = vrf;
    fields[8] = ocert;
    fields[9] = protver;
    // `HeaderBody` is `decodeRecordNamed` at every version; `HeaderRaw` is `RecD` below 12 and
    // `decodeRecordNamed` from it (cardano-protocol 0.2.0.2, `Praos/BlockHeader.hs:204-233`
    // @97ec473d, cardano-node 11.2.3)
    (
        era,
        rec(K::RecDGated, vec![rec(K::Named, fields), leaf(sig)]),
    )
}

fn conway_block(era: u8, header: Ty, body: Ty, ws: Ty) -> Ty {
    // `decodeRecordNamed "Block" (const 5)`; the era envelope is a definite `array(2)`.
    rec(
        K::Exact,
        vec![
            leaf(vec![era]),
            rec(
                K::Named,
                vec![
                    header,
                    Ty::Seq(vec![body]),
                    Ty::Seq(vec![ws]),
                    leaf(vec![0xa0]),
                    leaf(vec![0x80]),
                ],
            ),
        ],
    )
}

fn dugite_tx(era_id: u16, b: &[u8]) -> Result<(), String> {
    decode_transaction(era_id, b)
        .map(|_| ())
        .map_err(|e| e.to_string())
}
fn dugite_block(b: &[u8]) -> Result<(), String> {
    decode_block(b).map(|_| ()).map_err(|e| e.to_string())
}
fn dugite_block_minimal(b: &[u8]) -> Result<(), String> {
    decode_block_minimal(b)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn run_tx(label: &str, era_id: u16, version: u8, ty: &Ty, randoms: usize) {
    let n = count_recs(ty);
    let mut t = Tally::default();
    for forms in assignments(n, 0x5eed ^ version as u64, randoms) {
        let bytes = encode_all(ty, &forms);
        let model = model_accepts(ty, &bytes, version);
        t.record(label, &forms, model, dugite_tx(era_id, &bytes));
    }
    // sanity: the all-definite encoding is accepted by both
    let defs = vec![Form::Definite; n];
    let bytes = encode_all(ty, &defs);
    assert!(
        model_accepts(ty, &bytes, version),
        "{label}: model rejects the definite form"
    );
    dugite_tx(era_id, &bytes)
        .unwrap_or_else(|e| panic!("{label}: dugite rejects the definite form: {e}"));
    t.assert_clean(label);
}

fn run_block(label: &str, version: u8, ty: &Ty, randoms: usize) {
    let n = count_recs(ty);
    let mut full = Tally::default();
    let mut minimal = Tally::default();
    for forms in assignments(n, 0xb10c ^ version as u64, randoms) {
        let bytes = encode_all(ty, &forms);
        let model = model_accepts(ty, &bytes, version);
        full.record(label, &forms, model, dugite_block(&bytes));
        // minimal mode skips the witness-set CONTENT (but not its extent): it must still find
        // the end of every segment, so it agrees with the model whenever the witness set is
        // well formed; the witness-borne records are measured by the typed redeemer decoder.
        minimal.record(label, &forms, model, dugite_block_minimal(&bytes));
    }
    full.assert_clean(&format!("{label} decode_block"));
    minimal.assert_clean(&format!("{label} decode_block_minimal"));
}

#[test]
fn conway_tx_forms_match_the_model_list_redeemers() {
    let ty = conway_tx(conway_body(), witness_set(redeemers_list()));
    run_tx("conway tx (list redeemers)", 6, 9, &ty, 400);
}

#[test]
fn conway_tx_forms_match_the_model_map_redeemers() {
    let ty = conway_tx(conway_body(), witness_set(redeemers_map()));
    run_tx("conway tx (map redeemers)", 6, 9, &ty, 400);
}

#[test]
fn dijkstra_tx_forms_match_the_model() {
    // Dijkstra decodes at version 12 and takes the map-form redeemers only.
    let ty = conway_tx(dijkstra_body(), witness_set(redeemers_map()));
    run_tx("dijkstra tx", 7, 12, &ty, 400);
}

#[test]
fn conway_block_forms_match_the_model() {
    let (era, header) = fixture_header();
    let ty = conway_block(era, header, conway_body(), witness_set(redeemers_list()));
    run_block("conway block", 9, &ty, 300);
}

#[test]
fn conway_block_with_map_redeemers_forms_match_the_model() {
    let (era, header) = fixture_header();
    let ty = conway_block(era, header, conway_body(), witness_set(redeemers_map()));
    run_block("conway block (map redeemers)", 9, &ty, 300);
}

/// `[header, [transactions, null, null]]`, the header left as it is
/// (`dijkstra_block_codec.rs` has its forms).
#[test]
fn dijkstra_block_forms_match_the_model() {
    let block = include_bytes!("fixtures/dijkstra/dijkstra_131760054.cbor");
    let header = leaf(block[3..block.len() - 4].to_vec());
    let null = || leaf(vec![0xf6]);
    let tx = rec(
        K::Named,
        vec![
            dijkstra_body(),
            witness_set(redeemers_map()),
            null(),
            leaf(vec![0xf5]),
        ],
    );
    let body = rec(K::Named, vec![Ty::Seq(vec![tx]), null(), null()]);
    let block = rec(K::Named, vec![header, body]);
    let ty = rec(K::Exact, vec![leaf(vec![8]), block]);
    run_block("dijkstra block", 12, &ty, 300);
}

#[test]
fn praos_header_forms_match_the_model() {
    let (era, header) = fixture_header();
    let n = count_recs(&header);
    let mut t = Tally::default();
    for forms in assignments(n, 0x4ead, 100) {
        let hbytes = encode_all(&header, &forms);
        let model = model_accepts(&header, &hbytes, 9);
        let mut wrapped = vec![0x82, era, 0xd8, 0x18];
        wrapped.extend(head(2, hbytes.len() as u64));
        wrapped.extend(hbytes);
        t.record(
            "praos header",
            &forms,
            model,
            decode_wrapped_block_header(&wrapped)
                .map(|_| ())
                .map_err(|e| e.to_string()),
        );
    }
    t.assert_clean("praos header");
}

// ---------------------------------------------------------------------------
// Shelley through Babbage
// ---------------------------------------------------------------------------

/// The header of a fixture block, as a schema, for either header family.
///
/// TPraos (Shelley to Alonzo): `decodeRecordNamed "BHeaderRaw" (const 2)` over
/// `decodeRecordNamed "BHBody" bhBodySize`, fifteen inline fields (`TPraos/BlockHeader.hs`).
/// Praos (Babbage on): `HeaderRaw` gated `RecD` over a field-reading `HeaderBody` (11.2.3).
fn fixture_header_for(name: &str) -> (u8, Ty) {
    let full = load_vector(name);
    let mut d = minicbor::Decoder::new(&full);
    d.array().unwrap();
    let era = d.u64().unwrap() as u8;
    d.array().unwrap();
    let hs = d.position();
    d.skip().unwrap();
    let header = &full[hs..d.position()];
    let mut h = minicbor::Decoder::new(header);
    h.array().unwrap();
    let bs = h.position();
    h.skip().unwrap();
    let be = h.position();
    let sig = header[be..].to_vec();
    let mut b = minicbor::Decoder::new(&header[bs..be]);
    let n = b.array().unwrap().unwrap() as usize;
    let mut items: Vec<Vec<u8>> = Vec::new();
    for _ in 0..n {
        let s = b.position();
        b.skip().unwrap();
        items.push(header[bs + s..bs + b.position()].to_vec());
    }
    let group = |bytes: &[u8]| -> Ty {
        let mut o = minicbor::Decoder::new(bytes);
        let len = o.array().unwrap().unwrap();
        let mut parts = Vec::new();
        for _ in 0..len {
            let s = o.position();
            o.skip().unwrap();
            parts.push(leaf(bytes[s..o.position()].to_vec()));
        }
        rec(K::Named, parts)
    };
    let exact2 = |bytes: &[u8]| -> Ty {
        match group(bytes) {
            Ty::Rec(_, parts) => rec(K::Exact, parts),
            other => other,
        }
    };
    if n == 15 {
        let mut fields: Vec<Ty> = items.iter().cloned().map(leaf).collect();
        fields[5] = exact2(&items[5]);
        fields[6] = exact2(&items[6]);
        (era, rec(K::Named, vec![rec(K::Named, fields), leaf(sig)]))
    } else {
        assert_eq!(n, 10);
        let mut fields: Vec<Ty> = items.iter().cloned().map(leaf).collect();
        fields[5] = exact2(&items[5]);
        fields[8] = group(&items[8]);
        fields[9] = group(&items[9]);
        (
            era,
            rec(K::RecDGated, vec![rec(K::Named, fields), leaf(sig)]),
        )
    }
}

/// A block of an era: `[era, Named [header, bodies, witnesses, aux map (, invalid)]]`.
fn era_block(era: u8, header: Ty, body: Ty, ws: Ty, has_invalid: bool) -> Ty {
    let mut parts = vec![
        header,
        Ty::Seq(vec![body]),
        Ty::Seq(vec![ws]),
        leaf(vec![0xa0]),
    ];
    if has_invalid {
        parts.push(leaf(vec![0x80]));
    }
    rec(K::Exact, vec![leaf(vec![era]), rec(K::Named, parts)])
}

/// Shelley-family certificates (`decodeRecordSum "ShelleyTxCert"`, `Shelley/TxCert.hs:475`).
fn shelley_certs() -> Vec<Ty> {
    let c = |n| cred(0, n);
    vec![
        rec(K::Named, vec![leaf(uint(0)), c(1)]),
        rec(K::Named, vec![leaf(uint(1)), cred(1, 2)]),
        rec(K::Named, vec![leaf(uint(2)), c(3), leaf(hash28(0x53))]),
        rec(
            K::Named,
            vec![
                leaf(uint(3)),
                leaf(hash28(0x50)),
                leaf(hash(0x51)),
                leaf(uint(1)),
                leaf(uint(2)),
                leaf(rat()),
                leaf(reward_addr()),
                leaf(vec![0x80]),
                relays(),
                rec(
                    K::Named,
                    vec![leaf(tstr("https://p.invalid")), leaf(hash(0x52))],
                ),
            ],
        ),
        rec(
            K::Named,
            vec![leaf(uint(4)), leaf(hash28(0x54)), leaf(uint(300))],
        ),
        rec(
            K::Named,
            vec![
                leaf(uint(5)),
                leaf(hash28(0x55)),
                leaf(hash28(0x56)),
                leaf(hash(0x57)),
            ],
        ),
        // 6 MIR: `decodeRecordNamed "MIRCert" (const 2)` (`Shelley/TxCert.hs:376`)
        rec(
            K::Named,
            vec![
                leaf(uint(6)),
                rec(
                    K::Named,
                    vec![leaf(uint(0)), Ty::MapOf(vec![(cred(0, 9), leaf(uint(5)))])],
                ),
            ],
        ),
        rec(
            K::Named,
            vec![
                leaf(uint(6)),
                rec(K::Named, vec![leaf(uint(1)), leaf(uint(7))]),
            ],
        ),
    ]
}

/// Pre-Conway `Update`: `RecD Update <! From <! From` (`Shelley/PParams.hs:267`), ungated.
fn pre_conway_update(ppu: Ty) -> Ty {
    rec(
        K::RecD,
        vec![Ty::MapOf(vec![(leaf(hash28(0x70)), ppu)]), leaf(uint(5))],
    )
}

fn shelley_ppu() -> Ty {
    Ty::Sparse(vec![
        (0, leaf(uint(44))),
        // extra_entropy: `decodeRecordSum "Nonce"` (`BaseTypes.hs:588`)
        (13, rec(K::Named, vec![leaf(uint(1)), leaf(hash(0x71))])),
        // protocol version: `CBORGroup`
        (14, rec(K::Named, vec![leaf(uint(3)), leaf(uint(0))])),
    ])
}

fn alonzo_ppu() -> Ty {
    Ty::Sparse(vec![
        (0, leaf(uint(44))),
        (14, rec(K::Named, vec![leaf(uint(6)), leaf(uint(0))])),
        (19, rec(K::RecDGated, vec![leaf(rat()), leaf(rat())])),
        (20, exunits()),
        (21, exunits()),
    ])
}

fn shelley_body(value: Ty, ppu: Ty) -> Ty {
    Ty::Sparse(vec![
        (0, Ty::Seq(vec![txin(0xa1)])),
        (1, Ty::Seq(vec![rec(K::Named, vec![leaf(addr()), value])])),
        (2, leaf(uint(200_000))),
        (3, leaf(uint(9_999_999))),
        (4, Ty::Seq(shelley_certs())),
        (6, pre_conway_update(ppu)),
    ])
}

/// The Shelley `MultiSig`: constructors 0 to 3 only (`Shelley/Scripts.hs:265`).
fn multisig() -> Ty {
    let sig = rec(K::Named, vec![leaf(uint(0)), leaf(hash28(0x33))]);
    let mof = rec(
        K::Named,
        vec![leaf(uint(3)), leaf(uint(1)), Ty::Seq(vec![sig.clone()])],
    );
    rec(K::Named, vec![leaf(uint(1)), Ty::Seq(vec![sig, mof])])
}

fn shelley_witness_set(script: Ty) -> Ty {
    Ty::Sparse(vec![
        (
            0,
            Ty::Seq(vec![rec(
                K::Named,
                vec![leaf(bstr(&[0x01; 32])), leaf(bstr(&[0x02; 64]))],
            )]),
        ),
        (1, Ty::Seq(vec![script])),
        (
            2,
            Ty::Seq(vec![rec(
                K::Named,
                vec![
                    leaf(bstr(&[0x03; 32])),
                    leaf(bstr(&[0x04; 64])),
                    leaf(bstr(&[0x05; 32])),
                    leaf(bstr(&[0xa0])),
                ],
            )]),
        ),
    ])
}

fn run_block_era(label: &str, era_fixture: &str, ty_for: impl Fn(Ty, u8) -> Ty, version: u8) {
    let (era, header) = fixture_header_for(era_fixture);
    run_block(label, version, &ty_for(header, era), 200);
}

#[test]
fn shelley_family_tx_forms_match_the_model() {
    // Shelley: the plain coin value; Mary: the `RecD` value pair. `ShelleyTx` is `RecD`.
    let envelope = |body: Ty, ws: Ty| rec(K::RecD, vec![body, ws, leaf(vec![0xf6])]);
    run_tx(
        "shelley tx",
        1,
        2,
        &envelope(
            shelley_body(leaf(uint(2_000_000)), shelley_ppu()),
            shelley_witness_set(multisig()),
        ),
        200,
    );
    run_tx(
        "mary tx (value pair)",
        3,
        4,
        &envelope(
            shelley_body(mary_value(), shelley_ppu()),
            shelley_witness_set(native_script()),
        ),
        200,
    );
}

#[test]
fn shelley_and_mary_blocks_match_the_model() {
    run_block_era(
        "shelley block",
        "shelley",
        |h, e| {
            era_block(
                e,
                h,
                shelley_body(leaf(uint(2_000_000)), shelley_ppu()),
                shelley_witness_set(multisig()),
                false,
            )
        },
        2,
    );
    run_block_era(
        "mary block (value pair)",
        "mary",
        |h, e| {
            era_block(
                e,
                h,
                shelley_body(mary_value(), shelley_ppu()),
                shelley_witness_set(native_script()),
                false,
            )
        },
        4,
    );
}

fn alonzo_body(out: Ty) -> Ty {
    Ty::Sparse(vec![
        (0, Ty::Seq(vec![txin(0xa1)])),
        (1, Ty::Seq(vec![out])),
        (2, leaf(uint(200_000))),
        (4, Ty::Seq(shelley_certs())),
        (6, pre_conway_update(alonzo_ppu())),
        (13, Ty::Seq(vec![txin(0xa3)])),
    ])
}

fn alonzo_witness_set() -> Ty {
    match shelley_witness_set(native_script()) {
        Ty::Sparse(mut f) => {
            f.push((5, redeemers_list()));
            Ty::Sparse(f)
        }
        other => other,
    }
}

#[test]
fn alonzo_tx_and_block_match_the_model() {
    let out = || rec(K::Named, vec![leaf(addr()), mary_value()]);
    let tx = rec(
        K::Named,
        vec![alonzo_body(out()), alonzo_witness_set(), leaf(vec![0xf6])],
    );
    run_tx("alonzo tx", 4, 5, &tx, 200);
    run_block_era(
        "alonzo block",
        "alonzo",
        |h, e| era_block(e, h, alonzo_body(out()), alonzo_witness_set(), true),
        5,
    );
}

fn babbage_body() -> Ty {
    Ty::Sparse(vec![
        (0, Ty::Seq(vec![txin(0xa1)])),
        (1, Ty::Seq(vec![out_map_full(), out_legacy()])),
        (2, leaf(uint(200_000))),
        (4, Ty::Seq(shelley_certs())),
        (6, pre_conway_update(alonzo_ppu())),
        (13, Ty::Seq(vec![txin(0xa3)])),
        (16, out_map_full()),
        (18, Ty::Seq(vec![txin(0xa4)])),
    ])
}

#[test]
fn babbage_tx_and_block_match_the_model() {
    let tx = rec(
        K::Named,
        vec![babbage_body(), alonzo_witness_set(), leaf(vec![0xf6])],
    );
    run_tx("babbage tx", 5, 7, &tx, 200);
    run_block_era(
        "babbage block",
        "babbage",
        |h, e| era_block(e, h, babbage_body(), alonzo_witness_set(), true),
        7,
    );
}
