//! Every REAL on-chain Byron address still decodes under the strict Shelley-onwards address
//! decoder, `Address::from_bytes`.
//!
//! That decoder sends header `0x82` to `decodeBootstrapAddress` (cardano-ledger `95b369053fd3`,
//! `Cardano/Ledger/Address.hs` L655-663 and L700-703): the whole buffer is a CRC-protected
//! `[tag24 payload, crc32]`, and a failure fails the transaction decode. A real address it
//! refused would be a false reject of a live block, so this walks every real address in the
//! repository's real-chain data and requires the strict decoder to accept it:
//!
//! * the output addresses of the real mainnet Byron blocks that carry transactions
//!   (`mainnet_tx_blocks.txt`, 143 transactions from epochs 1-200), the eight pallas blocks
//!   (mainnet, the old Byron testnet with magic 1097911063, and a preprod block), and
//! * the addresses of the outputs those transactions spend (`mainnet_tx_utxos.json`, taken from
//!   a public indexer), which carry Icarus (`{}`) and Daedalus (`{1: HD payload}`) attributes.
//!
//! The outputs of those Byron blocks are decoded by the Byron-era decoder and re-presented to
//! `Address::from_bytes` in the form a Shelley-or-later output would carry them: the same bytes
//! a later era's UTxO holds for the output.

use dugite_primitives::address::Address;
use dugite_serialization::{decode_block_with_byron_epoch_length, decode_transaction_output};

fn fixture(rel: &str) -> String {
    let path = format!(
        "{}/tests/fixtures/byron_blocks/{rel}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// What a wire address says about its attributes: (has an HD-payload key 1, has a network
/// magic key 2), read from the inner payload's attribute map.
fn attribute_keys(wire: &[u8]) -> (bool, bool) {
    let mut d = minicbor::Decoder::new(wire);
    d.array().unwrap();
    d.tag().unwrap();
    let inner = d.bytes().unwrap();
    let mut d = minicbor::Decoder::new(inner);
    d.array().unwrap();
    d.bytes().unwrap();
    let n = d.map().unwrap().unwrap();
    let (mut hd, mut magic) = (false, false);
    for _ in 0..n {
        match d.u8().unwrap() {
            1 => hd = true,
            2 => magic = true,
            _ => {}
        }
        d.bytes().unwrap();
    }
    (hd, magic)
}

#[derive(Default, Debug)]
struct Seen {
    total: usize,
    hd_payload: usize,
    network_magic: usize,
}

fn check(label: &str, wire: &[u8], seen: &mut Seen) {
    let decoded = Address::from_bytes(wire)
        .unwrap_or_else(|e| panic!("{label}: a real Byron address is refused: {e}"));
    match &decoded {
        Address::Byron(b) => assert_eq!(b.payload, wire, "{label}: kept verbatim"),
        other => panic!("{label}: expected Byron, got {other:?}"),
    }
    assert_eq!(decoded.to_bytes(), wire, "{label}: round trip");
    let (hd, magic) = attribute_keys(wire);
    seen.total += 1;
    seen.hd_payload += usize::from(hd);
    seen.network_magic += usize::from(magic);
}

#[test]
fn every_address_a_real_byron_output_pays_decodes_under_the_strict_decoder() {
    let mut blocks: Vec<(String, Vec<u8>)> = Vec::new();
    for l in fixture("mainnet_tx_blocks.txt").lines() {
        if let Some((hash, hex_block)) = l.split_once(' ') {
            blocks.push((
                format!("mainnet {hash}"),
                hex::decode(hex_block.trim()).unwrap(),
            ));
        }
    }
    for i in 1..=8 {
        blocks.push((
            format!("pallas_byron{i}"),
            hex::decode(fixture(&format!("pallas_byron{i}.hex")).trim()).unwrap(),
        ));
    }
    let mut seen = Seen::default();
    let mut txs = 0;
    for (label, raw) in &blocks {
        let block = decode_block_with_byron_epoch_length(raw, 21_600)
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        for (t, tx) in block.transactions.iter().enumerate() {
            txs += 1;
            for (o, out) in tx.body.outputs.iter().enumerate() {
                check(
                    &format!("{label} tx {t} out {o}"),
                    &out.address.to_bytes(),
                    &mut seen,
                );
            }
        }
    }
    eprintln!("{} blocks, {txs} transactions, {seen:?}", blocks.len());
    assert!(
        txs >= 143,
        "the real blocks carry their transactions: {txs}"
    );
    assert!(seen.total >= 143, "{seen:?}");
    assert!(
        seen.hd_payload > 0,
        "no Daedalus (HD payload) address seen: {seen:?}"
    );
    assert!(
        seen.network_magic > 0,
        "no network-magic address seen (the old testnet block): {seen:?}"
    );
}

#[test]
fn every_address_a_real_byron_utxo_is_locked_at_decodes_under_the_strict_decoder() {
    let json = fixture("mainnet_tx_utxos.json");
    let mut seen = Seen::default();
    for l in json.lines() {
        let Some(rest) = l.trim().strip_prefix("\"address\": \"") else {
            continue;
        };
        let hex_addr = rest.trim_end_matches(',').trim_end_matches('"');
        check(
            &format!("utxo {hex_addr}"),
            &hex::decode(hex_addr).unwrap(),
            &mut seen,
        );
    }
    eprintln!("{seen:?}");
    assert!(seen.total > 100, "{seen:?}");
    assert!(
        seen.hd_payload > 0,
        "no Daedalus address among the UTxOs: {seen:?}"
    );
}

/// The same bytes inside a Shelley-onwards `TxOut`, through the production output decoder, in
/// every era whose outputs can hold a Byron address (the repository's real Byron addresses
/// under an Alonzo, Babbage and Conway output).
#[test]
fn a_real_byron_address_decodes_inside_every_later_era_output() {
    let json = fixture("mainnet_tx_utxos.json");
    let mut checked = 0;
    for l in json.lines() {
        let Some(rest) = l.trim().strip_prefix("\"address\": \"") else {
            continue;
        };
        let addr = hex::decode(rest.trim_end_matches(',').trim_end_matches('"')).unwrap();
        // legacy output `[address, coin]`
        let mut out = vec![0x82, 0x59, (addr.len() >> 8) as u8, addr.len() as u8];
        out.extend_from_slice(&addr);
        out.extend_from_slice(&[0x1a, 0x00, 0x0f, 0x42, 0x40]);
        for era in [2u16, 3, 4, 5, 6, 7] {
            let o =
                decode_transaction_output(era, &out).unwrap_or_else(|e| panic!("era {era}: {e}"));
            assert_eq!(o.address.to_bytes(), addr, "era {era}");
        }
        checked += 1;
        if checked == 200 {
            break;
        }
    }
    assert!(checked > 100);
}
