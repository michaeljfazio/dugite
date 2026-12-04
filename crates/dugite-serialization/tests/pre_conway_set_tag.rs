//! The set tag (CBOR tag 258) is a Conway-and-later encoding: a decode below decoder version 9
//! refuses it.
//!
//! Haskell (cardano-ledger `95b369053fd3`, `cardano-ledger-binary`
//! `Cardano/Ledger/Binary/Decoding/Decoder.hs`):
//!
//! ```text
//! -- | `Decoder` for `Set.Set`. Versions variance:                                  (L931)
//! -- * [>= 9] - ... Set tag 258 is permitted, but not enforced.
//! -- * [>= 2, < 9] - ... Duplicates are silently ignored, set tag 258 is not permitted.
//! decodeSet valueDecoder =                                                         (L943)
//!   ifDecoderVersionAtLeast (natVersion @2)
//!     ( ifDecoderVersionAtLeast (natVersion @9)
//!         (decodeSetEnforceNoDuplicates valueDecoder)             -- allowTag setTag (L1074)
//!         (Set.fromList <$> decodeCollection decodeListLenOrIndef valueDecoder) )
//!     (decodeSetSkel Set.fromDistinctDescList valueDecoder)
//! ```
//!
//! and `Annotated.hs` `decodeAnnSet` (L236-246) does `whenDecoderVersionAtLeast (natVersion @9) $
//! allowTag setTag` before a `decodeList`. Every `allowTag setTag` in the Alonzo witness-set
//! decoder (`Alonzo/TxWits.hs` L351, L634, L712, L764) sits under an `ifDecoderVersionAtLeast
//! (natVersion @9)`. The era's decoder version is `eraProtVerLow`: Shelley 2, Allegra 3, Mary 4,
//! Alonzo 5, Babbage 7, Conway 9.
//!
//! The Alonzo block body's `invalid_transactions` is `[Int]` (`BlockBody/Internal.hs` L232, a
//! `decCBOR` of a list, i.e. `decodeList`): a tag there is refused at EVERY version.
//!
//! Every case is driven through `decode_block`, the production block entry point, with the
//! header of a real fixture block and a hand-built body. Each tagged form has an untagged twin
//! that must decode, so a refusal cannot be about anything but the tag.

use dugite_serialization::{decode_block, decode_block_minimal};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum E {
    Shelley,
    Allegra,
    Mary,
    Alonzo,
    Babbage,
    Conway,
}

const ALL: [E; 6] = [
    E::Shelley,
    E::Allegra,
    E::Mary,
    E::Alonzo,
    E::Babbage,
    E::Conway,
];

impl E {
    fn fixture(self) -> &'static str {
        match self {
            E::Shelley => "shelley",
            // The repository has no real Allegra block; the Mary one re-tagged is the
            // convention of the other decoder tests.
            E::Allegra | E::Mary => "mary",
            E::Alonzo => "alonzo",
            E::Babbage => "babbage",
            E::Conway => "conway",
        }
    }
    fn era_index(self) -> u8 {
        match self {
            E::Shelley => 2,
            E::Allegra => 3,
            E::Mary => 4,
            E::Alonzo => 5,
            E::Babbage => 6,
            E::Conway => 7,
        }
    }
    fn alonzo_on(self) -> bool {
        matches!(self, E::Alonzo | E::Babbage | E::Conway)
    }
}

fn header_of(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/test_vectors/{name}.hex",
        env!("CARGO_MANIFEST_DIR")
    );
    let full = hex::decode(std::fs::read_to_string(&path).unwrap().trim()).unwrap();
    let mut d = minicbor::Decoder::new(&full);
    assert_eq!(d.array().unwrap(), Some(2));
    d.u64().unwrap();
    assert!(d.array().unwrap().is_some());
    let start = d.position();
    d.skip().unwrap();
    full[start..d.position()].to_vec()
}

fn bytes(b: &[u8]) -> Vec<u8> {
    let mut v = vec![0x58, b.len() as u8];
    v.extend_from_slice(b);
    v
}

/// `[* a]`, optionally behind the set tag `d9 0102`.
fn set(tagged: bool, items: &[Vec<u8>]) -> Vec<u8> {
    let mut v = Vec::new();
    if tagged {
        v.extend([0xd9, 0x01, 0x02]);
    }
    v.push(0x80 | items.len() as u8);
    for i in items {
        v.extend_from_slice(i);
    }
    v
}

fn input(n: u8) -> Vec<u8> {
    let mut v = vec![0x82];
    v.extend(bytes(&[n; 32]));
    v.push(0x00);
    v
}

fn keyhash(n: u8) -> Vec<u8> {
    bytes(&[n; 28])
}

fn vkey_witness() -> Vec<u8> {
    let mut v = vec![0x82];
    v.extend(bytes(&[0x41; 32]));
    v.extend(bytes(&[0x42; 64]));
    v
}

fn bootstrap_witness() -> Vec<u8> {
    let mut v = vec![0x84];
    v.extend(bytes(&[0x41; 32]));
    v.extend(bytes(&[0x42; 64]));
    v.extend(bytes(&[0x43; 32]));
    v.extend(bytes(&[0x44]));
    v
}

/// `[0, addr_keyhash]`: a `RequireSignature` native script.
fn native_script() -> Vec<u8> {
    let mut v = vec![0x82, 0x00];
    v.extend(keyhash(0x51));
    v
}

/// A pool registration certificate whose owners are `owners`.
fn pool_registration(owners: Vec<u8>) -> Vec<u8> {
    let mut v = vec![0x8a, 0x03];
    v.extend(keyhash(0xA1)); // operator
    v.extend(bytes(&[0xB2; 32])); // vrf
    v.extend([0x1a, 0x00, 0x0f, 0x42, 0x40]); // pledge
    v.extend([0x1a, 0x12, 0xa0, 0x5f, 0x20]); // cost
    v.extend([0xd8, 0x1e, 0x82, 0x01, 0x18, 0x64]); // margin 1/100
    let mut acct = [0xC0u8; 29];
    acct[0] = 0xe1;
    v.extend(bytes(&acct)); // reward account
    v.extend(owners);
    v.push(0x80); // relays
    v.push(0xf6); // metadata
    v
}

/// What a case puts in a tx.
#[derive(Default, Clone)]
struct Fields {
    /// extra `(key, value)` entries of the body map
    body: Vec<(u8, Vec<u8>)>,
    /// `(key, value)` entries of the witness-set map
    witness: Vec<(u8, Vec<u8>)>,
    /// the block's `invalid_transactions` (Alonzo and later)
    invalid: Option<Vec<u8>>,
}

fn map(entries: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut v = vec![0xa0 | entries.len() as u8];
    for (k, val) in entries {
        v.push(*k);
        v.extend_from_slice(val);
    }
    v
}

fn block(era: E, f: &Fields) -> Vec<u8> {
    // inputs (0) are overridden by a `body` entry of key 0
    let mut body: Vec<(u8, Vec<u8>)> = Vec::new();
    if !f.body.iter().any(|(k, _)| *k == 0) {
        body.push((0, set(false, &[input(0xAA)])));
    }
    let mut out = vec![0x81, 0x82];
    let mut addr = [0x11u8; 29];
    addr[0] = 0x61;
    out.extend(bytes(&addr));
    out.extend([0x1a, 0x00, 0x2d, 0xc6, 0xc0]);
    body.push((1, out));
    body.push((2, vec![0x1a, 0x00, 0x02, 0x00, 0x00]));
    if !era.alonzo_on() {
        body.push((3, vec![0x1a, 0x05, 0xf5, 0xe1, 0x00])); // ttl
    }
    body.extend(f.body.iter().cloned());
    body.sort_by_key(|(k, _)| *k);

    let witness = map(&f.witness);

    let (mut inner, tail): (Vec<u8>, Vec<u8>) = if era.alonzo_on() {
        (vec![0x85], f.invalid.clone().unwrap_or(vec![0x80]))
    } else {
        (vec![0x84], vec![])
    };
    inner.extend(header_of(era.fixture()));
    inner.push(0x81);
    inner.extend(map(&body));
    inner.push(0x81);
    inner.extend(witness);
    inner.push(0xa0); // auxiliary data: {}
    inner.extend(tail);
    let mut full = vec![0x82, era.era_index()];
    full.extend(inner);
    full
}

fn decodes(era: E, f: &Fields) -> Result<(), String> {
    let cbor = block(era, f);
    let full = decode_block(&cbor).map_err(|e| e.to_string())?;
    assert_eq!(full.transactions.len(), 1, "{era:?}: one transaction");
    decode_block_minimal(&cbor).map_err(|e| format!("minimal: {e}"))?;
    Ok(())
}

/// For `make(era, tagged)`: the untagged twin decodes everywhere; the tagged form decodes
/// exactly where Haskell's decoder allows it (`tag_allowed`).
fn check(
    what: &str,
    eras: &[E],
    make: impl Fn(E, bool) -> Fields,
    tag_allowed: impl Fn(E) -> bool,
) {
    for &era in eras {
        decodes(era, &make(era, false))
            .unwrap_or_else(|e| panic!("{what} ({era:?}): the untagged twin must decode: {e}"));
        let tagged = decodes(era, &make(era, true));
        if tag_allowed(era) {
            tagged.unwrap_or_else(|e| panic!("{what} ({era:?}): a tagged set must decode: {e}"));
        } else {
            assert!(
                tagged.is_err(),
                "{what} ({era:?}): a tag-258 set below decoder version 9 is a decode failure"
            );
        }
    }
}

fn conway_only(e: E) -> bool {
    e == E::Conway
}

fn alonzo_on() -> Vec<E> {
    ALL.iter().copied().filter(|e| e.alonzo_on()).collect()
}

#[test]
fn tx_body_inputs_refuse_the_set_tag_below_conway() {
    check(
        "inputs",
        &ALL,
        |_, t| Fields {
            body: vec![(0, set(t, &[input(1), input(2)]))],
            ..Default::default()
        },
        conway_only,
    );
}

#[test]
fn collateral_and_required_signers_refuse_the_set_tag_below_conway() {
    check(
        "collateral",
        &alonzo_on(),
        |_, t| Fields {
            body: vec![(13, set(t, &[input(3)]))],
            ..Default::default()
        },
        conway_only,
    );
    check(
        "required signers",
        &alonzo_on(),
        |_, t| Fields {
            body: vec![(14, set(t, &[keyhash(0x61)]))],
            ..Default::default()
        },
        conway_only,
    );
}

#[test]
fn reference_inputs_refuse_the_set_tag_in_babbage() {
    check(
        "reference inputs",
        &[E::Babbage, E::Conway],
        |_, t| Fields {
            body: vec![(18, set(t, &[input(4)]))],
            ..Default::default()
        },
        conway_only,
    );
}

#[test]
fn pool_owners_refuse_the_set_tag_below_conway() {
    check(
        "pool owners",
        &ALL,
        |_, t| Fields {
            body: vec![(
                4,
                set(false, &[pool_registration(set(t, &[keyhash(0x71)]))]),
            )],
            ..Default::default()
        },
        conway_only,
    );
}

#[test]
fn a_certificate_sequence_refuses_the_set_tag_below_conway() {
    // `StrictSeq` below Conway (`decodeStrictSeq`: a list, never a tag); an `OSet` in Conway
    // (`decodeOSet`: `allowTag setTag`). A stake registration `[0, [0, h28]]`.
    let mut reg = vec![0x82, 0x00, 0x82, 0x00];
    reg.extend(keyhash(0x72));
    check(
        "certificates",
        &ALL,
        |_, t| Fields {
            body: vec![(4, set(t, &[reg.clone()]))],
            ..Default::default()
        },
        conway_only,
    );
}

#[test]
fn witness_sets_refuse_the_set_tag_below_conway() {
    check(
        "vkey witnesses",
        &ALL,
        |_, t| Fields {
            witness: vec![(0, set(t, &[vkey_witness()]))],
            ..Default::default()
        },
        conway_only,
    );
    check(
        "native scripts",
        &ALL,
        |_, t| Fields {
            witness: vec![(1, set(t, &[native_script()]))],
            ..Default::default()
        },
        conway_only,
    );
    check(
        "bootstrap witnesses",
        &ALL,
        |_, t| Fields {
            witness: vec![(2, set(t, &[bootstrap_witness()]))],
            ..Default::default()
        },
        conway_only,
    );
}

#[test]
fn alonzo_witness_sets_refuse_the_set_tag_below_conway() {
    check(
        "plutus v1 scripts",
        &alonzo_on(),
        |_, t| Fields {
            witness: vec![(3, set(t, &[bytes(&[0x4e, 0x01, 0x00, 0x00])]))],
            ..Default::default()
        },
        conway_only,
    );
    check(
        "plutus data",
        &alonzo_on(),
        |_, t| Fields {
            witness: vec![(4, set(t, &[vec![0x01]]))],
            ..Default::default()
        },
        conway_only,
    );
    check(
        "plutus v2 scripts",
        &[E::Babbage, E::Conway],
        |_, t| Fields {
            witness: vec![(6, set(t, &[bytes(&[0x4e, 0x01, 0x00, 0x00])]))],
            ..Default::default()
        },
        conway_only,
    );
}

#[test]
fn the_invalid_transactions_list_refuses_the_set_tag_in_every_era() {
    // `isValIdxs :: [Int]`, decoded with `decodeList`: no version admits a tag.
    check(
        "invalid transactions",
        &alonzo_on(),
        |_, t| Fields {
            invalid: Some(set(t, &[])),
            ..Default::default()
        },
        |_| false,
    );
}
