//! From decoder version 9 (Conway) a set that repeats an element, and a map that repeats a key,
//! is refused. Haskell compares the DECODED values, so one value written in two encodings is a
//! repeat; only native scripts and Plutus data, which it compares by the hash of their original
//! bytes, are two elements then.
//!
//! Haskell (cardano-ledger 8af7a3a915): `decodeSetLikeEnforceNoDuplicates` and
//! `decodeMapLikeEnforceNoDuplicates` (`Binary/Decoding/Decoder.hs` L1057-1075, L824-846),
//! `decodeOSet` (`Data/OSet/Strict.hs` L109-110), `Alonzo/TxWits.hs` L334-365, L689-770.

use dugite_serialization::decode_transaction;

const CONWAY: u16 = 6;
const DIJKSTRA: u16 = 7;
const BOTH: &[u16] = &[CONWAY, DIJKSTRA];

fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

/// A byte string of 24 to 255 bytes with the shortest length head.
fn short(content: &[u8]) -> Vec<u8> {
    cat(&[&[0x58, content.len() as u8], content])
}

/// The same byte string with a two-byte length head.
fn wide(content: &[u8]) -> Vec<u8> {
    cat(&[&[0x59, 0x00, content.len() as u8], content])
}

/// The same byte string in one chunk, a form Haskell reads from decoder version 12 only
/// (`decodeBytes`, `Binary/Decoding/Decoder.hs` L358-363).
fn chunked(content: &[u8]) -> Vec<u8> {
    cat(&[&[0x5f], &short(content), &[0xff]])
}

/// The bytes of a transaction with `body` entries and `wits` entries added.
fn tx(era: u16, body: &[(u8, &[u8])], wits: &[(u8, &[u8])]) -> Vec<u8> {
    let entries = |fields: &[(u8, &[u8])]| -> Vec<u8> {
        fields
            .iter()
            .flat_map(|(k, v)| {
                let key = if *k < 24 { vec![*k] } else { vec![0x18, *k] };
                cat(&[&key, v])
            })
            .collect()
    };
    let mut fields: Vec<(u8, &[u8])> = vec![(1, &[0x80]), (2, &[0x00])];
    let input = cat(&[&[0x81, 0x82], &short(&[1; 32]), &[0x00]]);
    if !body.iter().any(|(k, _)| *k == 0) {
        fields.push((0, &input));
    }
    fields.extend_from_slice(body);
    let parts = cat(&[
        &[0xa0 | fields.len() as u8],
        &entries(&fields),
        &[0xa0 | wits.len() as u8],
        &entries(wits),
    ]);
    if era == DIJKSTRA {
        cat(&[&[0x83], &parts, &[0xf6]])
    } else {
        cat(&[&[0x84], &parts, &[0xf5, 0xf6]])
    }
}

fn in_body(era: u16, key: u8, value: &[u8]) -> Result<(), String> {
    decode_transaction(era, &tx(era, &[(key, value)], &[]))
        .map(drop)
        .map_err(|e| e.to_string())
}

fn in_wits(era: u16, key: u8, value: &[u8]) -> Result<(), String> {
    decode_transaction(era, &tx(era, &[], &[(key, value)]))
        .map(drop)
        .map_err(|e| e.to_string())
}

/// `value` in the body of a Dijkstra sub-transaction.
fn in_sub_tx(_era: u16, key: u8, value: &[u8]) -> Result<(), String> {
    let input = cat(&[&[0x81, 0x82], &short(&[1; 32]), &[0x00]]);
    let sub = if key == 0 {
        cat(&[&[0x81, 0x83, 0xa2, 0x00], value, &[0x01, 0x80, 0xa0, 0xf6]])
    } else {
        cat(&[
            &[0x81, 0x83, 0xa3, 0x00],
            &input,
            &[0x01, 0x80, key],
            value,
            &[0xa0, 0xf6],
        ])
    };
    in_body(DIJKSTRA, 23, &sub)
}

/// `value` in the witness set of a Dijkstra sub-transaction.
fn in_sub_wits(_era: u16, key: u8, value: &[u8]) -> Result<(), String> {
    let input = cat(&[&[0x81, 0x82], &short(&[1; 32]), &[0x00]]);
    let sub = cat(&[
        &[0x81, 0x83, 0xa2, 0x00],
        &input,
        &[0x01, 0x80, 0xa1, key],
        value,
        &[0xf6],
    ]);
    in_body(DIJKSTRA, 23, &sub)
}

/// `[3, pool parameters]` with the given margin, owners and metadata.
fn pool(margin: &[u8], owners: &[u8], metadata: &[u8]) -> Vec<u8> {
    cat(&[
        &[0x8a, 0x03],
        &short(&[2; 28]),
        &short(&[3; 32]),
        &[0x00, 0x00, 0xd8, 0x1e],
        margin,
        &[0x58, 0x1d, 0xe0],
        &[4; 28],
        owners,
        &[0x80],
        metadata,
    ])
}

/// [`pool`] with the given relays.
fn pool_with_relays(relays: &[&[u8]]) -> Vec<u8> {
    let mut cert = pool(&[0x82, 0x01, 0x02], &[0x80], &[0xf6]);
    assert_eq!(cert.split_off(cert.len() - 2), [0x80, 0xf6]);
    cat(&[
        &cert,
        &[0x80 | relays.len() as u8],
        &relays.concat(),
        &[0xf6],
    ])
}

/// `bytes` with its one occurrence of `from` replaced by `to`.
fn reencoded(bytes: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let at: Vec<usize> = (0..bytes.len())
        .filter(|&i| bytes[i..].starts_with(from))
        .collect();
    assert_eq!(at.len(), 1, "{from:02x?} occurs once");
    cat(&[&bytes[..at[0]], to, &bytes[at[0] + from.len()..]])
}

/// A proposal with the given deposit and governance action.
fn proposal(deposit: &[u8], action: &[u8]) -> Vec<u8> {
    cat(&[
        &[0x84],
        deposit,
        &[0x58, 0x1d, 0xe0],
        &[4; 28],
        action,
        &[0x82, 0x60],
        &short(&[5; 32]),
    ])
}

fn update_committee(remove: &[u8], add: &[u8], threshold: &[u8]) -> Vec<u8> {
    cat(&[&[0x85, 0x04, 0xf6], remove, add, &[0xd8, 0x1e], threshold])
}

fn parameter_change(update: &[u8]) -> Vec<u8> {
    cat(&[&[0x84, 0x00, 0xf6], update, &[0xf6]])
}

type Read = fn(u16, u8, &[u8]) -> Result<(), String>;

struct Pair {
    name: &'static str,
    eras: &'static [u16],
    read: Read,
    key: u8,
    a: Vec<u8>,
    b: Vec<u8>,
}

fn pair(
    name: &'static str,
    eras: &'static [u16],
    read: Read,
    key: u8,
    a: Vec<u8>,
    b: Vec<u8>,
) -> Pair {
    Pair {
        name,
        eras,
        read,
        key,
        a,
        b,
    }
}

/// Two encodings of one element, for every set.
fn one_element_twice() -> Vec<Pair> {
    const DIJ: &[u16] = &[DIJKSTRA];
    let input = |head: fn(&[u8]) -> Vec<u8>, index: &[u8]| cat(&[&[0x82], &head(&[1; 32]), index]);
    let key_cred = |head: fn(&[u8]) -> Vec<u8>| cat(&[&[0x82, 0x00], &head(&[6; 28])]);
    let (own1, own2) = (short(&[7; 28]), short(&[8; 28]));
    let two_owners = |x: &[u8], y: &[u8]| cat(&[&[0x82], x, y]);
    let (half, two_quarters) = (vec![0x82, 0x01, 0x02], vec![0x82, 0x02, 0x04]);
    let stake_deleg =
        |head: fn(&[u8]) -> Vec<u8>| cat(&[&[0x83, 0x02], &key_cred(short), &head(&[9; 28])]);
    // The decoder reduces a ratio as it reads it. `UnitInterval` (margin, threshold),
    // `NonNegativeInterval` (a0, prices) and `PositiveInterval` (multiplier) have a reader each.
    let prices = |step: &[u8]| {
        cat(&[
            &[0xa1, 0x13, 0x82, 0xd8, 0x1e, 0x82, 0x01, 0x03, 0xd8, 0x1e],
            step,
        ])
    };
    let multiplier = |ratio: &[u8]| cat(&[&[0xa1, 0x18, 0x25, 0xd8, 0x1e], ratio]);
    let info = [0x81, 0x06];
    let members = |x: &[u8], y: &[u8]| {
        proposal(
            &[0x01],
            &update_committee(&cat(&[&[0x82], x, y]), &[0xa0], &[0x82, 0x01, 0x02]),
        )
    };
    let script_cred = cat(&[&[0x82, 0x01], &short(&[6; 28])]);
    let wide_tag_cred = cat(&[&[0x82, 0x18, 0x00], &short(&[6; 28])]);
    let account = |of: u8| short(&cat(&[&[0xe0], &[of; 28]]));
    let withdraw = |x: u8, y: u8| {
        let action = cat(&[
            &[0x83, 0x02, 0xa2],
            &account(x),
            &[x],
            &account(y),
            &[y],
            &[0xf6],
        ]);
        proposal(&[0x01], &action)
    };
    let add = |x: &[u8], y: &[u8]| {
        let members = cat(&[&[0xa2], x, y]);
        proposal(&[0x01], &update_committee(&[0x80], &members, &half))
    };
    let (key_member, script_member) = (
        cat(&[&key_cred(short), &[0x01]]),
        cat(&[&script_cred, &[0x02]]),
    );
    let plain_pool = pool(&half, &[0x80], &[0xf6]);
    let plain_proposal = proposal(&[0x01], &info);

    let mut pairs = vec![
        pair(
            "proposal: treasury withdrawals in another order",
            BOTH,
            in_body,
            20,
            withdraw(4, 5),
            withdraw(5, 4),
        ),
        pair(
            "proposal: members to add in another order",
            BOTH,
            in_body,
            20,
            add(&key_member, &script_member),
            add(&script_member, &key_member),
        ),
        pair(
            "certificate: credential tag",
            BOTH,
            in_body,
            4,
            cat(&[&[0x83, 0x02], &key_cred(short), &short(&[9; 28])]),
            cat(&[&[0x83, 0x02], &wide_tag_cred, &short(&[9; 28])]),
        ),
        pair(
            "guard credential: tag",
            DIJ,
            in_body,
            14,
            key_cred(short),
            wide_tag_cred.clone(),
        ),
        pair(
            "proposal: anchor URL",
            BOTH,
            in_body,
            20,
            reencoded(&plain_proposal, &[0x82, 0x60], &[0x82, 0x61, b'u']),
            reencoded(&plain_proposal, &[0x82, 0x60], &[0x82, 0x78, 0x01, b'u']),
        ),
        pair(
            "pool: reward account",
            BOTH,
            in_body,
            4,
            plain_pool.clone(),
            reencoded(&plain_pool, &[0x58, 0x1d, 0xe0], &[0x59, 0x00, 0x1d, 0xe0]),
        ),
        pair(
            "input: index",
            BOTH,
            in_body,
            0,
            input(short, &[0x01]),
            input(short, &[0x18, 0x01]),
        ),
        pair(
            "collateral: id",
            BOTH,
            in_body,
            13,
            input(short, &[0x01]),
            input(wide, &[0x01]),
        ),
        pair(
            "reference input",
            BOTH,
            in_body,
            18,
            input(short, &[0x01]),
            input(short, &[0x19, 0, 1]),
        ),
        pair(
            "required signer",
            BOTH,
            in_body,
            14,
            short(&[6; 28]),
            wide(&[6; 28]),
        ),
        pair(
            "guard credential",
            DIJ,
            in_body,
            14,
            key_cred(short),
            key_cred(wide),
        ),
        pair(
            "certificate",
            BOTH,
            in_body,
            4,
            stake_deleg(short),
            stake_deleg(wide),
        ),
        pair(
            "certificate: indefinite list",
            BOTH,
            in_body,
            4,
            stake_deleg(short),
            cat(&[&[0x9f], &stake_deleg(short)[1..], &[0xff]]),
        ),
        pair(
            "pool: margin 1/2 and 2/4",
            BOTH,
            in_body,
            4,
            pool(&half, &[0x80], &[0xf6]),
            pool(&two_quarters, &[0x80], &[0xf6]),
        ),
        pair(
            "pool: owners in another order",
            BOTH,
            in_body,
            4,
            pool(&half, &two_owners(&own1, &own2), &[0xf6]),
            pool(&half, &two_owners(&own2, &own1), &[0xf6]),
        ),
        pair(
            "proposal: deposit",
            BOTH,
            in_body,
            20,
            proposal(&[0x01], &info),
            proposal(&[0x18, 0x01], &info),
        ),
        pair(
            "proposal: a0 1/2 and 2/4",
            BOTH,
            in_body,
            20,
            proposal(
                &[0x01],
                &parameter_change(&cat(&[&[0xa1, 0x09, 0xd8, 0x1e], &half])),
            ),
            proposal(
                &[0x01],
                &parameter_change(&cat(&[&[0xa1, 0x09, 0xd8, 0x1e], &two_quarters])),
            ),
        ),
        pair(
            "proposal: step price 1/2 and 2/4",
            BOTH,
            in_body,
            20,
            proposal(&[0x01], &parameter_change(&prices(&half))),
            proposal(&[0x01], &parameter_change(&prices(&two_quarters))),
        ),
        pair(
            "proposal: reference script cost multiplier 1/2 and 2/4",
            DIJ,
            in_body,
            20,
            proposal(&[0x01], &parameter_change(&multiplier(&half))),
            proposal(&[0x01], &parameter_change(&multiplier(&two_quarters))),
        ),
        pair(
            "proposal: threshold 1/2 and 2/4",
            BOTH,
            in_body,
            20,
            proposal(&[0x01], &update_committee(&[0x80], &[0xa0], &half)),
            proposal(&[0x01], &update_committee(&[0x80], &[0xa0], &two_quarters)),
        ),
        pair(
            "proposal: removed members in another order",
            BOTH,
            in_body,
            20,
            members(&key_cred(short), &script_cred),
            members(&script_cred, &key_cred(short)),
        ),
    ];
    for key in [3, 6, 7] {
        pairs.push(pair(
            "Plutus script",
            BOTH,
            in_wits,
            key,
            short(&[0x2a; 30]),
            wide(&[0x2a; 30]),
        ));
    }
    // The order of a parameter update's keys is not part of its value.
    pairs.push(pair(
        "proposal: parameters in another order",
        BOTH,
        in_body,
        20,
        proposal(&[0x01], &parameter_change(&[0xa2, 0x00, 0x01, 0x01, 0x02])),
        proposal(&[0x01], &parameter_change(&[0xa2, 0x01, 0x02, 0x00, 0x01])),
    ));
    // The chunked byte string, from decoder version 12.
    for (name, read, key, a, b) in [
        (
            "guard key hash: chunked",
            in_body as Read,
            14,
            short(&[6; 28]),
            chunked(&[6; 28]),
        ),
        (
            "guard credential: chunked",
            in_body,
            14,
            key_cred(short),
            key_cred(chunked),
        ),
        (
            "Plutus script: chunked",
            in_wits,
            3,
            short(&[0x2a; 30]),
            chunked(&[0x2a; 30]),
        ),
        (
            "Plutus script: chunked",
            in_wits,
            6,
            short(&[0x2a; 30]),
            chunked(&[0x2a; 30]),
        ),
        (
            "Plutus script: chunked",
            in_wits,
            7,
            short(&[0x2a; 30]),
            chunked(&[0x2a; 30]),
        ),
    ] {
        pairs.push(pair(name, DIJ, read, key, a, b));
    }
    // Every one of them again inside a sub-transaction, which has no collateral.
    let nested: Vec<Pair> = pairs
        .iter()
        .filter(|p| p.key != 13)
        .map(|p| {
            let read = if matches!(p.key, 3 | 6 | 7) {
                in_sub_wits
            } else {
                in_sub_tx as Read
            };
            pair(p.name, DIJ, read, p.key, p.a.clone(), p.b.clone())
        })
        .collect();
    pairs.extend(nested);
    pairs
}

/// The forms a set takes: tagged or not, definite or indefinite.
fn sets(elements: &[&[u8]]) -> Vec<Vec<u8>> {
    let inner = elements.concat();
    let definite = cat(&[&[0x80 | elements.len() as u8], &inner]);
    let indefinite = cat(&[&[0x9f], &inner, &[0xff]]);
    vec![
        cat(&[&[0xd9, 0x01, 0x02], &definite]),
        cat(&[&[0xd9, 0x01, 0x02], &indefinite]),
        definite,
        indefinite,
    ]
}

#[test]
fn one_value_in_two_encodings_is_a_repeat() {
    let mut wrong = Vec::new();
    for p in one_element_twice() {
        for &era in p.eras {
            assert_ne!(p.a, p.b, "{}", p.name);
            for (a, b, repeat) in [
                (&p.a, None, false),
                (&p.b, None, false),
                (&p.a, Some(&p.a), true),
                (&p.a, Some(&p.b), true),
                (&p.b, Some(&p.a), true),
            ] {
                let elements: Vec<&[u8]> =
                    [Some(a), b].into_iter().flatten().map(|v| &v[..]).collect();
                for set in sets(&elements) {
                    let got = (p.read)(era, p.key, &set);
                    let as_expected = match &got {
                        Ok(()) => !repeat,
                        Err(e) => repeat && e.contains("duplicate element"),
                    };
                    if !as_expected {
                        wrong.push(format!("era {era} key {} {}: {got:?}", p.key, p.name));
                    }
                }
            }
        }
    }
    wrong.dedup();
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// The sets nested in an element: a pool's owners and the committee members to remove.
#[test]
fn a_repeat_in_a_nested_set_is_refused() {
    let half = [0x82, 0x01, 0x02];
    let two = |a: &[u8], b: &[u8]| cat(&[&[0x82], a, b]);
    let cred = |hash: Vec<u8>| cat(&[&[0x82, 0x00], &hash]);
    for &era in BOTH {
        let owners = two(&short(&[7; 28]), &wide(&[7; 28]));
        let removed = two(&cred(short(&[7; 28])), &cred(wide(&[7; 28])));
        for (key, element) in [
            (4, pool(&half, &owners, &[0xf6])),
            (
                20,
                proposal(&[0x01], &update_committee(&removed, &[0xa0], &half)),
            ),
        ] {
            for read in [in_body as Read, in_sub_tx] {
                let err = read(era, key, &cat(&[&[0x81], &element])).expect_err("refused");
                assert!(
                    err.contains("duplicate element"),
                    "era {era} key {key}: {err}"
                );
            }
        }
    }
}

/// Elements that differ in value stay two elements, however alike they are.
#[test]
fn different_values_are_not_a_repeat() {
    let half = [0x82, 0x01, 0x02];
    let cred = cat(&[&[0x82, 0x00], &short(&[6; 28])]);
    let metadata = |len: usize| cat(&[&[0x82, 0x61, b'u'], &short(&vec![0; len])]);
    let with_metadata = |len| pool(&half, &[0x80], &metadata(len));
    let change = |update: &[u8]| proposal(&[0x01], &parameter_change(update));
    // `[2, name]`, a relay found by its SRV record.
    let relay = |name: u8| [0x82, 0x02, 0x61, name];
    // (name, eras, key, a, b)
    type Row = (&'static str, &'static [u16], u8, Vec<u8>, Vec<u8>);
    let rows: Vec<Row> = vec![
        // `pmHash` keeps every byte, so zeros at the end make another value.
        (
            "metadata hash of 31 and 32 zeros",
            BOTH,
            4,
            with_metadata(31),
            with_metadata(32),
        ),
        (
            "metadata hash of 32 and 33 zeros",
            BOTH,
            4,
            with_metadata(32),
            with_metadata(33),
        ),
        // `sppRelays :: StrictSeq StakePoolRelay`: a list, so its order is part of the value.
        (
            "relays in another order",
            BOTH,
            4,
            pool_with_relays(&[&relay(b'a'), &relay(b'b')]),
            pool_with_relays(&[&relay(b'b'), &relay(b'a')]),
        ),
        // `ConwayRegCert cred SNothing` and `SJust 0`.
        (
            "registration without and with a deposit",
            &[CONWAY],
            4,
            cat(&[&[0x82, 0x00], &cred]),
            cat(&[&[0x83, 0x07], &cred, &[0x00]]),
        ),
        (
            "margin 1/2 and 1/3",
            BOTH,
            4,
            pool(&half, &[0x80], &[0xf6]),
            pool(&[0x82, 0x01, 0x03], &[0x80], &[0xf6]),
        ),
        (
            "no cost models and an empty map",
            BOTH,
            20,
            change(&[0xa0]),
            change(&[0xa1, 0x12, 0xa0]),
        ),
    ];
    for (name, eras, key, a, b) in rows {
        for &era in eras {
            for set in sets(&[&a, &b]) {
                in_body(era, key, &set).unwrap_or_else(|e| panic!("era {era} {name}: {e}"));
            }
        }
    }
    // One script under two languages is two scripts.
    let script = cat(&[&[0x81], &short(&[0x2a; 30])]);
    let wits: &[(u8, &[u8])] = &[(3, &script), (6, &script), (7, &script)];
    for &era in BOTH {
        decode_transaction(era, &tx(era, &[], wits)).expect("three languages");
    }
}

/// Native scripts and datums are compared by the hash of their original bytes. Below decoder
/// version 12 a true repeat is taken too: Haskell drops it, it does not refuse it.
#[test]
fn a_native_script_or_datum_in_two_encodings_is_two_elements() {
    let hash = short(&[6; 28]);
    let script = cat(&[&[0x82, 0x00], &hash]);
    let others = [
        cat(&[&[0x82, 0x00], &wide(&[6; 28])]),
        cat(&[&[0x9f, 0x00], &hash, &[0xff]]),
    ];
    let mut rows = vec![(4, vec![0x00], vec![0x18, 0x00])];
    rows.extend(others.map(|other| (1, script.clone(), other)));
    for (key, a, b) in rows {
        for set in sets(&[&a, &b]) {
            for (era, read) in [
                (CONWAY, in_wits as Read),
                (DIJKSTRA, in_wits),
                (DIJKSTRA, in_sub_wits),
            ] {
                read(era, key, &set).unwrap_or_else(|e| panic!("era {era} key {key}: {e}"));
            }
        }
        for set in sets(&[&a, &a]) {
            in_wits(CONWAY, key, &set).unwrap_or_else(|e| panic!("Conway key {key}: {e}"));
            for read in [in_wits as Read, in_sub_wits] {
                let err = read(DIJKSTRA, key, &set).expect_err("refused in Dijkstra");
                assert!(err.contains("duplicate element"), "key {key}: {err}");
            }
        }
    }
}

/// A transaction metadata label in two encodings.
#[test]
fn a_repeated_metadata_label_is_refused() {
    for &era in BOTH {
        let mut plain = tx(era, &[], &[]);
        assert_eq!(plain.pop(), Some(0xf6), "no metadata");
        let with = |second: u8| cat(&[&plain, &[0xa2, 0x01, 0x61, 0x61, 0x18, second, 0x61, 0x62]]);
        decode_transaction(era, &with(0x02)).unwrap_or_else(|e| panic!("era {era}: {e}"));
        decode_transaction(era, &with(0x01)).expect_err("one label twice");
    }
}

/// Every map a Conway body or its metadata holds, with one key in two encodings.
#[test]
fn one_map_key_in_two_encodings_is_a_repeat() {
    let map = |k1: &[u8], k2: &[u8], v: &[u8]| cat(&[&[0xa2], k1, v, k2, v]);
    let account = |head: fn(&[u8]) -> Vec<u8>| head(&[&[0xe0][..], &[4; 28]].concat());
    let policy = |head: fn(&[u8]) -> Vec<u8>| head(&[6; 28]);
    let voter = |head: fn(&[u8]) -> Vec<u8>| cat(&[&[0x82, 0x02], &head(&[6; 28])]);
    let member = |head: fn(&[u8]) -> Vec<u8>| cat(&[&[0x82, 0x00], &head(&[6; 28])]);
    let action = |index: &[u8]| cat(&[&[0x82], &short(&[1; 32]), index]);
    let vote = [0x82, 0x00, 0xf6];
    let (a, b): (&[u8], &[u8]) = (&[0x41, 0xaa], &[0x58, 0x01, 0xaa]); // one asset name
    let one_vote = cat(&[&[0xa1], &action(&[0x00]), &vote]);
    let half = [0x82, 0x01, 0x02];
    let output = |assets: &[u8]| {
        cat(&[
            &[0x81, 0x82, 0x58, 0x1d, 0x61],
            &[1; 28],
            &[0x82, 0x01],
            assets,
        ])
    };
    let list_of = |p: Vec<u8>| cat(&[&[0x81], &p]);
    let rows: Vec<(&str, u8, Vec<u8>)> = vec![
        (
            "withdrawals",
            5,
            map(&account(short), &account(wide), &[0x01]),
        ),
        (
            "mint: policy",
            9,
            map(&policy(short), &policy(wide), &[0xa1, 0x41, 0xaa, 0x01]),
        ),
        (
            "mint: asset",
            9,
            cat(&[&[0xa1], &policy(short), &map(a, b, &[0x01])]),
        ),
        (
            "votes: voter",
            19,
            map(&voter(short), &voter(wide), &one_vote),
        ),
        (
            "votes: action",
            19,
            cat(&[
                &[0xa1],
                &voter(short),
                &map(&action(&[0x00]), &action(&[0x18, 0x00]), &vote),
            ]),
        ),
        (
            "treasury withdrawals",
            20,
            list_of(proposal(
                &[0x01],
                &cat(&[
                    &[0x83, 0x02],
                    &map(&account(short), &account(wide), &[0x01]),
                    &[0xf6],
                ]),
            )),
        ),
        (
            "members to add",
            20,
            list_of(proposal(
                &[0x01],
                &update_committee(&[0x80], &map(&member(short), &member(wide), &[0x01]), &half),
            )),
        ),
        (
            "cost models",
            20,
            list_of(proposal(
                &[0x01],
                &parameter_change(&cat(&[
                    &[0xa1, 0x12],
                    &map(&[0x09], &[0x18, 0x09], &[0x80]),
                ])),
            )),
        ),
        (
            "parameter update",
            20,
            list_of(proposal(
                &[0x01],
                &parameter_change(&map(&[0x00], &[0x18, 0x00], &[0x01])),
            )),
        ),
    ];
    let mut wrong = Vec::new();
    for &era in BOTH {
        for (name, key, value) in &rows {
            // The form differs only in one head, so any other refusal would be a broken case:
            // the same bytes with the second key changed to another value must decode.
            if in_body(era, *key, value).is_ok() {
                wrong.push(format!("era {era} {name}: taken"));
            }
        }
        // The outputs are key 1, which `tx` writes itself.
        for (name, assets) in [
            (
                "output: policy",
                map(&policy(short), &policy(wide), &[0xa1, 0x41, 0xaa, 0x01]),
            ),
            (
                "output: asset",
                cat(&[&[0xa1], &policy(short), &map(a, b, &[0x01])]),
            ),
        ] {
            let plain = tx(era, &[], &[]);
            let at = plain
                .windows(4)
                .position(|w| w == [0x01, 0x80, 0x02, 0x00])
                .expect("the empty outputs");
            let bytes = cat(&[&plain[..=at], &output(&assets), &plain[at + 2..]]);
            if decode_transaction(era, &bytes).is_ok() {
                wrong.push(format!("era {era} {name}: taken"));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );

    // Controls: each map with two different keys, and the redeemer map, which Haskell reads with
    // `Map.fromList` at every version, so that it takes a repeated key.
    for &era in BOTH {
        for (key, value) in [
            (
                5,
                map(
                    &account(short),
                    &wide(&[&[0xe0][..], &[5; 28]].concat()),
                    &[0x01],
                ),
            ),
            (
                9,
                map(&policy(short), &wide(&[7; 28]), &[0xa1, 0x41, 0xaa, 0x01]),
            ),
            (
                9,
                cat(&[
                    &[0xa1],
                    &policy(short),
                    &map(a, &[0x58, 0x01, 0xab], &[0x01]),
                ]),
            ),
            (
                19,
                cat(&[
                    &[0xa1],
                    &voter(short),
                    &map(&action(&[0x00]), &action(&[0x18, 0x01]), &vote),
                ]),
            ),
            (
                20,
                list_of(proposal(
                    &[0x01],
                    &parameter_change(&cat(&[
                        &[0xa1, 0x12],
                        &map(&[0x09], &[0x18, 0x0a], &[0x80]),
                    ])),
                )),
            ),
            (
                20,
                list_of(proposal(
                    &[0x01],
                    &parameter_change(&map(&[0x00], &[0x18, 0x01], &[0x01])),
                )),
            ),
        ] {
            in_body(era, key, &value)
                .unwrap_or_else(|e| panic!("control: era {era} key {key}: {e}"));
        }
        let redeemers = map(
            &[0x82, 0, 0],
            &[0x82, 0, 0x18, 0],
            &[0x82, 0x01, 0x82, 0, 0],
        );
        in_wits(era, 5, &redeemers).expect("a repeated redeemer pointer is taken");
    }
}

/// A key hash of any other length is refused as a required signer.
#[test]
fn a_required_signer_of_the_wrong_length_is_refused() {
    for &era in BOTH {
        in_body(era, 14, &cat(&[&[0x81], &short(&[6; 28])])).expect("28 bytes");
        for len in [24, 27, 29, 32] {
            in_body(era, 14, &cat(&[&[0x81], &short(&vec![6; len])]))
                .expect_err(&format!("era {era}: {len} bytes"));
        }
        in_body(era, 14, &[0x81, 0x40]).expect_err("no bytes");
    }
}
