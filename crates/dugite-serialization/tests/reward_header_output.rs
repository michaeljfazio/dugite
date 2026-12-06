//! A reward-account header (`0xE_` / `0xF_`) as a transaction OUTPUT address.
//!
//! cardano-ledger `95b369053fd32422695a81fb7d5289d6dd35eee2`, `Cardano/Ledger/Address.hs`
//! `decodeAddrStateLenientT` (L655-675): a non-Byron header must satisfy
//! `header .&. headerNonShelleyBits == 0` (`headerNonShelleyBits = 0b10000010 .|. 0b00001100 =
//! 0x8E`, L555), otherwise "Invalid header. Unused bits are not suppose to be set". The check
//! sits OUTSIDE `unless isLenient`, so the pre-Babbage lenient decoder
//! (`fromCborBackwardsBothAddr`) and the rigorous one refuse it alike, in every era. Reward
//! accounts are read by `decodeAccountAddressT` (L938-955) instead, which needs exactly the
//! `0xE_`/`0xF_` header.
//!
//! Through the production decoders: a standalone transaction (tx submission) and whole blocks.

use dugite_serialization::{decode_block, decode_block_minimal, decode_transaction};

fn load_vector(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/test_vectors/{}.hex",
        env!("CARGO_MANIFEST_DIR"),
        name
    );
    hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap()
}

fn bstr(b: &[u8]) -> Vec<u8> {
    let mut v = vec![0x58, b.len() as u8];
    v.extend_from_slice(b);
    v
}

/// `[address, 1000000]`
fn legacy_output(addr: &[u8]) -> Vec<u8> {
    let mut o = vec![0x82];
    o.extend(bstr(addr));
    o.extend([0x1a, 0x00, 0x0f, 0x42, 0x40]);
    o
}

/// `{0: address, 1: 1000000}`
fn map_output(addr: &[u8]) -> Vec<u8> {
    let mut o = vec![0xa2, 0x00];
    o.extend(bstr(addr));
    o.extend([0x01, 0x1a, 0x00, 0x0f, 0x42, 0x40]);
    o
}

/// `{0: [], 1: [output], 2: 0, 3: 0}`
fn body(output: &[u8]) -> Vec<u8> {
    let mut b = vec![0xa4, 0x00, 0x80, 0x01, 0x81];
    b.extend_from_slice(output);
    b.extend([0x02, 0x00, 0x03, 0x00]);
    b
}

/// A standalone transaction at HFC era id `era_id` (1 Shelley .. 7 Dijkstra).
fn standalone(era_id: u16, body: &[u8]) -> Vec<u8> {
    let (head, tail): (u8, &[u8]) = match era_id {
        1..=3 => (0x83, &[0xa0, 0xf6]),
        4..=6 => (0x84, &[0xa0, 0xf5, 0xf6]),
        7 => (0x83, &[0xa0, 0xf6]),
        _ => unreachable!(),
    };
    let mut t = vec![head];
    t.extend_from_slice(body);
    t.extend_from_slice(tail);
    t
}

/// A one-transaction block of the era `vector` holds, with the vector's own header.
fn block(vector: &str, body: &[u8]) -> Vec<u8> {
    let full = load_vector(vector);
    let mut d = minicbor::Decoder::new(&full);
    d.array().unwrap();
    let era = d.u64().unwrap();
    let n = d.array().unwrap().unwrap();
    let hs = d.position();
    d.skip().unwrap();
    let mut blk = vec![0x82, era as u8, 0x80 + n as u8];
    blk.extend_from_slice(&full[hs..d.position()]);
    blk.push(0x81);
    blk.extend_from_slice(body);
    blk.extend([0x81, 0xa0, 0xa0]);
    if n == 5 {
        blk.push(0x80);
    }
    blk
}

/// (transaction era id, block vector)
const ERAS: &[(u16, &str)] = &[
    (1, "shelley"),
    (3, "mary"),
    (4, "alonzo"),
    (5, "babbage"),
    (6, "conway"),
];

fn reward_headers() -> Vec<(&'static str, Vec<u8>)> {
    [
        ("testnet key", 0xe0u8),
        ("mainnet key", 0xe1),
        ("testnet script", 0xf0),
        ("mainnet script", 0xf1),
    ]
    .into_iter()
    .map(|(l, h)| {
        let mut a = vec![h];
        a.extend([0xcc; 28]);
        (l, a)
    })
    .collect()
}

#[test]
fn a_reward_header_is_not_an_output_address_in_any_era() {
    for (label, addr) in reward_headers() {
        // with junk after it too: the lenient (pre-Babbage) decoder refuses the header as well
        let mut junk = addr.clone();
        junk.push(0xff);
        for a in [&addr, &junk] {
            for (form, out) in [("legacy", legacy_output(a)), ("map", map_output(a))] {
                let b = body(&out);
                for &(era_id, vector) in ERAS {
                    if form == "map" && era_id < 5 {
                        continue;
                    }
                    let what = format!("{label} {form} era {era_id} len {}", a.len());
                    assert!(
                        decode_transaction(era_id, &standalone(era_id, &b)).is_err(),
                        "{what}: tx submission"
                    );
                    let blk = block(vector, &b);
                    assert!(decode_block(&blk).is_err(), "{what}: decode_block");
                    assert!(decode_block_minimal(&blk).is_err(), "{what}: minimal");
                }
            }
        }
    }
}

#[test]
fn the_error_names_the_header_and_collateral_return_refuses_it() {
    let (_, addr) = reward_headers().remove(1);
    let err = decode_transaction(6, &standalone(6, &body(&legacy_output(&addr))))
        .unwrap_err()
        .to_string();
    assert!(err.contains("is not an output address"), "{err}");
    // {0: [], 1: [], 2: 0, 16: collateral return}
    let mut b = vec![0xa4, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0x10];
    b.extend(map_output(&addr));
    for era_id in [5u16, 6] {
        assert!(decode_transaction(era_id, &standalone(era_id, &b)).is_err());
    }
}

/// The neighbours of the refused headers still decode: enterprise `0x6_`, and the reward
/// account stays valid where a reward account belongs (a withdrawal key, a pool reward account).
#[test]
fn shelley_output_headers_and_reward_accounts_elsewhere_still_decode() {
    let mut ent = vec![0x61];
    ent.extend([0xaa; 28]);
    let b = body(&legacy_output(&ent));
    for &(era_id, vector) in ERAS {
        decode_transaction(era_id, &standalone(era_id, &b)).unwrap();
        decode_block(&block(vector, &b)).unwrap();
    }
    // withdrawals {reward account: 0} in key 5
    let (_, ra) = reward_headers().remove(1);
    let mut w = vec![0xa4, 0x00, 0x80, 0x01, 0x80, 0x02, 0x00, 0x05, 0xa1];
    w.extend(bstr(&ra));
    w.push(0x00);
    for era_id in [4u16, 5, 6] {
        decode_transaction(era_id, &standalone(era_id, &w)).unwrap();
    }
}
