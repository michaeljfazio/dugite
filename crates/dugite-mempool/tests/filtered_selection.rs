//! The forge-time selection with a per-candidate verdict (`get_txs_for_block_filtered`).

use dugite_mempool::{Mempool, MempoolConfig};
use dugite_primitives::hash::Hash32;
use dugite_primitives::transaction::{Transaction, TransactionInput};

/// A tx keyed by `[tag; 32]`, spending the (unique) output `[tag; 32]#0`.
fn tx(tag: u8) -> Transaction {
    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([tag; 32]));
    tx.body.inputs = vec![TransactionInput {
        transaction_id: Hash32::from_bytes([tag; 32]),
        index: 0,
    }];
    tx
}

/// A candidate the filter refuses is skipped: it spends no budget, later candidates are still
/// taken, and it stays in the pool.
#[test]
fn filtered_selection_skips_refused_txs_without_removing_them() {
    let mempool = Mempool::new(MempoolConfig::default());
    let hashes: Vec<_> = (1u8..=3)
        .map(|t| {
            let tx = tx(t);
            let h = tx.hash;
            mempool.add_tx(h, tx, 100).unwrap();
            h
        })
        .collect();
    let refused = hashes[0];
    // Budget for exactly two txs: the refused one must not eat into it.
    let two = 2 * dugite_mempool::capacity::tx_in_block_size(&tx(1), 100) as usize;
    let got = mempool.get_txs_for_block_filtered(
        10,
        two,
        u64::MAX,
        u64::MAX,
        u64::MAX,
        &|| false,
        |tx| (tx.hash != refused).then_some(0),
    );
    let got: Vec<_> = got.iter().map(|t| t.hash).collect();
    assert_eq!(got, vec![hashes[1], hashes[2]]);
    assert!(mempool.contains(&refused), "the pool is not modified");
    assert_eq!(mempool.len(), 3);
}

/// The unfiltered forge selection still drops a tx whose TTL has expired AT the forge slot
/// (`ttl == slot` is outside the half-open interval) and keeps the rest.
#[test]
fn the_ttl_guard_of_the_unfiltered_selection_is_unchanged() {
    let mempool = Mempool::new(MempoolConfig::default());
    let mut expired = tx(1);
    expired.body.ttl = Some(dugite_primitives::time::SlotNo(50));
    let live = tx(2);
    let (eh, lh) = (expired.hash, live.hash);
    mempool.add_tx(eh, expired, 100).unwrap();
    mempool.add_tx(lh, live, 100).unwrap();
    let got = mempool.get_txs_for_block_with_ex_units_at(
        10,
        1_000,
        u64::MAX,
        u64::MAX,
        Some(dugite_primitives::time::SlotNo(50)),
    );
    assert_eq!(got.iter().map(|t| t.hash).collect::<Vec<_>>(), vec![lh]);
}

/// The reference-script budget ends the selection at the first tx that does not fit (a strict
/// prefix: a later, smaller one is not taken), and a total equal to the budget fits.
#[test]
fn the_reference_script_budget_ends_the_selection() {
    let mempool = Mempool::new(MempoolConfig::default());
    let hashes: Vec<_> = (1u8..=4)
        .map(|t| {
            let tx = tx(t);
            let h = tx.hash;
            mempool.add_tx(h, tx, 100).unwrap();
            h
        })
        .collect();
    let charge = |tx: &std::sync::Arc<Transaction>| {
        Some([60u64, 40, 50, 0][tx.hash.as_bytes()[0] as usize - 1])
    };
    let select = |max| -> Vec<_> {
        mempool
            .get_txs_for_block_filtered(10, 1_000, u64::MAX, u64::MAX, max, &|| false, charge)
            .iter()
            .map(|t| t.hash)
            .collect()
    };
    assert_eq!(select(100), hashes[..2]);
    assert_eq!(select(99), hashes[..1]);
    assert_eq!(select(150), hashes);
}
