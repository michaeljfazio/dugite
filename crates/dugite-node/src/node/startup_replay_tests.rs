//! Startup replay after a crash, on the LSM UTxO store.
//!
//! The VolatileDB is replayed with `ValidateAll` at startup. After a crash the
//! on-disk UTxO store is ahead of the ledger snapshot just loaded: its WAL
//! replays on open, so it already holds the blocks applied after the snapshot.
//! An honest block that spends an input would then fail validation, be cached
//! as invalid and truncate the chain, and the stake distribution rebuilt from
//! the store would be wrong. These tests drive the real node: blocks
//! from the real forge, `apply_fetched_block`, a drop without a snapshot as
//! the crash, `Node::new` on the same database, and
//! `replay_ledger_from_storage`.

use dugite_crypto::keys::PaymentSigningKey;
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::block::Point;
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{
    OutputDatum, Transaction, TransactionInput, TransactionOutput, VKeyWitness,
};
use dugite_primitives::value::{Lovelace, Value};
use tokio::sync::watch;

use super::era_tag_tests::{build_node, Harness};

const PV: u64 = 10;

pub(super) fn lsm_storage() -> dugite_storage::StorageConfig {
    let mut storage = dugite_storage::StorageConfig::default();
    storage.utxo.backend = dugite_storage::UtxoBackend::Lsm;
    storage.utxo.memtable_size_mb = 16;
    storage.utxo.block_cache_size_mb = 16;
    storage
}

pub(super) fn spender() -> PaymentSigningKey {
    PaymentSigningKey::from_bytes(&[0x44; 32]).expect("key")
}

pub(super) fn output_to(sk: &PaymentSigningKey, coin: u64) -> TransactionOutput {
    TransactionOutput {
        address: Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Testnet,
            payment: Credential::VerificationKey(sk.verification_key().hash()),
        }),
        value: Value {
            coin: Lovelace(coin),
            multi_asset: Default::default(),
        },
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

/// A signed Conway spend of `input`, with its real body hash.
pub(super) fn signed_spend(
    sk: &PaymentSigningKey,
    input: TransactionInput,
    coin: u64,
) -> Transaction {
    signed_spend_with_fee(sk, input, coin, 400_000)
}

/// As [`signed_spend`], paying `fee`.
pub(super) fn signed_spend_with_fee(
    sk: &PaymentSigningKey,
    input: TransactionInput,
    coin: u64,
    fee: u64,
) -> Transaction {
    let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
    tx.era = Era::Conway;
    tx.body.inputs = vec![input];
    tx.body.outputs = vec![output_to(sk, coin - fee)];
    tx.body.fee = Lovelace(fee);
    let raw = dugite_serialization::encode_transaction_body(&tx.body);
    tx.hash = blake2b_256(&raw);
    tx.raw_body_cbor = Some(raw);
    tx.witness_set.vkey_witnesses.push(VKeyWitness {
        vkey: sk.verification_key().to_bytes().to_vec(),
        signature: sk.sign(tx.hash.as_bytes()),
    });
    tx
}

/// Extend the chain by one honest, empty block and return `(slot, hash)`.
pub(super) async fn extend(
    h: &mut Harness,
    from_slot: u64,
    block_no: u64,
    prev: Hash32,
) -> (u64, Hash32) {
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, PV, from_slot, from_slot + 200, block_no, prev)
        .await;
    let block = h.deliver(&cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(slot), *block.hash()),
        "block {block_no} must apply"
    );
    (slot, *block.hash())
}

/// A crash after an honest spend: the restarted node re-applies the block,
/// caches nothing as invalid and keeps the chain.
#[tokio::test(flavor = "multi_thread")]
async fn crash_after_a_spend_replays_the_volatile_block() {
    // Keep only k blocks volatile, so the maintenance pass below finalises
    // the rest. nextest runs each test in its own process.
    std::env::set_var("DUGITE_VOLATILE_RETAIN", "2");
    let mut h = Harness::new_with(PV, 2, lsm_storage()).await;
    let mut tip = h.bootstrap(Era::Conway, PV).await;
    let mut block_no = 1;
    // k = 2: enough blocks for the ImmutableDB to hold some.
    while h
        .node
        .chain_db
        .read()
        .await
        .get_immutable_tip_point()
        .is_none()
    {
        block_no += 1;
        assert!(block_no < 20, "ImmutableDB never received a block");
        tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
        h.node.run_background_maintenance().await;
    }

    // A UTxO to spend, then the ledger snapshot (and its LSM snapshot).
    let sk = spender();
    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([0x45; 32]),
        index: 0,
    };
    {
        let mut ls = h.node.ledger_state.write().await;
        ls.utxo
            .utxo_set
            .insert(input.clone(), output_to(&sk, 10_000_000));
    }
    h.node.save_ledger_snapshot().await;
    let snapshot_tip = tip;
    // k (2) blocks on it, so the restart starts from that snapshot: a start
    // point must be k blocks deep.
    for _ in 0..2 {
        block_no += 1;
        tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
    }

    // The honest spend, applied live with full validation.
    let tx = signed_spend(&sk, input.clone(), 10_000_000);
    block_no += 1;
    let nonce = h
        .node
        .ledger_state
        .read()
        .await
        .epoch_nonce_for_slot(tip.0 + 1);
    let mut spend_cbor = None;
    for slot in tip.0 + 1..tip.0 + 200 {
        let cfg = crate::forge::BlockProducerConfig {
            protocol_version: dugite_primitives::block::ProtocolVersion {
                major: PV,
                minor: 0,
            },
            era: Era::Conway,
            slots_per_kes_period: 129_600,
            max_kes_evolutions: 62,
            ..crate::forge::BlockProducerConfig::default()
        };
        let (_, cbor) = crate::forge::forge_block(
            &h.creds,
            &cfg,
            SlotNo(slot),
            super::era_tag_tests::wire_block_no(block_no),
            tip.1,
            &nonce,
            vec![tx.clone()],
        )
        .expect("forge");
        let block = h.decode(&cbor).expect("decodes");
        if h.node.validate_peer_header_full(&block).await.is_ok() {
            spend_cbor = Some((slot, cbor));
            break;
        }
    }
    let (spend_slot, spend_cbor) = spend_cbor.expect("pool elected");
    let spend = h.deliver(&spend_cbor).await;
    let spend_point = Point::Specific(SlotNo(spend_slot), *spend.hash());
    assert_eq!(
        h.ledger_tip_point().await,
        spend_point,
        "the spend applies live"
    );
    assert!(!h
        .node
        .ledger_state
        .read()
        .await
        .utxo
        .utxo_set
        .contains(&input));
    assert!(
        h.node
            .chain_db
            .read()
            .await
            .get_volatile_block_meta(spend.hash())
            .is_some(),
        "the spend is a VolatileDB block"
    );

    // Crash: no shutdown snapshot. The on-disk image is what a kill -9
    // leaves; the live node's tasks keep its lock, so restart on a copy.
    // The ChainDB is made durable first, so the image differs from the live
    // node only in what B1 is about: no ledger snapshot after the spend.
    {
        let mut db = h.node.chain_db.write().await;
        db.persist().expect("persist ImmutableDB");
        db.sync_volatile_wal().expect("sync VolatileDB WAL");
    }
    let crash = tempfile::tempdir().expect("tempdir");
    copy_crash_image(h.dir.path(), crash.path());
    drop(h);

    let mut node = build_node(crash.path(), lsm_storage());
    {
        let ls = node.ledger_state.read().await;
        assert_eq!(
            ls.tip.point,
            Point::Specific(SlotNo(snapshot_tip.0), snapshot_tip.1),
            "the ledger comes back at the snapshot"
        );
        // The WAL brought the store back ahead (the spend applied); opening
        // the node restored it to the ledger snapshot.
        assert!(
            ls.utxo.utxo_set.contains(&input),
            "Node::new must restore the store to the ledger snapshot's tip"
        );
        assert!(ls.utxo.utxo_set.store_is_paired());
    }
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    node.replay_ledger_from_storage(shutdown_rx).await;

    assert_eq!(
        node.ledger_state.read().await.tip.point,
        spend_point,
        "the honest spend re-applies on replay"
    );
    assert!(!node
        .ledger_state
        .read()
        .await
        .utxo
        .utxo_set
        .contains(&input));
    assert_eq!(
        node.chain_db.read().await.get_tip().point,
        spend_point,
        "chain kept"
    );
    let handle = node.chain_sel_handle.as_ref().expect("chain sel");
    assert!(
        handle
            .invalid_cache
            .write()
            .await
            .get(spend.hash())
            .is_none(),
        "the honest block must not be cached as invalid"
    );
}

/// Copy a database tree as a crash leaves it, without the process locks.
pub(super) fn copy_crash_image(src: &std::path::Path, dst: &std::path::Path) {
    for entry in std::fs::read_dir(src).expect("read dir") {
        let entry = entry.expect("entry");
        let to = dst.join(entry.file_name());
        if entry.file_type().expect("type").is_dir() {
            std::fs::create_dir_all(&to).expect("mkdir");
            copy_crash_image(&entry.path(), &to);
        } else if entry.file_name() != "lock" {
            std::fs::copy(entry.path(), &to).expect("copy");
        }
    }
}
