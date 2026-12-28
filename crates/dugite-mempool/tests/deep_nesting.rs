//! A transaction whose metadata, Plutus data or native script nests thousands of levels
//! deep must be admitted to, held by, and removed from the mempool on a 2 MiB stack.
//!
//! Haskell has no depth limit on any of them (`decodeMetadatum`, `cardano-ledger-core`
//! `Metadata.hs:153`; plutus-core `decodeData`; the Allegra `Timelock` decoder,
//! `Allegra/Scripts.hs:235-245`); only `maxTxSize` bounds a transaction. The mempool clones, stores and drops whole transactions, so every one
//! of those operations walks the nested value.

use dugite_mempool::{Mempool, MempoolConfig};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{
    AuxiliaryData, NativeScript, PlutusData, Transaction, TransactionMetadatum,
};
use dugite_serialization::{decode_transaction, encode_transaction};

fn on_small_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(f)
        .expect("spawn")
        .join()
        .expect("test body panicked");
}

fn deep_metadata_tx(depth: usize) -> Transaction {
    let mut m = TransactionMetadatum::Int(0);
    for _ in 0..depth {
        m = TransactionMetadatum::List(vec![m]);
    }
    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([3; 32]));
    tx.era = Era::Conway;
    let mut aux = AuxiliaryData {
        metadata: Default::default(),
        native_scripts: vec![],
        plutus_v1_scripts: vec![],
        plutus_v2_scripts: vec![],
        plutus_v3_scripts: vec![],
        plutus_v4_scripts: Vec::new(),
        raw_cbor: None,
    };
    aux.metadata.insert(1, m);
    tx.auxiliary_data = Some(aux);
    tx
}

fn deep_datum_tx(depth: usize) -> Transaction {
    let mut d = PlutusData::Integer(0.into());
    for _ in 0..depth {
        d = PlutusData::List(vec![d]);
    }
    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([4; 32]));
    tx.era = Era::Conway;
    tx.witness_set.plutus_data = vec![d];
    tx
}

fn deep_native_script_tx(depth: usize) -> Transaction {
    let mut s = NativeScript::InvalidHereafter(SlotNo(2_000));
    for i in 0..depth {
        s = match i % 3 {
            0 => NativeScript::ScriptAll(vec![s]),
            1 => NativeScript::ScriptAny(vec![s]),
            _ => NativeScript::ScriptNOfK(1, vec![s]),
        };
    }
    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([5; 32]));
    tx.era = Era::Conway;
    tx.witness_set.native_scripts = vec![s];
    tx
}

#[test]
fn deep_transactions_are_admitted_cloned_and_removed() {
    on_small_stack(|| {
        // The txs are far larger than a block; this test is about their depth, so the byte
        // capacity (2 x mainnet's block by default) is lifted out of the way.
        let mempool = Mempool::new(MempoolConfig {
            max_bytes: 64 * 1024 * 1024,
            ..MempoolConfig::default()
        });
        for (build, salt) in [
            (deep_metadata_tx as fn(usize) -> Transaction, 0u8),
            (deep_datum_tx as fn(usize) -> Transaction, 1u8),
            (deep_native_script_tx as fn(usize) -> Transaction, 2u8),
        ] {
            for depth in [16_057usize, 100_000] {
                // Through the production decoder, as TxSubmission2 / LocalTxSubmission.
                let bytes = encode_transaction(&build(depth));
                let mut tx = decode_transaction(6, &bytes).expect("decode");
                let mut id = [salt; 32];
                id[1] = (depth % 251) as u8;
                tx.hash = Hash32::from_bytes(id);
                let hash = tx.hash;
                mempool
                    .add_tx(hash, tx, bytes.len())
                    .expect("deep tx must be admitted");
                assert!(mempool.contains(&hash));
                let copy = mempool.get_tx(&hash).expect("get clones the tx");
                drop(copy);
                assert!(mempool.remove_tx(&hash).is_some());
            }
        }
    });
}
