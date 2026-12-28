//! Deeply nested metadata and Plutus `Data` must decode, re-encode, clone, compare,
//! print and drop on the default test-thread stack.
//!
//! Haskell has no depth limit anywhere on this path: `decodeMetadatum`
//! (`cardano-ledger-core` `Metadata.hs:153`) and plutus-core `decodeData` recurse
//! without a counter, so the only bound is the transaction size (`maxTxSize`, 16,384
//! bytes on preview and mainnet). Preview block 4,821,137 carries a transaction whose
//! metadata is about 16,000 arrays deep; dugite used to reject it (a skip helper
//! capped at 1,024 levels) and every node halted there.
//!
//! Every test runs on a thread with a 2 MiB stack, the size of a cargo test thread
//! and of a tokio worker.

use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::transaction::{
    AuxiliaryData, PlutusData, Redeemer, RedeemerTag, Transaction, TransactionMetadatum,
};
use dugite_serialization::{
    decode_block, decode_block_minimal, decode_transaction, encode_metadatum, encode_plutus_data,
    encode_transaction,
};

const TWO_MIB: usize = 2 * 1024 * 1024;
const MAX_TX_SIZE: usize = 16_384;

/// Run `f` on a 2 MiB stack and propagate any panic (including a stack overflow, which
/// aborts the process and fails the test run).
fn on_small_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(TWO_MIB)
        .spawn(f)
        .expect("spawn")
        .join()
        .expect("test body panicked")
}

fn nested_metadatum(depth: usize) -> TransactionMetadatum {
    let mut m = TransactionMetadatum::Int(0);
    for _ in 0..depth {
        m = TransactionMetadatum::List(vec![m]);
    }
    m
}

fn nested_data(depth: usize) -> PlutusData {
    let mut d = PlutusData::Integer(0.into());
    for i in 0..depth {
        // Alternate the container kinds so lists, maps and constructors all nest.
        d = match i % 3 {
            0 => PlutusData::List(vec![d]),
            1 => PlutusData::Constr(0, vec![d]),
            _ => PlutusData::Map(vec![(PlutusData::Integer(1.into()), d)]),
        };
    }
    d
}

fn metadatum_depth(m: &TransactionMetadatum) -> usize {
    let mut max = 0;
    let mut stack = vec![(m, 1usize)];
    while let Some((n, d)) = stack.pop() {
        max = max.max(d);
        match n {
            TransactionMetadatum::List(xs) => stack.extend(xs.iter().map(|x| (x, d + 1))),
            TransactionMetadatum::Map(es) => {
                for (k, v) in es {
                    stack.push((k, d + 1));
                    stack.push((v, d + 1));
                }
            }
            _ => {}
        }
    }
    max
}

fn tx_with_metadata(depth: usize) -> Transaction {
    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([7; 32]));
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
    aux.metadata.insert(1, nested_metadatum(depth));
    tx.auxiliary_data = Some(aux);
    tx
}

/// Plain list nesting: one byte of CBOR per level, the densest shape.
fn nested_list_data(depth: usize) -> PlutusData {
    let mut d = PlutusData::Integer(0.into());
    for _ in 0..depth {
        d = PlutusData::List(vec![d]);
    }
    d
}

fn tx_with_datum(depth: usize) -> Transaction {
    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([8; 32]));
    tx.era = Era::Conway;
    tx.witness_set.plutus_data = vec![nested_list_data(depth)];
    tx
}

fn tx_with_redeemer(depth: usize) -> Transaction {
    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([9; 32]));
    tx.era = Era::Conway;
    tx.witness_set.redeemers = vec![Redeemer {
        tag: RedeemerTag::Spend,
        index: 0,
        data: nested_list_data(depth),
        ex_units: dugite_primitives::transaction::ExUnits { mem: 1, steps: 1 },
    }];
    tx
}

/// A datum and a redeemer of the mixed (list, constructor, map) shape.
fn tx_with_mixed_datum_and_redeemer(depth: usize) -> Transaction {
    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([10; 32]));
    tx.era = Era::Conway;
    tx.witness_set.plutus_data = vec![nested_data(depth)];
    tx.witness_set.redeemers = vec![Redeemer {
        tag: RedeemerTag::Spend,
        index: 0,
        data: nested_data(depth),
        ex_units: dugite_primitives::transaction::ExUnits { mem: 1, steps: 1 },
    }];
    tx
}

/// Largest nesting depth whose whole transaction still fits `maxTxSize`.
fn max_depth_fitting(build: impl Fn(usize) -> Transaction) -> usize {
    let (mut lo, mut hi) = (1usize, MAX_TX_SIZE);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if encode_transaction(&build(mid)).len() <= MAX_TX_SIZE {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

/// Decode, re-encode, clone, compare, print and drop a transaction at `depth`.
fn exercise_tx(build: impl Fn(usize) -> Transaction, depth: usize) {
    let tx = build(depth);
    let bytes = encode_transaction(&tx);
    let decoded = decode_transaction(6, &bytes).unwrap_or_else(|e| panic!("depth {depth}: {e}"));
    assert_eq!(
        encode_transaction(&decoded),
        bytes,
        "depth {depth}: decode then encode must be the identity"
    );
    let copy = decoded.clone();
    assert!(copy.auxiliary_data == decoded.auxiliary_data, "clone eq");
    assert!(copy.witness_set.plutus_data == decoded.witness_set.plutus_data);
    assert!(!format!("{:?}", decoded.witness_set.plutus_data).is_empty());
    assert!(!format!("{:?}", decoded.auxiliary_data).is_empty());
    drop(copy);
    drop(decoded);
    drop(tx);
}

#[test]
fn preview_block_4821137_decodes_and_its_metadata_round_trips() {
    on_small_stack(|| {
        let cbor = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/preview_deep_metadata_block_4821137.cbor"
        ))
        .expect("fixture");
        // `[era, block]` as served by BlockFetch; sha256 b931f3b3...7480a58.
        for minimal in [false, true] {
            let block = if minimal {
                decode_block_minimal(&cbor)
            } else {
                decode_block(&cbor)
            }
            .expect("the block Haskell accepted must decode");
            assert_eq!(block.era, Era::Conway);
            assert_eq!(block.header.block_number.0, 4_821_137);
            let tx = &block.transactions[7];
            assert_eq!(
                format!("{}", tx.hash),
                "ede279c9cf7f9d4bb909f03ae06af5afedada6aaa9ca305c2cd6df3a4fd179e5"
            );
            let aux = tx.auxiliary_data.as_ref().expect("tx 7 has metadata");
            let depth = aux.metadata.values().map(metadatum_depth).max().unwrap();
            assert!(depth >= 16_000, "metadata depth {depth}");
            let raw = aux.raw_cbor.as_ref().expect("raw aux bytes");
            assert_eq!(raw.len(), 16_056);
            // The metadata re-encodes to exactly the bytes on the wire.
            assert_eq!(&dugite_serialization::encode_auxiliary_data(aux), raw);
            // Clone, compare, print and drop the deep value.
            let copy = aux.clone();
            assert!(copy.metadata == aux.metadata);
            assert!(!format!("{:?}", copy.metadata).is_empty());
            drop(copy);
        }
    });
}

#[test]
fn deep_metadata_decodes_re_encodes_and_drops() {
    on_small_stack(|| {
        let fit = max_depth_fitting(tx_with_metadata);
        assert!(fit >= 16_000, "max depth in a maxTxSize tx is {fit}");
        for depth in [16_057, 100_000, fit] {
            exercise_tx(tx_with_metadata, depth);
        }
        // The value itself, apart from the transaction envelope.
        let m = nested_metadatum(100_000);
        let bytes = encode_metadatum(&m);
        assert_eq!(bytes.len(), 100_001);
        assert!(m == m.clone());
    });
}

#[test]
fn deep_plutus_data_in_datum_and_redeemer_decodes_re_encodes_and_drops() {
    on_small_stack(|| {
        for build in [tx_with_datum, tx_with_redeemer] {
            let fit = max_depth_fitting(build);
            assert!(fit >= 16_000, "max depth in a maxTxSize tx is {fit}");
            for depth in [fit, 16_057, 100_000] {
                exercise_tx(build, depth);
            }
        }
        for depth in [4_000, 16_057, 100_000] {
            exercise_tx(tx_with_mixed_datum_and_redeemer, depth);
        }
        let d = nested_data(100_000);
        let bytes = encode_plutus_data(&d);
        assert!(d == d.clone());
        assert!(!bytes.is_empty());
    });
}
