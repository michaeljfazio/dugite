//! The transaction of the Dijkstra era against the golden files of cardano-ledger and
//! ouroboros-consensus (cardano-node 12.0.1), and what of it is refused.
//!
//! `Golden.hs` below is `eras/dijkstra/impl/testlib/Test/Cardano/Ledger/Dijkstra/Binary/
//! Golden.hs` of cardano-ledger 12.0.1. Real transactions are in `dijkstra_block_codec.rs`.

use blst::min_sig::{PublicKey, Signature};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash28};
use dugite_primitives::transaction::{
    Certificate, PoolBlsKey, ScriptRef, SubTransaction, Transaction, TransactionOutput,
};
use dugite_serialization::{
    decode_transaction, decode_transaction_for_era, encode_dijkstra_block_body,
    encode_dijkstra_certificate, encode_transaction,
};
use std::collections::BTreeMap;

const DIJKSTRA: u16 = 7;
const CONWAY: u16 = 6;

fn fixture(path: &str) -> Vec<u8> {
    let path = format!("{}/tests/{path}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn golden_tx() -> Vec<u8> {
    fixture("fixtures/dijkstra/golden_tx.cbor")
}

fn head(major: u8, n: usize) -> Vec<u8> {
    let major = major << 5;
    match n {
        0..=23 => vec![major | n as u8],
        24..=255 => vec![major | 24, n as u8],
        _ => [&[major | 25], &(n as u16).to_be_bytes()[..]].concat(),
    }
}

fn bytes(b: &[u8]) -> Vec<u8> {
    [head(2, b.len()), b.to_vec()].concat()
}

fn array(items: &[Vec<u8>]) -> Vec<u8> {
    [head(4, items.len()), items.concat()].concat()
}

fn list(items: &[Vec<u8>], indefinite: bool) -> Vec<u8> {
    if indefinite {
        [vec![0x9f], items.concat(), vec![0xff]].concat()
    } else {
        array(items)
    }
}

fn map(entries: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut out = head(5, entries.len());
    for (key, value) in entries {
        out.extend(head(0, usize::from(*key)));
        out.extend(value);
    }
    out
}

fn credential(tag: u8, byte: u8) -> Vec<u8> {
    array(&[vec![tag], bytes(&[byte; 28])])
}

fn account(byte: u8) -> Vec<u8> {
    bytes(&[&[0xe0][..], &[byte; 28]].concat())
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Level {
    Top,
    Sub,
}
const LEVELS: [Level; 2] = [Level::Top, Level::Sub];

/// The smallest body of the level, and `extra`.
fn body(level: Level, extra: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut entries = vec![(0, vec![0x80]), (1, vec![0x80])];
    if level == Level::Top {
        entries.push((2, vec![0x00]));
    }
    entries.extend_from_slice(extra);
    map(&entries)
}

fn tx_of(body: Vec<u8>, witnesses: Vec<u8>, aux: Vec<u8>) -> Vec<u8> {
    array(&[body, witnesses, aux])
}

fn decode(cbor: &[u8]) -> Result<Transaction, String> {
    decode_transaction(DIJKSTRA, cbor).map_err(|e| e.to_string())
}

/// A transaction whose body, or the body of whose one sub-transaction, has `extra`.
fn with_body(level: Level, extra: &[(u8, Vec<u8>)]) -> Result<Transaction, String> {
    let of = |level, extra: &[_]| tx_of(body(level, extra), vec![0xa0], vec![0xf6]);
    decode(&match level {
        Level::Top => of(Level::Top, extra),
        Level::Sub => of(Level::Top, &[(23, array(&[of(Level::Sub, extra)]))]),
    })
}

fn with_witnesses(witnesses: Vec<u8>) -> Result<Transaction, String> {
    decode(&tx_of(body(Level::Top, &[]), witnesses, vec![0xf6]))
}

fn with_aux(aux: Vec<u8>) -> Result<Transaction, String> {
    decode(&tx_of(body(Level::Top, &[]), vec![0xa0], aux))
}

#[track_caller]
fn refused<T: std::fmt::Debug>(result: Result<T, String>, why: &str) {
    let error = result.expect_err(why);
    assert!(error.contains(why), "{why:?} is not in: {error}");
}

// ── golden transaction ──────────────────────────────────────────────────────────────────────

/// `exampleDijkstraTx`: every field of the body but keys 24 and 27, every script language, and a
/// sub-transaction with every field it can have. The hash is that of `hashtx.hex`.
#[test]
fn the_golden_transaction_decodes_and_encodes_to_the_same_bytes() {
    let golden = golden_tx();
    let tx = decode(&golden).unwrap();
    assert!(tx.is_valid);
    // `hashAnnotated` of the transaction is over its form in a block, `[body, witnesses,
    // auxiliary data, is_valid]`, with the original bytes of the parts (`Tx.hs:530-552`).
    let aux = tx
        .auxiliary_data
        .as_ref()
        .unwrap()
        .raw_cbor
        .clone()
        .unwrap();
    let in_a_block = array(&[
        tx.raw_body_cbor.clone().unwrap(),
        tx.raw_witness_cbor.clone().unwrap(),
        aux,
        vec![0xf5],
    ]);
    assert_eq!(
        blake2b_256(&in_a_block).to_hex(),
        "01c7f26ff1c2759afab6ac40ed86374e2a382999fec979c11a1f087d53dac861"
    );
    assert_eq!(tx.hash, blake2b_256(tx.raw_body_cbor.as_deref().unwrap()));
    let block = encode_dijkstra_block_body(std::slice::from_ref(&tx), &Default::default());
    assert_eq!(
        items(&items(&block)[0]),
        [in_a_block],
        "copied into a block"
    );

    let body = &tx.body;
    assert_eq!(body.inputs.len(), 1);
    assert_eq!(body.collateral.len(), 1);
    assert_eq!(body.reference_inputs.len(), 1);
    assert!(body.collateral_return.is_some());
    assert_eq!(body.total_collateral.unwrap().0, 8_675_309);
    assert_eq!(body.fee.0, 3);
    assert_eq!(body.guards.len(), 3);
    assert!(matches!(body.guards[2], Credential::Script(_)));
    assert_eq!(
        body.required_signers.len(),
        2,
        "the key hashes of the guards"
    );
    assert_eq!(body.donation.unwrap().0, 1_000_000);
    assert_eq!(body.direct_deposits.len(), 1);
    assert_eq!(body.account_balance_intervals.len(), 3);
    assert_eq!(body.voting_procedures.len(), 3);
    assert!(!body.proposal_procedures.is_empty());
    assert!(body
        .outputs
        .iter()
        .any(|o| matches!(o.script_ref, Some(ScriptRef::PlutusV2(_)))));
    for scripts in [
        &tx.witness_set.plutus_v1_scripts,
        &tx.witness_set.plutus_v2_scripts,
        &tx.witness_set.plutus_v3_scripts,
        &tx.witness_set.plutus_v4_scripts,
    ] {
        assert_eq!(scripts, &[vec![0x47, 0x01, 0, 0, 0x22, 0x22, 0, 0x11]]);
    }
    assert_eq!(tx.witness_set.redeemers.len(), 7);
    assert_eq!(
        tx.auxiliary_data.as_ref().unwrap().plutus_v4_scripts.len(),
        1
    );

    let [sub] = &body.sub_transactions[..] else {
        panic!("one sub-transaction");
    };
    assert_eq!(
        sub.tx_id,
        blake2b_256(sub.raw_body_cbor.as_deref().unwrap())
    );
    assert_eq!(sub.certificates, body.certificates);
    assert_eq!(sub.guards, body.guards);
    assert_eq!(sub.required_top_level_guards.len(), 2);
    let (guard, data) = &sub.required_top_level_guards[0];
    assert!(matches!(guard, Credential::Script(_)));
    assert!(data.is_some());
    assert_eq!(sub.required_top_level_guards[1].1, None);
    assert_eq!(sub.witness_set.plutus_v4_scripts.len(), 1);
    assert!(sub.auxiliary_data.is_some());
}

/// The same transaction written from its fields alone, with no original bytes to copy but
/// those of inline datums. The ledger writes the fields of a map in an order of its own, so
/// they are compared by key.
#[test]
fn the_golden_transaction_is_encoded_from_its_fields() {
    fn output(o: &mut TransactionOutput) {
        o.raw_cbor = None;
    }
    fn sub(s: &mut SubTransaction) {
        s.raw_body_cbor = None;
        s.raw_witness_cbor = None;
        s.outputs.iter_mut().for_each(output);
        s.auxiliary_data.as_mut().unwrap().raw_cbor = None;
    }
    let golden = golden_tx();
    let mut tx = decode(&golden).unwrap();
    tx.raw_cbor = None;
    tx.raw_body_cbor = None;
    tx.raw_witness_cbor = None;
    tx.body.outputs.iter_mut().for_each(output);
    tx.body.collateral_return.iter_mut().for_each(output);
    tx.auxiliary_data.as_mut().unwrap().raw_cbor = None;
    tx.body.sub_transactions.iter_mut().for_each(sub);

    let written = encode_transaction(&tx);
    let (ours, theirs) = (items(&written), items(&golden));
    assert_eq!(ours.len(), 3);
    let (our_body, their_body) = (entries(&ours[0]), entries(&theirs[0]));
    let (our_subs, their_subs) = (items(&our_body[&23]), items(&their_body[&23]));
    let (our_sub, their_sub) = (items(&our_subs[0]), items(&their_subs[0]));
    same_entries("body", &our_body, &their_body, &[20, 23]);
    same_entries(
        "witnesses",
        &entries(&ours[1]),
        &entries(&theirs[1]),
        &[4, 5],
    );
    assert_eq!(ours[2], theirs[2], "auxiliary data");
    let (ours, theirs) = (our_sub, their_sub);
    same_entries(
        "sub body",
        &entries(&ours[0]),
        &entries(&theirs[0]),
        &[20, 24],
    );
    same_entries(
        "sub witnesses",
        &entries(&ours[1]),
        &entries(&theirs[1]),
        &[4, 5],
    );
    assert_eq!(ours[2], theirs[2], "sub auxiliary data");

    // What `same_entries` left out is compared by value: a list inside Plutus data, and a cost
    // model in a proposal, have a definite length here and an indefinite one in the ledger.
    let again = decode(&written).unwrap();
    let (a, b) = (&again.body, &tx.body);
    let (sub_a, sub_b) = (&a.sub_transactions[0], &b.sub_transactions[0]);
    assert_eq!(a.proposal_procedures, b.proposal_procedures);
    assert_eq!(sub_a.proposal_procedures, sub_b.proposal_procedures);
    assert_eq!(
        sub_a.required_top_level_guards,
        sub_b.required_top_level_guards
    );
    for (a, b) in [
        (&again.witness_set, &tx.witness_set),
        (&sub_a.witness_set, &sub_b.witness_set),
    ] {
        assert_eq!(a.plutus_data, b.plutus_data);
        assert_eq!(a.redeemers, b.redeemers);
    }
}

/// `by_value`: the keys that are only counted.
fn same_entries(
    what: &str,
    ours: &BTreeMap<u64, Vec<u8>>,
    theirs: &BTreeMap<u64, Vec<u8>>,
    by_value: &[u64],
) {
    assert_eq!(
        ours.keys().collect::<Vec<_>>(),
        theirs.keys().collect::<Vec<_>>(),
        "{what}"
    );
    for (key, value) in theirs.iter().filter(|(key, _)| !by_value.contains(key)) {
        assert_eq!(
            hex::encode(&ours[key]),
            hex::encode(value),
            "{what}, key {key}"
        );
    }
}

fn items(cbor: &[u8]) -> Vec<Vec<u8>> {
    let mut d = minicbor::Decoder::new(cbor);
    let n = d.array().unwrap().unwrap();
    (0..n).map(|_| item(&mut d, cbor)).collect()
}

fn entries(cbor: &[u8]) -> BTreeMap<u64, Vec<u8>> {
    let mut d = minicbor::Decoder::new(cbor);
    let n = d.map().unwrap().unwrap();
    (0..n)
        .map(|_| (d.u64().unwrap(), item(&mut d, cbor)))
        .collect()
}

fn item(d: &mut minicbor::Decoder<'_>, cbor: &[u8]) -> Vec<u8> {
    let start = d.position();
    d.skip().unwrap();
    cbor[start..d.position()].to_vec()
}

/// ouroboros-consensus: `GenTx_Dijkstra` is `[7, #6.24(transaction)]` and holds the transaction
/// of `Block_Dijkstra`.
#[test]
fn the_golden_gen_tx_of_consensus_decodes() {
    let wire = fixture("../../dugite-network/tests/fixtures/consensus-golden-n2n/GenTx_Dijkstra");
    let mut d = minicbor::Decoder::new(&wire);
    assert_eq!(d.array().unwrap(), Some(2));
    assert_eq!(d.u8().unwrap(), 7);
    assert_eq!(d.tag().unwrap().as_u64(), 24);
    let cbor = d.bytes().unwrap();
    let tx = decode(cbor).unwrap();
    assert_eq!(encode_transaction(&tx), cbor);
}

// ── forms of the transaction ────────────────────────────────────────────────────────────────

/// `goldenIsPhase2ValidFlag` (`Golden.hs`).
#[test]
fn a_submitted_transaction_has_no_flag_or_a_true_one() {
    let body = body(Level::Top, &[]);
    let three = array(&[body.clone(), vec![0xa0], vec![0xf6]]);
    let four = |flag| array(&[body.clone(), vec![0xa0], vec![flag], vec![0xf6]]);
    for cbor in [three, four(0xf5)] {
        let tx = decode(&cbor).unwrap();
        assert!(tx.is_valid);
        assert_eq!(tx.hash, blake2b_256(&body));
    }
    refused(
        decode(&four(0xf4)),
        "value `false` not allowed for `isPhase2Valid`",
    );
    // The place of the flag in a block.
    assert!(decode(&array(&[body.clone(), vec![0xa0], vec![0xf6], vec![0xf5]])).is_err());
    // What a transaction of a block is kept as, where the flag may be false.
    let failed = decode_transaction_for_era(Era::Dijkstra, &four(0xf4)).unwrap();
    assert!(!failed.is_valid);
    // Too few, too many, and something behind the transaction.
    assert!(decode(&array(&[body.clone(), vec![0xa0]])).is_err());
    assert!(decode(&array(&[
        body.clone(),
        vec![0xa0],
        vec![0xf5],
        vec![0xf6],
        vec![0xf6]
    ]))
    .is_err());
    assert!(decode(&[four(0xf5), vec![0x00]].concat()).is_err());
}

/// `goldenSubTransactions` (`Golden.hs`).
#[test]
fn sub_transactions_are_not_empty_and_distinct() {
    let sub = tx_of(body(Level::Sub, &[]), vec![0xa0], vec![0xf6]);
    let with = |subs: Vec<u8>| {
        decode(&tx_of(
            body(Level::Top, &[(23, subs)]),
            vec![0xa0],
            vec![0xf6],
        ))
    };
    let tx = with(array(std::slice::from_ref(&sub))).unwrap();
    assert_eq!(
        tx.body.sub_transactions[0].tx_id,
        blake2b_256(&body(Level::Sub, &[]))
    );
    assert_eq!(
        tx.body.sub_transactions[0].raw_witness_cbor,
        Some(vec![0xa0])
    );
    // `allowTag setTag` (`Decoding/Annotated.hs` L260): with the tag of a set or without it.
    let behind = |tag: u8, subs| with([vec![0xd9, 0x01, tag], subs].concat());
    let tagged = behind(0x02, array(std::slice::from_ref(&sub))).unwrap();
    assert_eq!(tagged.body.sub_transactions, tx.body.sub_transactions);
    assert!(behind(0x03, array(std::slice::from_ref(&sub))).is_err());
    let twice = array(&[sub.clone(), sub]);
    refused(with(array(&[])), "SubTransactions");
    refused(behind(0x02, array(&[])), "SubTransactions");
    refused(with(twice.clone()), "duplicate");
    refused(behind(0x02, twice), "duplicate");
    // A sub-transaction has no flag.
    assert!(with(array(&[array(&[
        body(Level::Sub, &[]),
        vec![0xa0],
        vec![0xf5],
        vec![0xf6]
    ])]))
    .is_err());
}

/// The transaction of preview's block 5,006,020 (slot 131,825,151), the first there with a
/// sub-transaction: its wallet writes the tag.
#[test]
fn the_first_sub_transaction_of_preview_decodes() {
    let block = include_str!("fixtures/dijkstra/preview_block_5006020_sub_transaction.hex");
    let block = hex::decode(block.trim()).unwrap();
    let block = dugite_serialization::decode_block(&block).unwrap();
    let [tx] = &block.transactions[..] else {
        panic!("one transaction");
    };
    let [sub] = &tx.body.sub_transactions[..] else {
        panic!("one sub-transaction");
    };
    assert_eq!(
        sub.tx_id,
        blake2b_256(sub.raw_body_cbor.as_deref().unwrap())
    );
    let paid: Vec<u64> = sub.outputs.iter().map(|o| o.value.coin.0).collect();
    assert_eq!(paid, [5_000_000, 9_974_831_683]);
    assert_eq!(sub.witness_set.vkey_witnesses.len(), 1);
}

// ── fields of the body ──────────────────────────────────────────────────────────────────────

/// `decoderByKey` (`Dijkstra/TxBody.hs:340-483`).
#[test]
fn each_level_has_its_own_keys() {
    let input = || array(&[array(&[bytes(&[7; 32]), vec![0]])]);
    let output = || array(&[bytes(&[&[0x60][..], &[1; 28]].concat()), vec![1]]);
    let interval = || [vec![0xa1], account(1), vec![0x05]].concat();
    for (key, value) in [
        (13, input()),
        (16, output()),
        (17, vec![1]),
        (27, interval()),
    ] {
        with_body(Level::Top, &[(key, value.clone())]).unwrap();
        refused(
            with_body(Level::Sub, &[(key, value)]),
            &format!("Unknown field key {key}"),
        );
    }
    for level in LEVELS {
        for key in [6, 10, 12, 28, 99] {
            refused(
                with_body(level, &[(key, vec![1])]),
                &format!("Unknown field key {key}"),
            );
        }
        refused(
            with_body(level, &[(3, vec![1]), (3, vec![1])]),
            "Duplicate field key 3",
        );
    }
    refused(
        with_body(Level::Sub, &[(2, vec![1])]),
        "Unknown field key 2",
    );
}

/// `fieldGuarded` with a "must be non-empty when supplied" for each of these.
#[test]
fn a_field_that_is_there_is_not_empty() {
    for level in LEVELS {
        for (key, empty) in [
            (4, 0x80),
            (5, 0xa0),
            (9, 0xa0),
            (14, 0x80),
            (18, 0x80),
            (19, 0xa0),
            (20, 0x80),
            (24, 0xa0),
            (25, 0xa0),
            (26, 0xa0),
        ] {
            let result = with_body(level, &[(key, vec![empty])]);
            assert!(result.is_err(), "{level:?}, key {key}");
        }
        refused(with_body(level, &[(22, vec![0])]), "Treasury Donation");
    }
    for (key, empty) in [(13, 0x80), (23, 0x80), (27, 0xa0)] {
        assert!(
            with_body(Level::Top, &[(key, vec![empty])]).is_err(),
            "key {key}"
        );
    }
}

// ── every list, set and map ─────────────────────────────────────────────────────────────────

/// How a container is written, all from cardano-ledger 12.0.1 at decoder version 12. `B` is
/// `libs/cardano-ledger-binary/src/Cardano/Ledger/Binary/Decoding`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// The tag 258 may be there (`allowTag setTag`), and no element twice:
    /// `decodeSetLikeEnforceNoDuplicates` (`B/Decoder.hs` L1050-1071) of `Set` and `OSet`,
    /// `decodeNonEmptySetLikeEnforceNoDuplicatesAnn` (`B/Annotated.hs` L252-261),
    /// `scriptDecoderV9` (`Alonzo/TxWits.hs` L766-776).
    Set,
    /// No tag, and an element may be there twice: `decodeList`, `decodeStrictSeq`
    /// (`B/Decoder.hs` L1136-1139).
    List,
    /// No tag, and no key twice: `decodeMapByKey` (`B/Decoder.hs` L795-812),
    /// `decodeNonEmptyMapNoDuplicatesAnn` (`B/Annotated.hs` L284-297), `decodeSparseKeyed`
    /// (`B/Decoder.hs` L1220-1284).
    Map,
    /// `Metadatum` and `Data`: a map that is a list of its pairs (`Metadata.hs` L240-257).
    Pairs,
}

struct Container {
    name: &'static str,
    kind: Kind,
    may_be_empty: bool,
    /// Two elements (a key and its value in a map), and one that is the first again.
    items: [Vec<u8>; 3],
    place: Box<dyn Fn(Vec<u8>) -> Result<Transaction, String>>,
}

/// Every container that the decoder of a transaction reads, at both levels.
fn containers() -> Vec<Container> {
    use Kind::{List, Map, Pairs, Set};
    fn pair(key: Vec<u8>, value: &[u8]) -> Vec<u8> {
        [key, value.to_vec()].concat()
    }
    fn map_of(entries: &[Vec<u8>]) -> Vec<u8> {
        [head(5, entries.len()), entries.concat()].concat()
    }
    /// Entries of a map with the values 1, 2 and 3; the third has the first key.
    fn entries(key: impl Fn(u8) -> Vec<u8>) -> [Vec<u8>; 3] {
        [pair(key(1), &[1]), pair(key(2), &[2]), pair(key(1), &[3])]
    }
    /// Elements of a list; the third is the first.
    fn elements(element: impl Fn(u8) -> Vec<u8>) -> [Vec<u8>; 3] {
        [element(1), element(2), element(1)]
    }
    let hash28 = |n: u8| bytes(&[n; 28]);
    let hash32 = |n: u8| bytes(&[n; 32]);
    let key = |n: u8| credential(0, n);
    let input = move |n: u8| array(&[hash32(n), vec![0]]);
    let address = || bytes(&[&[0x60][..], &[1; 28]].concat());
    let output = move |n: u8| array(&[address(), vec![n]]);
    let null = vec![0xf6];
    let script = |n: u8| array(&[vec![4], vec![n]]);
    let action_id = move |n: u8| array(&[hash32(n), vec![0]]);
    let vote = || array(&[vec![1], vec![0xf6]]);
    let voter = move |n: u8| array(&[vec![2], hash28(n)]);
    let anchor = move || array(&[vec![0x61, b'u'], hash32(1)]);
    let proposal = move |n: u8, action: Vec<u8>| array(&[vec![n], account(1), action, anchor()]);
    let half = || vec![0xd8, 0x1e, 0x82, 1, 2];
    let pool = move |owners: Vec<u8>, relays: Vec<u8>| {
        array(&[
            vec![3],
            hash28(1),
            hash32(2),
            vec![5],
            vec![6],
            half(),
            account(1),
            owners,
            relays,
            vec![0xf6],
        ])
    };
    let sub = |n: u8| tx_of(body(Level::Sub, &[(3, vec![n])]), vec![0xa0], vec![0xf6]);

    let mut all = Vec::new();
    for level in LEVELS {
        type Wrap = Box<dyn Fn(Vec<u8>) -> Vec<u8>>;
        let mut in_body = |name, field: u8, kind, may_be_empty, items, wrap: Wrap| {
            let place = Box::new(move |value| with_body(level, &[(field, wrap(value))]));
            all.push(Container {
                name,
                kind,
                may_be_empty,
                items,
                place,
            });
        };
        let is: fn() -> Wrap = || Box::new(|value| value);

        // `Dijkstra/TxBody.hs` L362-466. Inputs and outputs have no check of their own here, and
        // their fields are there already: they are below.
        in_body(
            "4 certificates",
            4,
            Set,
            false,
            elements(|n| array(&[vec![7], key(n), vec![2]])),
            is(),
        );
        in_body("5 withdrawals", 5, Map, false, entries(account), is());
        in_body(
            "9 mint",
            9,
            Map,
            false,
            [1, 2, 1].map(|n| pair(hash28(n), &map_of(&[pair(vec![0x40], &[1])]))),
            is(),
        );
        in_body(
            "9 mint, assets of a policy",
            9,
            Map,
            false,
            entries(|n| vec![0x41, n]),
            Box::new(move |assets| map_of(&[pair(hash28(1), &assets)])),
        );
        in_body("14 guards", 14, Set, false, elements(key), is());
        in_body(
            "14 guards, key hashes",
            14,
            Set,
            false,
            elements(hash28),
            is(),
        );
        in_body("18 reference inputs", 18, Set, false, elements(input), is());
        in_body(
            "19 votes",
            19,
            Map,
            false,
            [1, 2, 1].map(|n| pair(voter(n), &map_of(&[pair(action_id(n), &vote())]))),
            is(),
        );
        in_body(
            "19 votes of a voter",
            19,
            Map,
            false,
            [1, 2, 1].map(|n| pair(action_id(n), &vote())),
            Box::new(move |votes| map_of(&[pair(voter(1), &votes)])),
        );
        in_body(
            "20 proposals",
            20,
            Set,
            false,
            elements(|n| proposal(n, array(&[vec![6]]))),
            is(),
        );
        in_body(
            "24 required top-level guards",
            24,
            Map,
            false,
            entries(key),
            is(),
        );
        in_body("25 direct deposits", 25, Map, false, entries(account), is());
        in_body(
            "26 balance intervals",
            26,
            Map,
            false,
            entries(account),
            is(),
        );

        // Values of certificates (`State/StakePool.hs` L842-843) and of governance actions
        // (`Conway/Governance/Procedures.hs` L956-985).
        in_body(
            "owners of a pool",
            4,
            Set,
            true,
            elements(hash28),
            Box::new(move |owners| array(&[pool(owners, vec![0x80])])),
        );
        in_body(
            "relays of a pool",
            4,
            List,
            true,
            elements(|n| array(&[vec![2], vec![0x61, b'a' + n]])),
            Box::new(move |relays| array(&[pool(vec![0x80], relays)])),
        );
        let action = move |action: Vec<u8>| array(&[proposal(1, action)]);
        in_body(
            "treasury withdrawals",
            20,
            Map,
            true,
            entries(account),
            Box::new(move |map| action(array(&[vec![2], map, vec![0xf6]]))),
        );
        in_body(
            "members to remove",
            20,
            Set,
            true,
            elements(key),
            Box::new(move |set| action(array(&[vec![4], vec![0xf6], set, vec![0xa0], half()]))),
        );
        in_body(
            "members to add",
            20,
            Map,
            true,
            entries(key),
            Box::new(move |map| action(array(&[vec![4], vec![0xf6], vec![0x80], map, half()]))),
        );
        // `Core/PParams.hs` L263-299 and `Plutus/CostModels.hs` L373.
        let update =
            move |update: Vec<u8>| action(array(&[vec![0], vec![0xf6], update, vec![0xf6]]));
        in_body(
            "parameter update",
            20,
            Map,
            true,
            entries(|n| vec![n - 1]),
            Box::new(update),
        );
        in_body(
            "cost models",
            20,
            Map,
            true,
            [1, 2, 1].map(|n| pair(vec![n], &array(&[vec![n]]))),
            Box::new(move |models| update(map(&[(18, models)]))),
        );
        in_body(
            "costs of a model",
            20,
            List,
            true,
            elements(|n| vec![n]),
            Box::new(move |costs| update(map(&[(18, map(&[(1, costs)]))]))),
        );

        let whole = move |body: Vec<u8>, witnesses: Vec<u8>, aux: Vec<u8>| {
            let tx = tx_of(body, witnesses, aux);
            decode(&match level {
                Level::Top => tx,
                Level::Sub => tx_of(body_of_top_with(array(&[tx])), vec![0xa0], vec![0xf6]),
            })
        };
        let mut push = |name, kind, may_be_empty, items, place| {
            all.push(Container {
                name,
                kind,
                may_be_empty,
                items,
                place,
            });
        };
        let with = move |inputs: Vec<u8>, outputs: Vec<u8>| {
            let mut fields = vec![(0, inputs), (1, outputs)];
            if level == Level::Top {
                fields.push((2, vec![0]));
            }
            whole(map(&fields), vec![0xa0], vec![0xf6])
        };
        push(
            "0 inputs",
            Set,
            true,
            elements(input),
            Box::new(move |v| with(v, vec![0x80])),
        );
        push(
            "1 outputs",
            List,
            true,
            elements(output),
            Box::new(move |v| with(vec![0x80], v)),
        );
        // `Mary/Value.hs` L396-428: `decodeDijkstra`.
        let value = move |assets: Vec<u8>| {
            let value = array(&[vec![1], assets]);
            with(vec![0x80], array(&[array(&[address(), value])]))
        };
        push(
            "policies of a value",
            Map,
            false,
            [1, 2, 1].map(|n| pair(hash28(n), &map_of(&[pair(vec![0x40], &[1])]))),
            Box::new(value),
        );
        push(
            "assets of a policy",
            Map,
            false,
            entries(|n| vec![0x41, n]),
            Box::new(move |assets| value(map_of(&[pair(hash28(1), &assets)]))),
        );

        // `Alonzo/TxWits.hs` L665-677, and `Dijkstra/Scripts.hs` L296-321 for the native script.
        let witness = move |field: u8, value: Vec<u8>| {
            whole(body(level, &[]), map(&[(field, value)]), vec![0xf6])
        };
        let fields: [(&str, u8, Kind, [Vec<u8>; 3]); 9] = [
            (
                "witnesses 0 keys",
                0,
                Set,
                elements(|n| array(&[hash32(n), bytes(&[n; 64])])),
            ),
            ("witnesses 1 native scripts", 1, Set, elements(script)),
            (
                "witnesses 2 bootstrap",
                2,
                Set,
                elements(|n| array(&[hash32(n), bytes(&[n; 64]), hash32(n), vec![0x41, 0xa0]])),
            ),
            ("witnesses 3 PlutusV1", 3, Set, elements(|n| vec![0x41, n])),
            ("witnesses 4 datums", 4, Set, elements(|n| vec![n])),
            (
                "witnesses 5 redeemers",
                5,
                Map,
                [1, 2, 1].map(|n| {
                    let units = array(&[vec![1], vec![1]]);
                    pair(array(&[vec![0], vec![n]]), &array(&[vec![1], units]))
                }),
            ),
            ("witnesses 6 PlutusV2", 6, Set, elements(|n| vec![0x41, n])),
            ("witnesses 7 PlutusV3", 7, Set, elements(|n| vec![0x41, n])),
            ("witnesses 8 PlutusV4", 8, Set, elements(|n| vec![0x41, n])),
        ];
        for (name, field, kind, items) in fields {
            push(
                name,
                kind,
                false,
                items,
                Box::new(move |v| witness(field, v)),
            );
        }
        push(
            "scripts of a native script",
            List,
            true,
            elements(script),
            Box::new(move |v| witness(1, array(&[array(&[vec![1], v])]))),
        );
        push(
            "a list in a datum",
            List,
            true,
            elements(|n| vec![n]),
            Box::new(move |v| witness(4, array(&[v]))),
        );
        push(
            "a map in a datum",
            Pairs,
            true,
            entries(|n| vec![n]),
            Box::new(move |v| witness(4, array(&[v]))),
        );

        // `Alonzo/TxAuxData.hs` L216-288.
        let aux = move |aux: Vec<u8>| whole(body(level, &[]), vec![0xa0], aux);
        let aux_field = move |field: u8, value: Vec<u8>| {
            aux([vec![0xd9, 0x01, 0x03], map(&[(field, value)])].concat())
        };
        push(
            "metadata alone",
            Map,
            true,
            entries(|n| vec![n]),
            Box::new(aux),
        );
        push(
            "metadata before scripts",
            Map,
            true,
            entries(|n| vec![n]),
            Box::new(move |v| aux(array(&[v, vec![0x80]]))),
        );
        push(
            "scripts behind metadata",
            List,
            true,
            elements(script),
            Box::new(move |v| aux(array(&[vec![0xa0], v]))),
        );
        push(
            "auxiliary 0 metadata",
            Map,
            true,
            entries(|n| vec![n]),
            Box::new(move |v| aux_field(0, v)),
        );
        push(
            "auxiliary 1 native scripts",
            List,
            true,
            elements(script),
            Box::new(move |v| aux_field(1, v)),
        );
        for (name, field) in [
            ("auxiliary 2 PlutusV1", 2),
            ("auxiliary 3 PlutusV2", 3),
            ("auxiliary 4 PlutusV3", 4),
            ("auxiliary 5 PlutusV4", 5),
        ] {
            let items = elements(|n| vec![0x41, n]);
            push(
                name,
                List,
                true,
                items,
                Box::new(move |v| aux_field(field, v)),
            );
        }
        push(
            "a list in metadata",
            List,
            true,
            elements(|n| vec![n]),
            Box::new(move |v| aux(map(&[(1, v)]))),
        );
        push(
            "a map in metadata",
            Pairs,
            true,
            entries(|n| vec![n]),
            Box::new(move |v| aux(map(&[(1, v)]))),
        );
    }

    // Of the top level alone (`Dijkstra/TxBody.hs` L389, L441-443, L461-469).
    let mut top = |name, field: u8, kind, items| {
        all.push(Container {
            name,
            kind,
            may_be_empty: false,
            items,
            place: Box::new(move |value| with_body(Level::Top, &[(field, value)])),
        });
    };
    top("13 collateral", 13, Set, elements(input));
    top("23 sub-transactions", 23, Set, elements(sub));
    top("27 starting balance intervals", 27, Map, entries(account));
    top(
        "24 required top-level guards without data",
        24,
        Map,
        [1, 2, 1].map(|n| pair(key(n), &null)),
    );
    all
}

/// The body of a top level with these sub-transactions.
fn body_of_top_with(subs: Vec<u8>) -> Vec<u8> {
    body(Level::Top, &[(23, subs)])
}

/// Each with a definite and an indefinite length, with the tag of a set and with another, empty,
/// and with an element that is there already.
#[test]
fn every_container_is_read_in_the_forms_that_the_ledger_reads() {
    let mut wrong = Vec::new();
    let mut judged = 0;
    for container in containers() {
        let Container {
            name,
            kind,
            may_be_empty,
            items,
            place,
        } = container;
        let [first, second, again] = items;
        let is_map = matches!(kind, Kind::Map | Kind::Pairs);
        for (tag, tag_allowed) in [
            (&[][..], true),
            (&[0xd9, 0x01, 0x02], kind == Kind::Set),
            (&[0xda, 0, 0, 0x01, 0x02], kind == Kind::Set),
            // Not the tag of a set.
            (&[0xd9, 0x01, 0x04], false),
        ] {
            for indefinite in [false, true] {
                for (what, content, allowed) in [
                    ("one", vec![&first], true),
                    ("two", vec![&first, &second], true),
                    ("not sorted", vec![&second, &first], true),
                    ("none", vec![], may_be_empty),
                    (
                        "one twice",
                        vec![&first, &second, &again],
                        matches!(kind, Kind::List | Kind::Pairs),
                    ),
                ] {
                    let major = if is_map { 5 } else { 4 };
                    let (open, close) = match indefinite {
                        true => (vec![(major << 5) | 31], vec![0xff]),
                        false => (head(major, content.len()), vec![]),
                    };
                    let content: Vec<u8> = content.into_iter().flatten().copied().collect();
                    let value = [tag.to_vec(), open, content, close].concat();
                    let result = place(value);
                    judged += 1;
                    if result.is_ok() != (allowed && tag_allowed) {
                        wrong.push(format!(
                            "{name}, tag {tag:02x?}, indefinite {indefinite}, {what}: {:?}",
                            result.map(|_| ())
                        ));
                    }
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of {judged}:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// The other tags: 30 of a rational number is demanded (`decodeIntegralRational`, `B/DecCBOR.hs`
/// L272-281), 24 of a datum and a script in an output too (`decodeCIC`), and 259 stands in front
/// of the keyed form of auxiliary data alone (`Alonzo/TxAuxData.hs` L224).
#[test]
fn the_other_tags_are_demanded() {
    let margin = |margin: Vec<u8>| {
        let mut pool = vec![vec![3], bytes(&[1; 28]), bytes(&[2; 32]), vec![5], vec![6]];
        pool.extend([margin, account(1), vec![0x80], vec![0x80], vec![0xf6]]);
        with_body(Level::Top, &[(4, array(&[array(&pool)]))])
    };
    margin(vec![0xd8, 0x1e, 0x82, 1, 2]).unwrap();
    margin(vec![0xd8, 0x1e, 0x9f, 1, 2, 0xff]).unwrap();
    assert!(margin(vec![0x82, 1, 2]).is_err());
    assert!(margin(vec![0xd9, 0x01, 0x02, 0x82, 1, 2]).is_err());
    assert!(margin(vec![0xd8, 0x1e, 0x82, 1, 0]).is_err());

    let output = |field, value: Vec<u8>| {
        let address = bytes(&[&[0x60][..], &[1; 28]].concat());
        with_body(
            Level::Top,
            &[(16, map(&[(0, address), (1, vec![1]), (field, value)]))],
        )
    };
    let script = array(&[vec![0], array(&[vec![4], vec![1]])]);
    let nested = |inner: &[u8]| [vec![0xd8, 0x18], bytes(inner)].concat();
    output(2, array(&[vec![1], nested(&[1])])).unwrap();
    output(3, nested(&script)).unwrap();
    assert!(output(2, array(&[vec![1], bytes(&[1])])).is_err());
    assert!(output(3, bytes(&script)).is_err());
    assert!(output(3, script).is_err());

    with_aux(vec![0xd9, 0x01, 0x03, 0xa0]).unwrap();
    assert!(with_aux(vec![0xd9, 0x01, 0x03, 0x82, 0xa0, 0x80]).is_err());
    assert!(with_aux(vec![0xd9, 0x01, 0x02, 0xa0]).is_err());
}

/// What came with a tag or an indefinite length is kept, and goes into a block as it came
/// (`MemoBytes`); a sub-transaction does so even where its parent is encoded from its fields.
#[test]
fn a_transaction_goes_into_a_block_as_it_was_read() {
    let sub = tx_of(
        body(
            Level::Sub,
            &[(
                14,
                vec![0x9f, 0x58, 0x1c]
                    .into_iter()
                    .chain([5; 28])
                    .chain([0xff])
                    .collect(),
            )],
        ),
        vec![0xbf, 0xff],
        vec![0xf6],
    );
    let subs = [vec![0xd9, 0x01, 0x02, 0x9f], sub.clone(), vec![0xff]].concat();
    let cbor = tx_of(body(Level::Top, &[(23, subs)]), vec![0xa0], vec![0xf6]);
    let tx = decode(&cbor).unwrap();
    assert_eq!(tx.raw_cbor.as_deref(), Some(&cbor[..]));
    let block = encode_dijkstra_block_body(std::slice::from_ref(&tx), &Default::default());
    let in_block = array(&[cbor[1..].to_vec(), vec![0xf5]]);
    // The block writes four parts; `cbor` is the first three behind their header.
    let in_block = [vec![0x84], in_block[1..].to_vec()].concat();
    assert_eq!(block, array(&[array(&[in_block]), vec![0xf6], vec![0xf6]]));
    let from_fields = encode_transaction(&tx);
    assert!(from_fields.windows(sub.len()).any(|part| part == sub));
}

/// `goldenGuards` (`Golden.hs`).
#[test]
fn guards_are_credentials_or_key_hashes_and_distinct() {
    let key_hash = bytes(&[5; 28]);
    let key = Credential::VerificationKey(Hash28::from_bytes([5; 28]));
    let guards = |tx: Transaction, level| match level {
        Level::Top => tx.body.guards,
        Level::Sub => tx.body.sub_transactions[0].guards.clone(),
    };
    for level in LEVELS {
        for tag in [vec![], vec![0xd9, 0x01, 0x02]] {
            for indefinite in [false, true] {
                let with = |items: &[Vec<u8>]| {
                    let value = [tag.clone(), list(items, indefinite)].concat();
                    with_body(level, &[(14, value)])
                };
                for element in [key_hash.clone(), credential(0, 5)] {
                    let tx = with(std::slice::from_ref(&element)).unwrap();
                    assert_eq!(guards(tx, level), std::slice::from_ref(&key));
                    assert!(with(&[element.clone(), element]).is_err(), "twice");
                }
                refused(with(&[]), "Guards");
                // The first element says what the others are.
                assert!(with(&[key_hash.clone(), credential(0, 6)]).is_err());
                assert!(with(&[credential(0, 6), key_hash.clone()]).is_err());
                let tx = with(&[credential(1, 9), credential(0, 5)]).unwrap();
                let script = Credential::Script(Hash28::from_bytes([9; 28]));
                assert_eq!(guards(tx, level), [script, key.clone()]);
            }
        }
    }
}

/// `decodeRequiredTopLevelGuards` (`Dijkstra/TxBody.hs:470-473`).
#[test]
fn required_top_level_guards_are_a_map_without_repeats() {
    let datum = vec![0xd8, 0x79, 0x9f, 0x01, 0xff];
    for level in LEVELS {
        let with = |map: Vec<u8>| with_body(level, &[(24, map)]);
        let entry = |tag, byte, data: &[u8]| [credential(tag, byte), data.to_vec()].concat();
        for (open, close) in [(vec![0xa2], vec![]), (vec![0xbf], vec![0xff])] {
            let value = [open, entry(1, 7, &datum), entry(0, 7, &[0xf6]), close].concat();
            let tx = with(value).unwrap();
            let guards = match level {
                Level::Top => &tx.body.required_top_level_guards,
                Level::Sub => &tx.body.sub_transactions[0].required_top_level_guards,
            };
            assert_eq!(guards.len(), 2);
            assert_eq!(guards[0].0, Credential::Script(Hash28::from_bytes([7; 28])));
            assert!(guards[0].1.is_some() && guards[1].1.is_none());
        }
        refused(with(vec![0xa0]), "Got an empty map, expected non-empty");
        refused(
            with(vec![0xbf, 0xff]),
            "Got an empty map, expected non-empty",
        );
        let twice = [vec![0xa2], entry(0, 7, &[0xf6]), entry(0, 7, &datum)].concat();
        assert!(with(twice).is_err());
        // A set, a bare key hash, and no data at all.
        assert!(with(array(&[credential(0, 7)])).is_err());
        assert!(with([vec![0xa1], bytes(&[7; 28]), vec![0xf6]].concat()).is_err());
        assert!(with([vec![0xa1], credential(0, 7)].concat()).is_err());
    }
}

/// `Dijkstra/TxCert.hs:236-250`.
#[test]
fn certificates_without_deposits_are_gone() {
    for level in LEVELS {
        for (certificate, why) in [
            (array(&[vec![0], credential(0, 1)]), "without deposits"),
            (array(&[vec![1], credential(0, 1)]), "without deposits"),
            (
                array(&[vec![5], bytes(&[1; 28]), bytes(&[2; 28]), bytes(&[3; 32])]),
                "Genesis delegation",
            ),
            (
                array(&[vec![6], array(&[vec![0], vec![0xa0]])]),
                "MIR certificates",
            ),
        ] {
            refused(with_body(level, &[(4, array(&[certificate]))]), why);
        }
        let with_deposit = array(&[vec![7], credential(0, 1), vec![5]]);
        with_body(level, &[(4, array(std::slice::from_ref(&with_deposit)))]).unwrap();
        // Twice the same is refused, as a set has no repeats.
        assert!(with_body(level, &[(4, array(&[with_deposit.clone(), with_deposit]))]).is_err());
    }
}

// ── pool registration ───────────────────────────────────────────────────────────────────────

/// A point of the curve that is not in the group, as the 96 bytes of a signature.
fn signature_outside_the_group() -> Vec<u8> {
    (1u8..)
        .find_map(|x| {
            let mut compressed = [0; 48];
            (compressed[0], compressed[47]) = (0x80, x);
            let point = Signature::uncompress(&compressed).ok()?;
            (!point.subgroup_check()).then(|| point.serialize().to_vec())
        })
        .unwrap()
}

/// The same for the 192 bytes of a public key.
fn public_key_outside_the_group() -> Vec<u8> {
    (1u8..)
        .find_map(|x| {
            let mut compressed = [0; 96];
            (compressed[0], compressed[95]) = (0x80, x);
            let point = PublicKey::uncompress(&compressed).ok()?;
            point
                .validate()
                .is_err()
                .then(|| point.serialize().to_vec())
        })
        .unwrap()
}

fn pool_registration(slot: &[Vec<u8>]) -> Vec<u8> {
    let mut fields = vec![vec![3], bytes(&[1; 28]), bytes(&[2; 32])];
    fields.extend_from_slice(slot);
    fields.extend([
        vec![5],
        vec![6],
        vec![0xd8, 0x1e, 0x82, 1, 10],
        account(1),
        [vec![0xd9, 1, 2], array(&[bytes(&[1; 28])])].concat(),
        vec![0x80],
        vec![0xf6],
    ]);
    array(&fields)
}

/// `State/StakePool.hs:785-850` (cardano-ledger-core 12.0.1): behind the VRF key hash stands the
/// key with its proof of possession, or null, or nothing.
#[test]
fn a_pool_registration_has_a_bls_key_or_null_or_neither() {
    let (key, proof) = (
        public_key_outside_the_group(),
        signature_outside_the_group(),
    );
    let decode = |slot: &[Vec<u8>]| {
        with_body(Level::Top, &[(4, array(&[pool_registration(slot)]))]).map(|tx| {
            match &tx.body.certificates[..] {
                [Certificate::PoolRegistration(pool)] => pool.clone(),
                other => panic!("{other:?}"),
            }
        })
    };
    let without = decode(&[]).unwrap();
    assert_eq!(without.bls_key, None);
    assert_eq!((without.pledge.0, without.cost.0), (5, 6));
    let null = decode(&[vec![0xf6]]).unwrap();
    assert_eq!(null, without);
    assert_eq!(
        encode_dijkstra_certificate(&Certificate::PoolRegistration(null)),
        pool_registration(&[]),
        "null is never written"
    );
    // The points are on the curve and outside the group: the decoder does not look at that.
    for indefinite in [false, true] {
        let pool = decode(&[list(&[bytes(&key), bytes(&proof)], indefinite)]).unwrap();
        assert_eq!(
            pool.bls_key,
            Some(PoolBlsKey {
                public_key: key.clone(),
                possession_proof: proof.clone()
            })
        );
        assert_eq!(
            encode_dijkstra_certificate(&Certificate::PoolRegistration(pool)),
            pool_registration(&[array(&[bytes(&key), bytes(&proof)])])
        );
    }

    let changed = |point: &[u8], change: &dyn Fn(&mut Vec<u8>)| {
        let mut point = point.to_vec();
        change(&mut point);
        point
    };
    let infinity = |len: usize| {
        let mut point = vec![0; len];
        point[0] = 0x40;
        point
    };
    let bad = |point: &[u8]| {
        vec![
            ("empty", vec![]),
            ("short", point[1..].to_vec()),
            ("long", changed(point, &|p| p.push(0))),
            ("marked as compressed", changed(point, &|p| p[0] |= 0x80)),
            (
                "off the curve",
                changed(point, &|p| *p.last_mut().unwrap() ^= 1),
            ),
            ("infinity", infinity(point.len())),
            ("zero", vec![0; point.len()]),
        ]
    };
    for (what, key) in bad(&key) {
        let slot = array(&[bytes(&key), bytes(&proof)]);
        assert!(decode(&[slot]).is_err(), "public key: {what}");
    }
    for (what, proof) in bad(&proof) {
        let slot = array(&[bytes(&key), bytes(&proof)]);
        assert!(decode(&[slot]).is_err(), "proof: {what}");
    }
    let compressed = PublicKey::deserialize(&key).unwrap().compress().to_vec();
    for slot in [
        array(&[]),
        array(&[bytes(&key)]),
        array(&[bytes(&key), bytes(&proof), bytes(&proof)]),
        array(&[bytes(&proof), bytes(&key)]),
        array(&[bytes(&compressed), bytes(&proof)]),
        [bytes(&key), bytes(&proof)].concat(),
        vec![0xf7],
    ] {
        assert!(
            decode(std::slice::from_ref(&slot)).is_err(),
            "{}",
            hex::encode(slot)
        );
    }
    // The count of the fields has to be the right one: eleven here and ten without the slot.
    for (slot, count) in [(vec![], 0x8b), (vec![vec![0xf6]], 0x8a)] {
        let mut wrong = pool_registration(&slot);
        wrong[0] = count;
        assert!(with_body(Level::Top, &[(4, array(&[wrong]))]).is_err());
    }
}

/// Before version 12 the certificate has no such field.
#[test]
fn conway_has_no_bls_key() {
    let slot = array(&[
        bytes(&public_key_outside_the_group()),
        bytes(&signature_outside_the_group()),
    ]);
    let with = |slot: &[Vec<u8>]| {
        let body = body(Level::Top, &[(4, array(&[pool_registration(slot)]))]);
        decode_transaction(CONWAY, &array(&[body, vec![0xa0], vec![0xf5], vec![0xf6]]))
    };
    with(&[]).unwrap();
    assert!(with(&[slot]).is_err());
    assert!(with(&[vec![0xf6]]).is_err());
}

// ── witness set and auxiliary data ──────────────────────────────────────────────────────────

/// `goldenEmptyFields`, `goldenDuplicate...Disallowed` and `goldenListRedeemersDisallowed`
/// (`Golden.hs`).
#[test]
fn witnesses_are_not_empty_and_distinct() {
    let vkey = array(&[bytes(&[1; 32]), bytes(&[2; 64])]);
    let bootstrap = array(&[
        bytes(&[1; 32]),
        bytes(&[2; 64]),
        bytes(&[0; 32]),
        bytes(&[]),
    ]);
    let script = bytes(&[0x47, 1, 0, 0, 0x22, 0x22, 0, 0x11]);
    for (key, element) in [
        (0, vkey),
        (1, array(&[vec![1], vec![0x80]])),
        (2, bootstrap),
        (3, script.clone()),
        (4, vec![0]),
        (6, script.clone()),
        (7, script.clone()),
        (8, script),
    ] {
        for tag in [vec![], vec![0xd9, 0x01, 0x02]] {
            let with = |items: &[Vec<u8>]| {
                with_witnesses(map(&[(key, [tag.clone(), array(items)].concat())]))
            };
            with(std::slice::from_ref(&element)).unwrap_or_else(|e| panic!("key {key}: {e}"));
            assert!(with(&[]).is_err(), "key {key}: empty");
            assert!(
                with(&[element.clone(), element.clone()]).is_err(),
                "key {key}: twice"
            );
        }
    }
    assert!(with_witnesses(map(&[(9, array(&[bytes(&[1])]))])).is_err());

    let pointer = array(&[vec![0], vec![10]]);
    let value = array(&[vec![20], array(&[vec![0x18, 30], vec![0x18, 40]])]);
    let redeemers = |entries: usize| {
        let entry = [pointer.clone(), value.clone()].concat();
        map(&[(5, [head(5, entries), entry.repeat(entries)].concat())])
    };
    let tx = with_witnesses(redeemers(1)).unwrap();
    assert_eq!(tx.witness_set.redeemers.len(), 1);
    refused(with_witnesses(redeemers(0)), "non-empty");
    refused(with_witnesses(redeemers(2)), "repeated key");
    let as_list = array(&[array(&[
        vec![0],
        vec![10],
        vec![20],
        array(&[vec![1], vec![1]]),
    ])]);
    assert!(with_witnesses(map(&[(5, as_list)])).is_err());

    // In Conway the last of two redeemers for the same pointer holds, and there is no key 8.
    let conway = |witnesses| {
        let tx = array(&[body(Level::Top, &[]), witnesses, vec![0xf5], vec![0xf6]]);
        decode_transaction(CONWAY, &tx)
    };
    assert_eq!(conway(redeemers(2)).unwrap().witness_set.redeemers.len(), 1);
    assert!(conway(map(&[(8, array(&[bytes(&[1])]))])).is_err());
}

/// `Alonzo/TxAuxData.hs:217-261`, with `5` for PlutusV4.
#[test]
fn auxiliary_data_has_plutus_v4_scripts() {
    let aux = |key| {
        [
            vec![0xd9, 0x01, 0x03],
            map(&[(key, array(&[bytes(&[1, 2])]))]),
        ]
        .concat()
    };
    let tx = with_aux(aux(5)).unwrap();
    assert_eq!(tx.auxiliary_data.unwrap().plutus_v4_scripts, [vec![1, 2]]);
    assert!(with_aux(aux(6)).is_err());
    let conway = array(&[body(Level::Top, &[]), vec![0xa0], vec![0xf5], aux(5)]);
    assert!(decode_transaction(CONWAY, &conway).is_err());
}

/// Whatever is done to the golden transaction, the decoder gives an error or a transaction.
#[test]
fn a_damaged_transaction_is_an_error_or_another_transaction() {
    let golden = golden_tx();
    let mut decoded = 0;
    for at in 0..golden.len() {
        if at % 7 == 0 {
            let mut damaged = golden.clone();
            damaged[at] ^= [0x01, 0x20, 0xff][at % 3];
            decoded += usize::from(decode(&damaged).is_ok());
        }
        if at % 64 == 0 {
            assert!(decode(&golden[..at]).is_err(), "{at} bytes of it");
        }
    }
    assert!(decoded > 0, "most bytes are content that may change");
}
