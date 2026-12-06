//! A Byron address with a non-minimal outer array head (`98 02 ..`): accepted
//! in the Byron era, refused in every later era.
//!
//! cardano-ledger rev 95b369053fd3:
//!
//! * Byron era: `Cardano.Chain.Common.Address` `decCBOR` is
//!   `decodeCrcProtected` (`Chain/Common/CBOR.hs` L125-140), whose first step
//!   `enforceSize .. 2` is a plain `decodeListLen`: any head width decodes.
//! * Shelley onwards: `libs/cardano-ledger-core/src/Cardano/Ledger/Address.hs`
//!   `decodeAddrStateLenientT` (L655-663) sends only header `0x82` to
//!   `decodeBootstrapAddress`; `0x98` fails `headerNonShelleyBits`.
//! * What the Byron era stores: Byron's `Address` keeps no raw bytes, and its
//!   UTxO holds `serialize' byronProtVer addr` (`Chain/Common/Compact.hs`
//!   L56-58, `Chain/UTxO/Compact.hs` `toCompactTxOut`), so the output reaches
//!   the Shelley translation (`fromBoostrapCompactAddress`,
//!   `Shelley/API/ByronTranslation.hs` L60-64) in canonical `82 ..` form.

use dugite_primitives::address::Address;
use dugite_serialization::decode_transaction;

const MAINNET: &str =
    "82d818582183581cba970ad36654d8dd8f74274b733452ddeab9a62a397746be3c42ccdda0001a9026da5b";

const ERAS: [(&str, u16); 6] = [
    ("shelley", 1),
    ("allegra", 2),
    ("mary", 3),
    ("alonzo", 4),
    ("babbage", 5),
    ("conway", 6),
];

fn cbor_bytes(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    match b.len() {
        n if n < 24 => out.push(0x40 | n as u8),
        n if n < 256 => out.extend_from_slice(&[0x58, n as u8]),
        _ => unreachable!("test payloads are short"),
    }
    out.extend_from_slice(b);
    out
}

/// `MAINNET` with its outer `82` written as `98 02`.
fn wide_outer_head() -> Vec<u8> {
    let mut a = hex::decode(MAINNET).unwrap();
    a.splice(0..1, [0x98, 0x02]);
    a
}

/// A standalone Byron tx `tag(30, bstr([[input], [output paying address], {}], []))`.
fn byron_tx_paying(address: &[u8]) -> Vec<u8> {
    let mut input_inner = vec![0x82];
    input_inner.extend(cbor_bytes(&[0x11; 32]));
    input_inner.push(0x00);
    let mut tx = vec![0x83, 0x9f, 0x82, 0x00, 0xd8, 0x18];
    tx.extend(cbor_bytes(&input_inner));
    tx.extend_from_slice(&[0xff, 0x9f, 0x82]);
    tx.extend_from_slice(address);
    tx.extend_from_slice(&[0x1a, 0x00, 0x0f, 0x42, 0x40]);
    tx.extend_from_slice(&[0xff, 0xa0]);
    let mut payload = vec![0x82];
    payload.extend(tx);
    payload.push(0x80);
    let mut out = vec![0xd8, 0x1e];
    out.extend(cbor_bytes(&payload));
    out
}

/// A Shelley-family tx `[ {0: [[txid, 0]], 1: [[address, 1_000_000]], 2: fee, 3: 0}, {}, true, null ]`
/// (Shelley, Allegra and Mary, HFC era ids 1-3, are `ShelleyTx`: no `true`).
fn later_era_tx_paying(era: u16, address: &[u8]) -> Vec<u8> {
    let mut tx = vec![if era <= 3 { 0x83 } else { 0x84 }, 0xa4];
    tx.extend_from_slice(&[0x00, 0x81, 0x82, 0x58, 0x20]);
    tx.extend_from_slice(&[0x11; 32]);
    tx.push(0x00);
    tx.extend_from_slice(&[0x01, 0x81, 0x82]);
    tx.extend_from_slice(&cbor_bytes(address));
    tx.extend_from_slice(&[0x1a, 0x00, 0x0f, 0x42, 0x40]);
    tx.extend_from_slice(&[0x02, 0x1a, 0x00, 0x03, 0x0d, 0x40]);
    // 3: ttl (REQUIRED in a Shelley body, optional later, so one body serves every era;
    // without it the Shelley case would be refused for the missing field, not the address)
    tx.extend_from_slice(&[0x03, 0x00]);
    tx.push(0xa0);
    if era > 3 {
        tx.push(0xf5);
    }
    tx.push(0xf6);
    tx
}

#[test]
fn wide_outer_head_is_accepted_in_the_byron_era() {
    let tx = decode_transaction(0, &byron_tx_paying(&wide_outer_head()))
        .expect("the Byron era accepts 98 02");
    match &tx.body.outputs[0].address {
        Address::Byron(b) => assert_eq!(
            b.payload,
            hex::decode(MAINNET).unwrap(),
            "stored in the canonical form Byron's UTxO holds"
        ),
        other => panic!("expected Byron, got {other:?}"),
    }
}

#[test]
fn wide_outer_head_is_refused_in_every_later_era() {
    let wide = wide_outer_head();
    for (name, era) in ERAS {
        assert!(
            decode_transaction(era, &later_era_tx_paying(era, &wide)).is_err(),
            "{name}: an output at 98 02 .. must fail at decode"
        );
        // Control: the canonical form of the same address decodes.
        assert!(
            decode_transaction(
                era,
                &later_era_tx_paying(era, &hex::decode(MAINNET).unwrap())
            )
            .is_ok(),
            "{name}: the canonical form must decode"
        );
    }
}
