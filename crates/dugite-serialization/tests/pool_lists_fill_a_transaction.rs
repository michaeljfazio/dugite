//! A pool registration has no limit on its owners and relays but the size of the transaction:
//! Haskell reads both with the plain set and sequence decoders (cardano-ledger 8af7a3a915,
//! `Shelley/State/StakePool.hs`, `StakePoolParams`). A registration refused here would be a
//! block refused, so the largest that fits is read in both forms of a list.

use dugite_primitives::transaction::{Certificate, Relay};
use dugite_serialization::decode_transaction;

const BABBAGE: u16 = 5;
const CONWAY: u16 = 6;
const MAX_TX_SIZE: usize = 16_384;

/// `MultiHostName ""`, the smallest relay.
const RELAY: [u8; 3] = [0x82, 0x02, 0x60];

fn owner(i: usize) -> Vec<u8> {
    let mut bytes = vec![0x58, 0x1c];
    bytes.extend([0xa5; 26]);
    bytes.extend((i as u16).to_be_bytes());
    bytes
}

fn list(indefinite: bool, count: usize, items: &[u8]) -> Vec<u8> {
    if indefinite {
        [&[0x9f][..], items, &[0xff]].concat()
    } else {
        [&[0x99][..], &(count as u16).to_be_bytes(), items].concat()
    }
}

/// A transaction that registers a pool with these lists.
fn registration(owners: &[u8], relays: &[u8]) -> Vec<u8> {
    let certificate = [
        &[0x8a, 0x03, 0x58, 0x1c][..],
        &[2; 28],
        &[0x58, 0x20],
        &[3; 32],
        &[0x00, 0x00, 0xd8, 0x1e, 0x82, 0x01, 0x02, 0x58, 0x1d, 0xe0],
        &[4; 28],
        owners,
        relays,
        &[0xf6],
    ]
    .concat();
    [
        &[0x84, 0xa4, 0x00, 0x81, 0x82, 0x58, 0x20][..],
        &[1; 32],
        &[0x00, 0x01, 0x80, 0x02, 0x00, 0x04, 0x81],
        &certificate,
        &[0xa0, 0xf5, 0xf6],
    ]
    .concat()
}

/// The numbers of owners and relays read.
fn read(era: u16, tx: &[u8]) -> (usize, usize) {
    let tx = decode_transaction(era, tx).expect("decodes");
    match &tx.body.certificates[..] {
        [Certificate::PoolRegistration(pool)] => {
            assert!(pool
                .relays
                .iter()
                .all(|r| matches!(r, Relay::MultiHostName { dns_name } if dns_name.is_empty())));
            (pool.pool_owners.len(), pool.relays.len())
        }
        other => panic!("one pool registration, got {other:?}"),
    }
}

#[test]
fn a_registration_as_large_as_a_transaction_is_read() {
    let empty = registration(&[0x80], &[0x80]).len();
    let room = MAX_TX_SIZE - empty - 2;
    let relays = room / RELAY.len();
    let owners = room / owner(0).len();
    assert!(relays > 5_000 && owners > 500, "{relays}, {owners}");
    for era in [BABBAGE, CONWAY] {
        for indefinite in [false, true] {
            let all = list(indefinite, relays, &RELAY.repeat(relays));
            let tx = registration(&[0x80], &all);
            assert!((MAX_TX_SIZE - 3..=MAX_TX_SIZE).contains(&tx.len()));
            assert_eq!(read(era, &tx), (0, relays), "era {era}, {indefinite}");

            let all: Vec<u8> = (0..owners).flat_map(owner).collect();
            let tx = registration(&list(indefinite, owners, &all), &[0x80]);
            assert!(tx.len() <= MAX_TX_SIZE);
            assert_eq!(read(era, &tx), (owners, 0), "era {era}, {indefinite}");
        }
    }
}
