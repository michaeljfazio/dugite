//! A Byron-headed junk address in ANY address-bearing field of a Shelley-or-later
//! transaction is refused at decode, on the paths a block and a mempool submission
//! both start with: `decode_block` and `decode_transaction`.
//!
//! cardano-ledger rev 95b369053fd3, `libs/cardano-ledger-core/src/Cardano/Ledger/
//! Address.hs`: `decodeAddrStateLenientT` (L655-663) hands only header `0x82` to
//! `decodeBootstrapAddress` (L700-703), `decodeFull'` of the whole buffer through
//! `Cardano.Chain.Common.CBOR.decodeCrcProtected` (L125-140: array(2), tag 24, the
//! `Word32` CRC against `crc32` of the body, no trailing bytes). Every era's
//! `TxOut` address is an `Addr` decoded that way, and so is the collateral return
//! (a `TxOut`); a failure fails the whole transaction decode, so the transaction,
//! and any block carrying it, never reaches a ledger rule.
//!
//! The other address-bearing fields of a transaction are not bootstrap addresses
//! in Haskell: withdrawals and the pool reward account are `AccountAddress`
//! (`decodeAccountAddress`, header nibble `0xE`/`0xF` only), and a certificate or
//! required signer carries a key or script hash.
//!
//! `Address::from_bytes` is strict for every era (the Byron-address decoding that
//! already landed on main); these tests pin that on the Shelley+ paths the issue
//! names, with real chain blocks and with every era's output and collateral-return
//! encoding.

use dugite_primitives::address::Address;
use dugite_primitives::era::Era;
use dugite_serialization::{decode_block, decode_transaction};

/// Real mainnet `Ae2tdPwUPEZFRbyhz3cpfC2CumGzNkFBN2L42rcUc2yjQpEkxDbkPodpMAi`
/// (Icarus-style, attributes `{}`).
const MAINNET_ICARUS: &str =
    "82d818582183581cba970ad36654d8dd8f74274b733452ddeab9a62a397746be3c42ccdda0001a9026da5b";
/// Preprod `nonAvvmBalances` (network magic 1).
const PREPROD: &str =
    "82d818582483581c056d8907b4530dabec0ab77456a2b5c7e695150d7534380a8093091ea1024101001ae0af87de";
/// Preview `nonAvvmBalances` (network magic 2).
const PREVIEW: &str =
    "82d818582483581c171850d32f1635626a08a10b975cc5fd91956e543a0010750f9f3c09a1024102001a1d725a43";

fn cbor_bytes(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    match b.len() {
        n if n < 24 => out.push(0x40 | n as u8),
        n if n < 256 => out.extend_from_slice(&[0x58, n as u8]),
        _ => unreachable!(),
    }
    out.extend_from_slice(b);
    out
}

/// junk that starts with the Byron header and is not a bootstrap address
fn junk_variants() -> Vec<(&'static str, Vec<u8>)> {
    let mut flipped_crc = hex::decode(MAINNET_ICARUS).unwrap();
    *flipped_crc.last_mut().unwrap() ^= 1;
    let mut trailing = hex::decode(MAINNET_ICARUS).unwrap();
    trailing.push(0);
    vec![
        ("82 00 01", vec![0x82, 0x00, 0x01]),
        ("82 + 28 zero bytes", {
            let mut v = vec![0x82];
            v.extend([0u8; 28]);
            v
        }),
        ("flipped CRC", flipped_crc),
        ("trailing byte", trailing),
    ]
}

/// `[body, {}, true, null]` with the given body entries (already encoded). `ttl` selects the
/// pre-Alonzo shape: Shelley's required ttl, and the 3-element `ShelleyTx` envelope
/// `[body, {}, null]` (no `isValid`).
fn tx_with(body_entries: &[Vec<u8>], ttl: bool) -> Vec<u8> {
    let mut body = vec![0xa0 | (body_entries.len() as u8 + 2 + u8::from(ttl))];
    // 0: inputs
    body.extend_from_slice(&[0x00, 0x81, 0x82, 0x58, 0x20]);
    body.extend_from_slice(&[0x11; 32]);
    body.push(0x00);
    // 2: fee
    body.extend_from_slice(&[0x02, 0x1a, 0x00, 0x03, 0x0d, 0x40]);
    if ttl {
        body.extend_from_slice(&[0x03, 0x00]);
    }
    for e in body_entries {
        body.extend_from_slice(e);
    }
    let mut tx = vec![if ttl { 0x83 } else { 0x84 }];
    tx.extend(body);
    tx.push(0xa0);
    if !ttl {
        tx.push(0xf5);
    }
    tx.push(0xf6);
    tx
}

/// body entry 1: outputs `[[address, 1_000_000]]` (array form, every era)
fn outputs_array(address: &[u8]) -> Vec<u8> {
    let mut v = vec![0x01, 0x81, 0x82];
    v.extend(cbor_bytes(address));
    v.extend_from_slice(&[0x1a, 0x00, 0x0f, 0x42, 0x40]);
    v
}

/// body entry 1: outputs `[{0: address, 1: 1_000_000}]` (Babbage map form)
fn outputs_map(address: &[u8]) -> Vec<u8> {
    let mut v = vec![0x01, 0x81, 0xa2, 0x00];
    v.extend(cbor_bytes(address));
    v.extend_from_slice(&[0x01, 0x1a, 0x00, 0x0f, 0x42, 0x40]);
    v
}

/// body entry 16 (`0x10`): collateral return as a map output; entry 13 (`0x0d`):
/// collateral inputs. Keys as in `Babbage/TxBody.hs`.
fn collateral_return(address: &[u8]) -> Vec<Vec<u8>> {
    let mut collateral = vec![0x0d, 0x81, 0x82, 0x58, 0x20];
    collateral.extend_from_slice(&[0x22; 32]);
    collateral.push(0x00);
    let mut ret = vec![0x10, 0xa2, 0x00];
    ret.extend(cbor_bytes(address));
    ret.extend_from_slice(&[0x01, 0x1a, 0x00, 0x0f, 0x42, 0x40]);
    vec![collateral, ret]
}

const ALONZO_PLUS: [(&str, u16); 3] = [("alonzo", 4), ("babbage", 5), ("conway", 6)];
const BABBAGE_PLUS: [(&str, u16); 2] = [("babbage", 5), ("conway", 6)];

/// The Byron header on a real block's output address makes `decode_block` refuse
/// the whole block (the block-apply path never sees it); the unmodified block
/// decodes. Every Shelley+ era, real blocks.
#[test]
fn a_real_block_with_a_byron_headed_junk_output_address_is_refused() {
    let mut checked = Vec::new();
    for (name, era) in [
        ("shelley", Era::Shelley),
        ("mary", Era::Mary),
        ("alonzo", Era::Alonzo),
        ("babbage", Era::Babbage),
        ("conway", Era::Conway),
    ] {
        let path = format!(
            "{}/tests/test_vectors/{name}.hex",
            env!("CARGO_MANIFEST_DIR")
        );
        let raw = hex::decode(std::fs::read_to_string(&path).unwrap().trim()).unwrap();
        let block = decode_block(&raw).unwrap_or_else(|e| panic!("{name}: control decodes: {e}"));
        assert_eq!(block.era, era);
        // A Shelley-style output address (header byte 0x0_..0x7_, 29 or 57 bytes).
        let target = block
            .transactions
            .iter()
            .flat_map(|t| &t.body.outputs)
            .map(|o| o.address.to_bytes())
            .find(|a| !matches!(a.first().map(|b| b >> 4), Some(8) | None) && a.len() >= 29);
        let Some(target) = target else {
            // The vector has no Shelley-style output to corrupt (the alonzo and babbage
            // vectors pay none); those eras are covered at transaction level below.
            eprintln!("{name}: skipped, no Shelley-style output");
            continue;
        };
        checked.push(name);
        let at = raw
            .windows(target.len())
            .position(|w| w == target.as_slice())
            .unwrap_or_else(|| panic!("{name}: the address bytes are in the block"));
        let mut junk = raw.clone();
        junk[at] = 0x82;
        let err = decode_block(&junk)
            .expect_err(&format!("{name}: a Byron-headed junk output is refused"));
        let msg = err.to_string();
        assert!(
            msg.contains("address"),
            "{name}: refused for the address, not something else: {msg}"
        );
    }
    assert!(
        ["shelley", "mary", "conway"]
            .iter()
            .all(|n| checked.contains(n)),
        "checked {checked:?}"
    );
}

/// An output at junk Byron-headed bytes, in each era's output encoding.
#[test]
fn a_transaction_output_at_junk_byron_bytes_is_refused_in_every_era() {
    for (label, addr) in junk_variants() {
        for (name, era) in [("shelley", 1u16), ("mary", 3)] {
            let e = decode_transaction(era, &tx_with(&[outputs_array(&addr)], true))
                .expect_err(&format!("{name}/{label}"));
            assert!(e.to_string().contains("address"), "{name}/{label}: {e}");
        }
        for (name, era) in ALONZO_PLUS {
            let e = decode_transaction(era, &tx_with(&[outputs_array(&addr)], false))
                .expect_err(&format!("{name}/{label}/array"));
            assert!(e.to_string().contains("address"), "{name}/{label}: {e}");
        }
        for (name, era) in BABBAGE_PLUS {
            let e = decode_transaction(era, &tx_with(&[outputs_map(&addr)], false))
                .expect_err(&format!("{name}/{label}/map"));
            assert!(e.to_string().contains("address"), "{name}/{label}: {e}");
        }
    }
}

/// The collateral return is a `TxOut`: junk in it fails the transaction decode
/// too, and a real Byron address in it decodes.
#[test]
fn a_collateral_return_at_junk_byron_bytes_is_refused_from_babbage() {
    let ok_out = outputs_array(&hex::decode(MAINNET_ICARUS).unwrap());
    for (name, era) in BABBAGE_PLUS {
        for real in [MAINNET_ICARUS, PREPROD, PREVIEW] {
            let mut entries = vec![ok_out.clone()];
            entries.extend(collateral_return(&hex::decode(real).unwrap()));
            let tx = decode_transaction(era, &tx_with(&entries, false))
                .unwrap_or_else(|e| panic!("{name}: a real Byron collateral return decodes: {e}"));
            assert!(matches!(
                tx.body.collateral_return.as_ref().unwrap().address,
                Address::Byron(_)
            ));
        }
        for (label, addr) in junk_variants() {
            let mut entries = vec![ok_out.clone()];
            entries.extend(collateral_return(&addr));
            let e = decode_transaction(era, &tx_with(&entries, false))
                .expect_err(&format!("{name}/{label}: junk collateral return"));
            assert!(e.to_string().contains("address"), "{name}/{label}: {e}");
        }
    }
}
