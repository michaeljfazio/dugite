//! Empty and repeated-key maps and sets in a transaction body, and the compact-size bound of a
//! multi-asset value, driven through `decode_transaction`.
//!
//! Haskell (cardano-ledger `95b369053fd3`): the Conway transaction body refuses an empty
//! certificate set, withdrawals map, mint, collateral-input set, required-signer set,
//! reference-input set, voting-procedures map and proposal-procedures set
//! (`Conway/TxBody.hs:196-252`, `fieldGuarded (emptyFailure ..) null`).

use dugite_serialization::decode_transaction;

const ALONZO: u16 = 4;
const CONWAY: u16 = 6;
const DIJKSTRA: u16 = 7;

fn head(major: u8, n: usize) -> Vec<u8> {
    if n < 24 {
        vec![major << 5 | n as u8]
    } else if n < 256 {
        vec![major << 5 | 24, n as u8]
    } else {
        vec![major << 5 | 25, (n >> 8) as u8, n as u8]
    }
}

fn bytes(content: &[u8]) -> Vec<u8> {
    let mut v = head(2, content.len());
    v.extend_from_slice(content);
    v
}

fn uint(n: u64) -> Vec<u8> {
    if n < 24 {
        vec![n as u8]
    } else if n < 256 {
        vec![0x18, n as u8]
    } else if n < 65536 {
        vec![0x19, (n >> 8) as u8, n as u8]
    } else {
        let mut v = vec![0x1a];
        v.extend((n as u32).to_be_bytes());
        v
    }
}

/// What a case varies.
struct Case {
    era: u16,
    tx_index: u64,
    /// The raw CBOR of the certificate array (key 4), or none.
    certs: Option<Vec<u8>>,
    vkey: Vec<u8>,
    signature: Vec<u8>,
    bootstrap: Option<[Vec<u8>; 4]>,
    /// Extra body entries: (key, raw CBOR value).
    extra: Vec<(u8, Vec<u8>)>,
}

impl Case {
    fn new(era: u16) -> Self {
        Case {
            era,
            tx_index: 0,
            certs: None,
            vkey: vec![0x41; 32],
            signature: vec![0x42; 64],
            bootstrap: None,
            extra: Vec::new(),
        }
    }

    fn cbor(&self) -> Vec<u8> {
        let mut body = vec![0u8];
        let mut entries = 0u8;
        // 0: inputs [[txid, index]]
        body.extend([0x00, 0x81, 0x82]);
        body.extend(bytes(&[0x01; 32]));
        body.extend(uint(self.tx_index));
        entries += 1;
        // 1: outputs [[address, coin]]
        let mut addr = vec![0x61];
        addr.extend([0x11u8; 28]);
        body.push(0x01);
        body.extend([0x81, 0x82]);
        body.extend(bytes(&addr));
        body.extend(uint(3_000_000));
        entries += 1;
        // 2: fee
        body.push(0x02);
        body.extend(uint(200_000));
        entries += 1;
        if self.era <= 3 {
            body.push(0x03);
            body.extend(uint(1_000_000));
            entries += 1;
        }
        if let Some(c) = &self.certs {
            body.push(0x04);
            body.extend(c);
            entries += 1;
        }
        for (k, v) in &self.extra {
            body.extend(uint(u64::from(*k)));
            body.extend(v);
            entries += 1;
        }
        body[0] = 0xa0 | entries;

        let mut ws = vec![0xa1, 0x00, 0x81, 0x82];
        ws.extend(bytes(&self.vkey));
        ws.extend(bytes(&self.signature));
        if let Some([vk, sig, cc, attrs]) = &self.bootstrap {
            ws[0] = 0xa2;
            ws.extend([0x02, 0x81, 0x84]);
            ws.extend(bytes(vk));
            ws.extend(bytes(sig));
            ws.extend(bytes(cc));
            ws.extend(bytes(attrs));
        }

        let mut tx = Vec::new();
        if self.era == DIJKSTRA {
            tx.push(0x83);
            tx.extend(body);
            tx.extend(ws);
        } else if self.era >= ALONZO {
            tx.push(0x84);
            tx.extend(body);
            tx.extend(ws);
            tx.push(0xf5);
        } else {
            tx.push(0x83);
            tx.extend(body);
            tx.extend(ws);
        }
        tx.push(0xf6);
        tx
    }

    fn decode(&self) -> Result<(), String> {
        decode_transaction(self.era, &self.cbor())
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

fn with(era: u16, key: u8, value: Vec<u8>) -> Case {
    let mut c = Case::new(era);
    c.extra.push((key, value));
    c
}

/// (key, name, empty value, non-empty value).
type GuardedField = (u8, &'static str, Vec<u8>, Vec<u8>);

/// The body fields Conway and Dijkstra refuse when supplied empty, with an empty and a
/// one-element value.
fn guarded_fields() -> Vec<GuardedField> {
    let txin = |b: u8| {
        let mut v = vec![0x82];
        v.extend(bytes(&[b; 32]));
        v.push(0x00);
        v
    };
    let mut one_input = vec![0x81];
    one_input.extend(txin(0x05));
    let mut reward = vec![0xe1];
    reward.extend([0x77u8; 28]);
    let mut withdrawals = vec![0xa1];
    withdrawals.extend(bytes(&reward));
    withdrawals.push(0x05);
    let mut mint = vec![0xa1];
    mint.extend(bytes(&[0x33; 28]));
    mint.extend([0xa1, 0x41, 0x61, 0x01]);
    let mut signers = vec![0x81];
    signers.extend(bytes(&[0x66; 28]));
    // With a deposit, the form that both eras have.
    let mut cert = vec![0x81, 0x83, 0x07, 0x82, 0x00];
    cert.extend(bytes(&[0x11; 28]));
    cert.push(0x05);
    vec![
        (4, "Certificates", vec![0x80], cert),
        (5, "Withdrawals", vec![0xa0], withdrawals),
        (9, "Mint", vec![0xa0], mint),
        (13, "Collateral Inputs", vec![0x80], one_input.clone()),
        (14, "Required Signer Hashes", vec![0x80], signers),
        (18, "Reference Inputs", vec![0x80], one_input),
    ]
}

/// Haskell (`Conway/TxBody.hs:196-252`, `Dijkstra/TxBody.hs:340-480`): a body field that is
/// supplied empty fails the decode, in every Conway-family era.
#[test]
fn an_empty_body_field_is_refused_at_conway_and_dijkstra() {
    for (key, name, empty, full) in guarded_fields() {
        for era in [CONWAY, DIJKSTRA] {
            with(era, key, full.clone())
                .decode()
                .unwrap_or_else(|e| panic!("era {era}: non-empty {name}: {e}"));
            let r = with(era, key, empty.clone()).decode();
            // Dijkstra's key 14 is `guards`.
            let name = if (era, key) == (DIJKSTRA, 14) {
                "Guards"
            } else {
                name
            };
            let err = r.expect_err(&format!("era {era}: empty {name} must be refused"));
            // Dijkstra's own multi-asset decoder refuses an empty outer map first.
            assert!(
                err.contains(&format!("'{name}' must be non-empty"))
                    || (name == "Mint" && err.contains("Empty Assets are not allowed")),
                "era {era} {name}: {err}"
            );
        }
    }
}

/// Key 14 by era. Alonzo to Conway read a set of key hashes (`Conway/TxBody.hs` L136,
/// L229-234). Dijkstra's `decodeGuards` (`Dijkstra/TxBody.hs` L1663-1679) takes the form of the
/// first element for the whole set, in a top-level body and in a sub-transaction body alike.
#[test]
fn key_14_takes_the_forms_its_era_reads() {
    let hash = |b: u8| bytes(&[b; 28]);
    let credential = |tag: u8, b: u8| [vec![0x82, tag], hash(b)].concat();
    let list = |items: &[Vec<u8>]| [vec![0x80 | items.len() as u8], items.concat()].concat();
    // (form, elements, taken by a set of key hashes, taken by `decodeGuards`)
    let forms = [
        ("key hashes", vec![hash(1), hash(2)], true, true),
        ("a key credential", vec![credential(0, 1)], false, true),
        ("a script credential", vec![credential(1, 1)], false, true),
        (
            "credentials",
            vec![credential(0, 1), credential(1, 2)],
            false,
            true,
        ),
        (
            "a key hash, then a credential",
            vec![hash(1), credential(0, 2)],
            false,
            false,
        ),
        (
            "a credential, then a key hash",
            vec![credential(1, 1), hash(2)],
            false,
            false,
        ),
        (
            "a mix in the third element",
            vec![hash(1), hash(2), credential(1, 3)],
            false,
            false,
        ),
        ("an integer", vec![vec![0x01]], false, false),
    ];
    let mut wrong = Vec::new();
    for (form, items, as_hashes, as_guards) in forms {
        let bare = list(&items);
        let tagged = [vec![0xd9, 0x01, 0x02], bare.clone()].concat();
        let indefinite = [vec![0x9f], items.concat(), vec![0xff]].concat();
        for (shape, value) in [
            ("bare", &bare),
            ("tagged", &tagged),
            ("indefinite", &indefinite),
        ] {
            let mut check = |place: &str, taken: bool, expected: bool| {
                if taken != expected {
                    wrong.push(format!("{place}, {form}, {shape}: taken {taken}"));
                }
            };
            for era in [4u16, 5, CONWAY, DIJKSTRA] {
                // The set tag is Conway's and later (decoder version 9).
                let expected = if era == DIJKSTRA {
                    as_guards
                } else {
                    as_hashes && (era == CONWAY || shape != "tagged")
                };
                let taken = with(era, 14, value.clone()).decode().is_ok();
                check(&format!("era {era}"), taken, expected);
            }
            // `[[{0: [], 1: [], 14: value}, {}, null]]` under key 23.
            let sub = [
                &[0x81, 0x83, 0xa3, 0x00, 0x80, 0x01, 0x80, 0x0e][..],
                value,
                &[0xa0, 0xf6],
            ]
            .concat();
            let taken = with(DIJKSTRA, 23, sub).decode().is_ok();
            check("sub-transaction", taken, as_guards);
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// The guard belongs to the Conway-family body decoders only: earlier eras accept the same
/// empty fields (an empty certificate list or withdrawals map in a Babbage body is valid).
#[test]
fn an_empty_certificate_list_or_withdrawals_map_is_still_accepted_before_conway() {
    for era in [3u16, 4, 5] {
        for (key, empty) in [(4u8, vec![0x80u8]), (5, vec![0xa0])] {
            with(era, key, empty)
                .decode()
                .unwrap_or_else(|e| panic!("era {era} key {key}: {e}"));
        }
    }
    // An empty mint is accepted at Mary through Babbage (the multi-asset map may be empty).
    for era in [3u16, 4, 5] {
        with(era, 9, vec![0xa0])
            .decode()
            .unwrap_or_else(|e| panic!("era {era}: empty mint: {e}"));
    }
}

/// `{policy: {name_i: amount}}` with `n` distinct two-byte names.
fn mint_of(n: usize, amount: &[u8]) -> Vec<u8> {
    let mut m = vec![0xa1];
    m.extend(bytes(&[0x33; 28]));
    m.extend(if n < 24 {
        vec![0xa0 | n as u8]
    } else if n < 256 {
        vec![0xb8, n as u8]
    } else {
        vec![0xb9, (n >> 8) as u8, n as u8]
    });
    for i in 0..n {
        m.extend(bytes(&[(i >> 8) as u8, i as u8]));
        m.extend(amount);
    }
    m
}

/// `isMultiAssetSmallEnough` (`Mary/Value.hs:397-409, 570-575`): `44 * assets + 28 * policies
/// <= 65535` below decoder version 12, and no limit from it on. One policy: 1488 assets fit,
/// 1489 do not.
#[test]
fn a_multi_asset_too_big_to_compact_is_refused_before_dijkstra() {
    let mint = |era, n| with(era, 9, mint_of(n, &[0x01])).decode();
    // As the value of the collateral return, `[address, [coin, assets]]`.
    let output = |era, n| {
        let address = [&[0x61][..], &[0x11; 28]].concat();
        let value = [&[0x82, 0x01][..], &mint_of(n, &[0x01])].concat();
        with(era, 16, [vec![0x82], bytes(&address), value].concat()).decode()
    };
    let mints =
        [3u16, 4, 5, CONWAY, DIJKSTRA].map(|era| (era, "mint", mint(era, 1488), mint(era, 1489)));
    let outputs =
        [5, CONWAY, DIJKSTRA].map(|era| (era, "output", output(era, 1488), output(era, 1489)));
    for (era, what, fits, bigger) in mints.into_iter().chain(outputs) {
        fits.unwrap_or_else(|e| panic!("era {era}, {what}: 1488 assets: {e}"));
        if era == DIJKSTRA {
            bigger.unwrap_or_else(|e| panic!("{what}: no limit at Dijkstra: {e}"));
            continue;
        }
        let err = bigger.expect_err(&format!("era {era}, {what}: 1489 assets"));
        assert!(
            err.contains("too big to compact"),
            "era {era}, {what}: {err}"
        );
    }
}

/// `decodeIntegerBounded64` (`Mary/Value.hs:367-393`): a mint amount outside `Int64` is a decode
/// error, never a wrapped value.
#[test]
fn a_mint_amount_outside_int64_is_refused_never_wrapped() {
    let max = [0x1b, 0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
    let min = [0x3b, 0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
    let over = [0x1b, 0x80, 0, 0, 0, 0, 0, 0, 0];
    let word_max = [0x1b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
    let under = [0x3b, 0x80, 0, 0, 0, 0, 0, 0, 0];
    for era in [3u16, 4, 5, CONWAY, DIJKSTRA] {
        for ok in [&max[..], &min[..]] {
            with(era, 9, mint_of(1, ok))
                .decode()
                .unwrap_or_else(|e| panic!("era {era}: {ok:?}: {e}"));
        }
        for bad in [&over[..], &word_max[..], &under[..]] {
            let err = with(era, 9, mint_of(1, bad))
                .decode()
                .expect_err(&format!("era {era}: {bad:?}"));
            assert!(
                err.contains("overflow when decoding mint"),
                "era {era}: {err}"
            );
        }
    }
}

#[test]
fn empty_voting_and_proposal_procedures_are_refused_at_conway_and_dijkstra() {
    for era in [CONWAY, DIJKSTRA] {
        for (key, empty, name) in [
            (19u8, vec![0xa0u8], "VotingProcedures"),
            (20, vec![0x80], "ProposalProcedures"),
            (20, vec![0xd9, 0x01, 0x02, 0x80], "ProposalProcedures"),
        ] {
            let err = with(era, key, empty)
                .decode()
                .expect_err(&format!("era {era}: empty {name}"));
            assert!(
                err.contains(&format!("'{name}' must be non-empty")),
                "era {era} {name}: {err}"
            );
        }
    }
}
