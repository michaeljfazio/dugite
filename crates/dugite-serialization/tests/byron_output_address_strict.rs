//! A transaction output at a malformed Byron address is rejected AT DECODE, in
//! every era.
//!
//! cardano-ledger rev 95b369053fd3, `libs/cardano-ledger-core/src/Cardano/
//! Ledger/Address.hs`: `decodeAddrStateLenientT` (L655-663) sends only header
//! `0x82` to `decodeBootstrapAddress` (L700-703), which `decodeFull'`s the whole
//! buffer through `decodeCrcProtected`; every other header with bit 7 set fails
//! `headerNonShelleyBits` (L555). An `Addr` is the type of every era's
//! `TxOut` address, so the bytes below can never be a Haskell output.
//!
//! Until now `Address::from_bytes` wrapped ANY bytes starting `0x82`/`0x83` as a
//! Byron address, so these transactions decoded, and an output at such an
//! address could later be spent with no witness at all.

use dugite_primitives::address::Address;
use dugite_serialization::decode_transaction;

/// HFC numbering used by `decode_transaction`.
const ERAS: [(&str, u16); 6] = [
    ("shelley", 1),
    ("allegra", 2),
    ("mary", 3),
    ("alonzo", 4),
    ("babbage", 5),
    ("conway", 6),
];

/// Real mainnet address `Ae2tdPwUPEZFRbyhz3cpfC2CumGzNkFBN2L42rcUc2yjQpEkxDbkPodpMAi`.
const MAINNET: &str =
    "82d818582183581cba970ad36654d8dd8f74274b733452ddeab9a62a397746be3c42ccdda0001a9026da5b";
/// Preprod `nonAvvmBalances` address (network magic 1).
const PREPROD: &str =
    "82d818582483581c056d8907b4530dabec0ab77456a2b5c7e695150d7534380a8093091ea1024101001ae0af87de";
/// Preview `nonAvvmBalances` address (network magic 2).
const PREVIEW: &str =
    "82d818582483581c171850d32f1635626a08a10b975cc5fd91956e543a0010750f9f3c09a1024102001a1d725a43";

fn cbor_bytes(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    match b.len() {
        n if n < 24 => out.push(0x40 | n as u8),
        n if n < 256 => out.extend_from_slice(&[0x58, n as u8]),
        _ => unreachable!("test addresses are short"),
    }
    out.extend_from_slice(b);
    out
}

/// A one-input, one-output transaction paying `address` (raw address bytes):
/// `[ {0: [[txid, 0]], 1: [[address, 1_000_000]], 2: 200_000, 3: 0}, {}, true, null ]`.
fn tx_paying(era: u16, address: &[u8]) -> Vec<u8> {
    // Shelley, Allegra and Mary (HFC era ids 1-3) are `ShelleyTx`: `[body, witnesses, aux]`.
    let mut tx = vec![if era <= 3 { 0x83 } else { 0x84 }, 0xa4];
    // 0: inputs
    tx.extend_from_slice(&[0x00, 0x81, 0x82, 0x58, 0x20]);
    tx.extend_from_slice(&[0x11; 32]);
    tx.push(0x00);
    // 1: outputs [[address, 1_000_000]]
    tx.extend_from_slice(&[0x01, 0x81, 0x82]);
    tx.extend_from_slice(&cbor_bytes(address));
    tx.extend_from_slice(&[0x1a, 0x00, 0x0f, 0x42, 0x40]);
    // 2: fee
    tx.extend_from_slice(&[0x02, 0x1a, 0x00, 0x03, 0x0d, 0x40]);
    // 3: ttl (REQUIRED in a Shelley body, optional later, so one body serves every era;
    // without it the Shelley case would be refused for the missing field, not the address)
    tx.extend_from_slice(&[0x03, 0x00]);
    // witness set, is_valid (Alonzo and later), aux data
    tx.push(0xa0);
    if era > 3 {
        tx.push(0xf5);
    }
    tx.push(0xf6);
    tx
}

#[test]
fn real_byron_addresses_decode_in_every_era() {
    for (name, era) in ERAS {
        for (net, hex_addr) in [
            ("mainnet", MAINNET),
            ("preprod", PREPROD),
            ("preview", PREVIEW),
        ] {
            let raw = hex::decode(hex_addr).unwrap();
            let tx = decode_transaction(era, &tx_paying(era, &raw))
                .unwrap_or_else(|e| panic!("{name}: real {net} Byron output must decode: {e}"));
            match &tx.body.outputs[0].address {
                Address::Byron(b) => assert_eq!(b.payload, raw, "{name}/{net}: kept verbatim"),
                other => panic!("{name}/{net}: expected Byron, got {other:?}"),
            }
        }
    }
}

#[test]
fn malformed_byron_output_is_rejected_at_decode_in_every_era() {
    let mut flipped_crc = hex::decode(MAINNET).unwrap();
    *flipped_crc.last_mut().unwrap() ^= 0x01;
    let mut trailing = hex::decode(MAINNET).unwrap();
    trailing.push(0x00);
    let mut as_0x83 = hex::decode(MAINNET).unwrap();
    as_0x83[0] = 0x83;

    let cases: [(&str, Vec<u8>); 6] = [
        ("82 00 01", vec![0x82, 0x00, 0x01]),
        ("83 00 01 02", vec![0x83, 0x00, 0x01, 0x02]),
        ("flipped CRC", flipped_crc),
        ("trailing byte", trailing),
        ("valid body under 0x83", as_0x83),
        ("0x80 nibble-8 header", {
            let mut v = vec![0x80];
            v.extend_from_slice(&[0u8; 56]);
            v
        }),
    ];
    for (name, era) in ERAS {
        for (label, addr) in &cases {
            let err = decode_transaction(era, &tx_paying(era, addr)).expect_err(&format!(
                "{name}: an output at {label} ({}) must fail at decode",
                hex::encode(addr)
            ));
            // Refused for the ADDRESS, not for a missing body field.
            let msg = err.to_string();
            assert!(
                msg.contains("output address") && !msg.contains("ttl"),
                "{name}: {label} was refused for a missing body field, not the address: {msg}"
            );
        }
    }
}
