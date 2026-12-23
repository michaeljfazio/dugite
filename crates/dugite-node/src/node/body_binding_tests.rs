//! A block hash may be blacklisted only for a body proven to be the one its
//! header commits to.
//!
//! The header hash covers the body only through the header's body hash, so a
//! peer can pair an honest header with any body. A copy whose body does not
//! bind, or whose era tag is wrong (the tag is not hashed either), says
//! nothing about the block the hash names: it must be removed durably and the
//! hash left adoptable, on the live path, on fork replay and on the startup
//! replay. A bound body that fails the ledger is the block itself: its hash
//! is cached as invalid. These tests drive the real node as `era_tag_tests`
//! and `startup_replay_tests` do.

use dugite_primitives::block::{Block, Point};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{Transaction, TransactionInput};
use tokio::sync::{mpsc, watch};

use super::connection_lifecycle::{FetchedBlock, PeerFailureKind};
use super::era_tag_tests::{build_node, pool_credentials, retag, wire_block_no, Harness};
use super::startup_replay_tests::{
    copy_crash_image, extend, lsm_storage, output_to, signed_spend, signed_spend_with_fee, spender,
};

const PV: u64 = 10;

/// A spend of an input that does not exist: the ledger rejects any block
/// that carries it.
pub(super) fn missing_input_spend() -> Transaction {
    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([0x99; 32]),
        index: 0,
    };
    signed_spend(&spender(), input, 10_000_000)
}

/// The real forge at `slot` (already known to be a leader slot), with `txs`.
pub(super) async fn forge_with(
    h: &mut Harness,
    slot: u64,
    block_no: u64,
    prev: Hash32,
    txs: Vec<Transaction>,
) -> Vec<u8> {
    let nonce = h.node.ledger_state.read().await.epoch_nonce_for_slot(slot);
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
    crate::forge::forge_block(
        &h.creds,
        &cfg,
        SlotNo(slot),
        wire_block_no(block_no),
        prev,
        &nonce,
        txs,
    )
    .expect("forge")
    .1
}

/// `honest`'s header with `other`'s body: valid framing, same header hash,
/// a body the header does not commit to.
pub(super) fn substitute_body(honest: &[u8], other: &[u8]) -> Vec<u8> {
    let start = |cbor: &[u8]| {
        let comps = dugite_serialization::extract_block_body_components(cbor).expect("components");
        comps[0].as_ptr() as usize - cbor.as_ptr() as usize
    };
    let mut out = honest[..start(honest)].to_vec();
    out.extend_from_slice(&other[start(other)..]);
    out
}

/// An honest empty block at the next leader slot after `parent`, and a copy
/// of it with a substituted body.
pub(super) async fn honest_and_substituted(
    h: &mut Harness,
    parent: (u64, Hash32),
    block_no: u64,
) -> (u64, Vec<u8>, Vec<u8>) {
    let (slot, honest) = h
        .honest_leader_block(
            Era::Conway,
            PV,
            parent.0 + 1,
            parent.0 + 200,
            block_no,
            parent.1,
        )
        .await;
    let other = forge_with(h, slot, block_no, parent.1, vec![missing_input_spend()]).await;
    let bad = substitute_body(&honest, &other);
    let (hb, bb) = (h.decode(&honest).unwrap(), h.decode(&bad).unwrap());
    assert_eq!(hb.hash(), bb.hash(), "same header, same hash");
    assert!(
        super::body_bound_to_header(&hb),
        "control: honest body binds"
    );
    assert!(
        !super::body_bound_to_header(&bb),
        "the substituted body does not"
    );
    (slot, honest, bad)
}

/// Push a decoded block (possibly without raw bytes) through the real channel.
async fn deliver_block(h: &mut Harness, block: Block) {
    let fetched = FetchedBlock {
        peer: "127.0.0.1:3001".parse().unwrap(),
        connection: super::peer_connection::ConnectionNumber::NONE,
        tip_slot: block.slot().0,
        tip_hash: *block.hash().as_bytes(),
        tip_block_number: block.block_number().0,
        on_its_way: Default::default(),
        block,
    };
    h.tx.send(fetched).await.expect("channel open");
    let received = h
        .node
        .fetched_blocks_rx
        .as_mut()
        .expect("rx")
        .recv()
        .await
        .expect("block");
    h.node.apply_fetched_block(received).await;
}

pub(super) fn point(p: (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(p.0), p.1)
}

fn assert_peer_reported_once(h: &mut Harness) {
    let (_, kind) = h.peer_rx.try_recv().expect("the serving peer is reported");
    assert_eq!(
        kind,
        PeerFailureKind::ProtocolFault(super::peer_connection::ConnectionNumber::NONE)
    );
    assert!(h.peer_rx.try_recv().is_err(), "reported exactly once");
}

/// Live: a substituted body extending the tip is refused before storage
/// (nothing reaches the VolatileDB or its WAL), its hash is not cached, and
/// the honest copy then applies.
#[tokio::test(flavor = "multi_thread")]
async fn live_substituted_body_is_removed_durably_and_the_honest_copy_applies() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let parent = h.bootstrap(Era::Conway, PV).await;
    let (slot, honest, bad) = honest_and_substituted(&mut h, parent, 2).await;

    let b = h.deliver(&bad).await;
    assert_eq!(h.ledger_tip_point().await, point(parent));
    assert_eq!(h.chain_db_tip_point().await, point(parent));
    assert!(!h.is_marked_invalid(b.hash()).await, "hash not blacklisted");
    assert!(
        !h.node.chain_db.read().await.has_block(b.hash()),
        "the substituted bytes are gone"
    );
    let reopened = dugite_storage::VolatileDB::open(
        &h.dir.path().join("db").join("volatile"),
        dugite_storage::Durability::NoImmutableStore,
    )
    .unwrap();
    assert!(
        !reopened.has_block(b.hash()),
        "and do not come back from the WAL"
    );
    drop(reopened);
    assert_peer_reported_once(&mut h);

    let ok = h.deliver(&honest).await;
    assert_eq!(h.ledger_tip_point().await, point((slot, *ok.hash())));
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
}

/// The diagnostic recorded for a rejected body tells the honest bytes from the
/// substituted ones: same length class, four components, and a differing
/// digest for the component that was swapped. This is what lets a recurrence be
/// diffed against the honest copy of the block.
#[tokio::test(flavor = "multi_thread")]
async fn body_mismatch_diagnostic_distinguishes_honest_and_substituted_bytes() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let parent = h.bootstrap(Era::Conway, PV).await;
    let (_, honest, bad) = honest_and_substituted(&mut h, parent, 2).await;

    let good = super::BodyMismatchDiag::capture(&honest);
    let bad_diag = super::BodyMismatchDiag::capture(&bad);
    assert_eq!(good.components.split(',').count(), 4, "{}", good.components);
    assert_eq!(bad_diag.components.split(',').count(), 4);
    assert_ne!(good.raw_digest, bad_diag.raw_digest);
    assert_ne!(good.components, bad_diag.components);
    assert_eq!(good.raw_len, honest.len());
    assert_eq!(
        super::BodyMismatchDiag::capture(&[0xff, 0x00]).components,
        "unsegmentable"
    );
}

/// The rejected-body dump is fed by peers, so its disk use is bounded: a
/// repeat of one block hash rewrites its file, at most
/// `BODY_MISMATCH_MAX_DUMPS` distinct files are written, and a body over
/// `BODY_MISMATCH_MAX_DUMP_BYTES` is not written at all.
#[test]
fn body_mismatch_dump_is_bounded_in_count_and_size() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let written = AtomicUsize::new(0);
    let max = super::BODY_MISMATCH_MAX_DUMPS;
    let hash_of = |i: usize| {
        let mut b = [0u8; 32];
        b[..8].copy_from_slice(&(i as u64).to_be_bytes());
        Hash32::from_bytes(b)
    };
    let dump = |i: usize, raw: &[u8]| {
        super::BodyMismatchDiag::dump_bounded(dir.path(), raw, &hash_of(i), &written)
    };
    let files = || std::fs::read_dir(dir.path()).unwrap().count();

    // A body over the size limit is refused and takes no slot.
    let too_big = vec![0u8; super::BODY_MISMATCH_MAX_DUMP_BYTES + 1];
    assert!(dump(0, &too_big).is_none());
    assert_eq!(files(), 0);
    assert_eq!(written.load(Ordering::Relaxed), 0);

    // The first block hash, written twice, is one file and one slot.
    assert!(dump(0, &[1, 2, 3]).is_some());
    assert!(dump(0, &[4, 5, 6]).is_some());
    assert_eq!(files(), 1);
    assert_eq!(
        std::fs::read(
            dir.path()
                .join(format!("body_mismatch_{}.cbor", hash_of(0).to_hex()))
        )
        .unwrap(),
        vec![4, 5, 6]
    );

    // Distinct hashes fill the remaining slots, then every further one is refused.
    for i in 1..max {
        assert!(dump(i, &[0xab]).is_some(), "dump {i} of {max} refused");
    }
    assert_eq!(files(), max);
    for i in max..max + 100 {
        assert!(
            dump(i, &[0xab]).is_none(),
            "dump {i} past the limit {max} written"
        );
    }
    assert_eq!(files(), max);
    // The counter stays pinned at the limit, so it cannot wrap.
    assert_eq!(written.load(Ordering::Relaxed), max);
    // An already-dumped hash can still be refreshed after the limit is reached.
    assert!(dump(0, &[7]).is_some());
    assert_eq!(files(), max);
}

/// The call site that decides blacklisting: a BOUND body that fails the
/// ledger is cached as invalid; the same block with no raw bytes (its body
/// unchecked) is dropped without caching. Pins `body_bound_to_header` as the
/// argument `apply_fetched_block` passes to `reject_invalid_peer_block`.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_bound_body_that_fails_the_ledger_is_cached_invalid() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let parent = h.bootstrap(Era::Conway, PV).await;
    let (slot, _) = h
        .honest_leader_block(Era::Conway, PV, parent.0 + 1, parent.0 + 200, 2, parent.1)
        .await;
    let cbor = forge_with(&mut h, slot, 2, parent.1, vec![missing_input_spend()]).await;
    let block = h.decode(&cbor).unwrap();
    assert!(super::body_bound_to_header(&block));

    // Unchecked body: the ledger failure does not blacklist the hash.
    let mut raw_less = block.clone();
    raw_less.raw_cbor = None;
    deliver_block(&mut h, raw_less).await;
    assert_eq!(h.ledger_tip_point().await, point(parent));
    assert!(
        !h.is_marked_invalid(block.hash()).await,
        "an unchecked body must not blacklist the hash"
    );
    assert!(
        !h.node.chain_db.read().await.has_block(block.hash()),
        "its bytes are removed, so the checked copy is not met with AlreadyKnown"
    );
    assert_peer_reported_once(&mut h);

    // The same block, bound: the hash names an invalid block.
    h.deliver(&cbor).await;
    assert_eq!(h.ledger_tip_point().await, point(parent));
    assert_eq!(h.chain_db_tip_point().await, point(parent));
    assert!(
        h.is_marked_invalid(block.hash()).await,
        "a bound body that fails the ledger is cached as invalid"
    );
    assert_peer_reported_once(&mut h);
}

/// Fork replay: a substituted copy already stored on a competing branch is
/// removed when the branch is replayed, not blacklisted, and the honest copy
/// is adopted later.
#[tokio::test(flavor = "multi_thread")]
async fn substituted_copy_on_a_fork_is_removed_and_the_honest_copy_adopted() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let x = extend(&mut h, a.0 + 1, 2, a.1).await;

    // A competing branch A -> B -> E, with B's copy substituted.
    let (b_slot, b_honest, b_bad) = honest_and_substituted(&mut h, (x.0, a.1), 2).await;
    let b = h.decode(&b_honest).unwrap();
    let (_, e_cbor) = h
        .honest_leader_block(Era::Conway, PV, b_slot + 1, b_slot + 200, 3, *b.hash())
        .await;
    // The copy is already stored, as one stored before the live path checked
    // bodies before storage: only fork replay can catch it now.
    let bad_block = h.decode(&b_bad).unwrap();
    h.node
        .chain_db
        .write()
        .await
        .add_block(
            *bad_block.hash(),
            bad_block.slot(),
            bad_block.block_number(),
            *bad_block.prev_hash(),
            b_bad,
        )
        .expect("store the copy");
    h.deliver(&e_cbor).await;

    assert!(!h.is_marked_invalid(b.hash()).await, "hash not blacklisted");
    assert!(
        !h.node.chain_db.read().await.has_block(b.hash()),
        "the substituted copy is removed"
    );
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);

    // The honest B arrives; with E already stored, the branch A -> B -> E is
    // now the longer chain and is adopted through B.
    h.deliver(&b_honest).await;
    assert!(h.node.chain_db.read().await.has_block(b.hash()));
    assert!(!h.is_marked_invalid(b.hash()).await);
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
}

/// A substituted copy that neither extends the ledger tip nor wins chain
/// selection (it branches below the tip) is refused before storage too, so
/// the honest copy is stored rather than met with `AlreadyKnown`. Checking
/// after storage missed it: a side-fork block returns before that point.
#[tokio::test(flavor = "multi_thread")]
async fn substituted_copy_below_the_tip_is_removed() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let x = extend(&mut h, a.0 + 1, 2, a.1).await;
    let y = extend(&mut h, x.0 + 1, 3, x.1).await;

    let (_, b_honest, b_bad) = honest_and_substituted(&mut h, (y.0, a.1), 2).await;
    let b = h.deliver(&b_bad).await;
    assert_eq!(
        h.ledger_tip_point().await,
        point(y),
        "the chain does not move"
    );
    assert!(!h.is_marked_invalid(b.hash()).await, "hash not blacklisted");
    assert!(
        !h.node.chain_db.read().await.has_block(b.hash()),
        "the substituted copy is not stored"
    );
    assert_peer_reported_once(&mut h);

    h.deliver(&b_honest).await;
    assert!(
        h.node.chain_db.read().await.has_block(b.hash()),
        "the honest copy is stored"
    );
    assert_eq!(h.ledger_tip_point().await, point(y));
}

/// A node restarted from its ledger snapshot (k blocks deep), with `bad`
/// stored as the next block after the chain tip in its VolatileDB. Returns
/// the harness on the restarted node, that tip, and the honest block the bad
/// copy stands for.
pub(super) async fn restarted_with_stored_copy(
    honest_spends: bool,
    make_bad: impl FnOnce(&[u8], &[u8]) -> Vec<u8>,
) -> (Harness, (u64, Hash32), Vec<u8>, Block) {
    crate::node::era_tag_tests::retain_volatile_blocks(2);
    let mut h = Harness::new_with(PV, 2, lsm_storage()).await;
    let mut tip = h.bootstrap(Era::Conway, PV).await;
    let mut block_no = 1;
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
    // An input a substituted body can spend VALIDLY, so the ledger alone
    // would accept the copy: only the binding check stops it.
    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([0x46; 32]),
        index: 0,
    };
    h.node
        .ledger_state
        .write()
        .await
        .utxo
        .utxo_set
        .insert(input.clone(), output_to(&spender(), 10_000_000));
    h.node.save_ledger_snapshot().await;
    let snapshot_tip = tip;
    // k (2) blocks on it, so the restart starts from that snapshot: a start
    // point must be k blocks deep. The replay validates them again.
    for _ in 0..2 {
        block_no += 1;
        tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
    }

    // Two valid spends of it that differ only in the fee (same CBOR width),
    // so the two bodies have the same size: the ledger's body-size check
    // cannot tell the substituted one apart either.
    let (slot, _) = h
        .honest_leader_block(Era::Conway, PV, tip.0 + 1, tip.0 + 200, block_no + 1, tip.1)
        .await;
    let spend = |fee| signed_spend_with_fee(&spender(), input.clone(), 10_000_000, fee);
    let honest_txs = if honest_spends {
        vec![spend(400_000)]
    } else {
        vec![]
    };
    let honest = forge_with(&mut h, slot, block_no + 1, tip.1, honest_txs).await;
    let other = forge_with(&mut h, slot, block_no + 1, tip.1, vec![spend(500_000)]).await;
    for cbor in [&honest, &other] {
        let b = h.decode(cbor).unwrap();
        assert!(super::body_bound_to_header(&b), "control: a bound block");
        h.node
            .validate_peer_header_full(&b)
            .await
            .expect("control: a valid header");
    }
    if honest_spends {
        assert_eq!(honest.len(), other.len(), "same body size");
    }
    let bad = make_bad(&honest, &other);
    {
        let mut db = h.node.chain_db.write().await;
        db.persist().expect("persist ImmutableDB");
        db.sync_volatile_wal().expect("sync VolatileDB WAL");
    }
    let crash = tempfile::tempdir().expect("tempdir");
    copy_crash_image(h.dir.path(), crash.path());
    drop(h);

    let node = build_node(crash.path(), lsm_storage());
    assert_eq!(
        node.ledger_state.read().await.tip.point,
        point(snapshot_tip),
        "the restart starts from the k-deep snapshot"
    );
    let (tx, rx) = mpsc::channel(16);
    let (peer_tx, peer_rx) = mpsc::channel(16);
    let mut h = Harness {
        node,
        creds: pool_credentials().0,
        tx,
        peer_rx,
        dir: crash,
    };
    h.node.fetched_blocks_rx = Some(rx);
    h.node.peer_failure_tx = Some(peer_tx);

    // The copy as the stored successor of the snapshot tip.
    let bad_block = h.decode(&bad).expect("decodes");
    h.node
        .chain_db
        .write()
        .await
        .add_block(
            *bad_block.hash(),
            bad_block.slot(),
            bad_block.block_number(),
            *bad_block.prev_hash(),
            bad,
        )
        .expect("store the copy");
    assert_eq!(
        h.chain_db_tip_point().await,
        point((slot, *bad_block.hash()))
    );
    (h, tip, honest, bad_block)
}

/// What the startup replay must leave after meeting a copy that is not the
/// block its hash names, and that the honest copy then applies.
async fn assert_copy_discarded_at_startup(
    mut h: Harness,
    tip: (u64, Hash32),
    honest: Vec<u8>,
    bad: Block,
) {
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    h.node.replay_ledger_from_storage(shutdown_rx).await;

    assert_eq!(h.ledger_tip_point().await, point(tip), "ledger stays");
    assert_eq!(h.chain_db_tip_point().await, point(tip), "chain cut back");
    assert!(
        !h.is_marked_invalid(bad.hash()).await,
        "hash not blacklisted"
    );
    assert!(
        !h.node.chain_db.read().await.has_block(bad.hash()),
        "the copy is removed"
    );

    let ok = h.deliver(&honest).await;
    assert_eq!(h.ledger_tip_point().await, point((ok.slot().0, *ok.hash())));
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
}

/// Startup replay, a stored copy whose body does not bind to its header. The
/// substituted body is a valid spend of the same size, so the ledger would
/// apply it: the binding check is what refuses it.
#[tokio::test(flavor = "multi_thread")]
async fn startup_replay_discards_a_substituted_copy() {
    let (h, tip, honest, bad) = restarted_with_stored_copy(true, substitute_body).await;
    assert!(!super::body_bound_to_header(&bad));
    assert_copy_discarded_at_startup(h, tip, honest, bad).await;
}

/// Startup replay, stored bytes under a block's hash that do not decode:
/// they are not that block, so they are removed durably and the chain cut
/// back to their parent, with the hash not cached invalid. Skipping them
/// would hand the block's child a parent the ledger never applied.
#[tokio::test(flavor = "multi_thread")]
async fn startup_replay_discards_an_undecodable_stored_block() {
    let (h, tip, honest, stored) =
        restarted_with_stored_copy(true, |honest, _| honest.to_vec()).await;
    {
        let mut db = h.node.chain_db.write().await;
        db.remove_volatile_blocks_durable(&[*stored.hash()])
            .unwrap();
        db.add_block(
            *stored.hash(),
            stored.slot(),
            stored.block_number(),
            *stored.prev_hash(),
            vec![0x82, 0x07, 0xff],
        )
        .expect("store the undecodable bytes");
    }
    assert!(
        h.decode(&[0x82, 0x07, 0xff]).is_err(),
        "control: undecodable"
    );
    assert_copy_discarded_at_startup(h, tip, honest, stored).await;
}

/// `reject_stored_block` on a Shelley-era copy whose body does not bind to
/// its header: whatever the ledger said about those bytes says nothing about
/// the block the hash names, so the copy is discarded and the hash is NOT
/// cached invalid.
#[tokio::test(flavor = "multi_thread")]
async fn rejecting_an_unbound_stored_copy_does_not_blacklist_its_hash() {
    let (h, tip, honest, bad) = restarted_with_stored_copy(true, substitute_body).await;
    assert!(bad.era.is_shelley_based() && !super::body_bound_to_header(&bad));
    let cbor = h
        .node
        .chain_db
        .read()
        .await
        .get_block(bad.hash())
        .expect("read")
        .expect("stored");
    h.node
        .reject_stored_block(
            &bad,
            &cbor,
            &dugite_ledger::state::LedgerError::InvalidTransaction("test".into()),
            &point(tip),
            "test: ledger apply failed",
        )
        .await;
    assert!(
        !h.is_marked_invalid(bad.hash()).await,
        "hash not blacklisted"
    );
    assert!(
        !h.node.chain_db.read().await.has_block(bad.hash()),
        "the copy is removed"
    );
    let mut h = h;
    let ok = h.deliver(&honest).await;
    assert_eq!(h.ledger_tip_point().await, point((ok.slot().0, *ok.hash())));
}

/// Startup replay, a stored block that binds to its header and fails the
/// ledger: unlike an unbound copy, it is the block its hash names, so the
/// hash is cached invalid and the chain is kept at its parent.
#[tokio::test(flavor = "multi_thread")]
async fn startup_replay_caches_a_bound_block_that_fails_the_ledger() {
    let (mut h, tip, _honest, stored) =
        restarted_with_stored_copy(true, |_, other| other.to_vec()).await;
    assert!(super::body_bound_to_header(&stored));
    // The input it spends is gone, so the stored block is invalid.
    h.node
        .ledger_state
        .write()
        .await
        .utxo
        .utxo_set
        .remove(&TransactionInput {
            transaction_id: Hash32::from_bytes([0x46; 32]),
            index: 0,
        });
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    h.node.replay_ledger_from_storage(shutdown_rx).await;
    assert_eq!(h.ledger_tip_point().await, point(tip), "ledger stays");
    assert_eq!(h.chain_db_tip_point().await, point(tip), "chain cut back");
    assert!(
        h.is_marked_invalid(stored.hash()).await,
        "a bound block the ledger rejects is cached invalid"
    );
}

/// Startup replay, a stored copy with the wrong era tag (its body binds:
/// the tag is not hashed). The block is empty: a Conway transaction does not
/// decode as Babbage.
#[tokio::test(flavor = "multi_thread")]
async fn startup_replay_discards_a_retagged_copy() {
    let (h, tip, honest, bad) =
        restarted_with_stored_copy(false, |honest, _| retag(honest, 6)).await;
    assert_eq!(bad.era, Era::Babbage);
    assert!(
        super::body_bound_to_header(&bad),
        "the tag is not in the body hash"
    );
    assert_copy_discarded_at_startup(h, tip, honest, bad).await;
}

/// The reviewer's probe: B is rejected (cached invalid), B's child C is
/// stored, then B's honest sibling B' arrives. B' extends the selected chain;
/// chain selection used to answer `StoredAsFork` because the longer
/// candidate C runs through B, and the ledger apply of B' was skipped while
/// the ChainDB tip was B'.
#[tokio::test(flavor = "multi_thread")]
async fn sibling_of_a_rejected_block_applies_beside_the_rejected_blocks_child() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;

    // B: a bound block that fails the ledger.
    let (b_slot, _) = h
        .honest_leader_block(Era::Conway, PV, a.0 + 1, a.0 + 200, 2, a.1)
        .await;
    let b_cbor = forge_with(&mut h, b_slot, 2, a.1, vec![missing_input_spend()]).await;
    let b = h.deliver(&b_cbor).await;
    assert!(h.is_marked_invalid(b.hash()).await, "B is rejected");
    assert_eq!(h.ledger_tip_point().await, point(a));

    // C, B's child: stored, never adopted.
    let (c_slot, c_cbor) = h
        .honest_leader_block(Era::Conway, PV, b_slot + 1, b_slot + 200, 3, *b.hash())
        .await;
    h.deliver(&c_cbor).await;
    assert_eq!(h.ledger_tip_point().await, point(a));

    // B', B's honest sibling.
    let (bp_slot, bp_cbor) = h
        .honest_leader_block(Era::Conway, PV, c_slot + 1, c_slot + 200, 2, a.1)
        .await;
    let bp = h.deliver(&bp_cbor).await;
    assert_eq!(
        h.chain_db_tip_point().await,
        point((bp_slot, *bp.hash())),
        "B' is the ChainDB tip"
    );
    assert_eq!(
        h.ledger_tip_point().await,
        point((bp_slot, *bp.hash())),
        "and the ledger applied it"
    );
}

/// Fork replay meets a substituted copy AFTER a valid prefix block. The prefix
/// block and the substituted block's hash stay usable: neither is cached as
/// invalid, the substituted bytes are gone, and when the honest copy arrives
/// the branch through the prefix is adopted whole.
///
/// Haskell: a body that does not match its header is refused by BlockFetch
/// (`blockMatchesHeader`, `ClientInterface.hs`) and never reaches chain
/// selection, so `cdbInvalid` (`ChainSel.validateCandidate` /
/// `addInvalidBlock`, keyed by header hash on a LEDGER failure only) never
/// holds either hash.
#[tokio::test(flavor = "multi_thread")]
async fn substituted_copy_after_a_valid_prefix_blacklists_neither_block_and_the_honest_branch_is_adopted(
) {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let x = extend(&mut h, a.0 + 1, 2, a.1).await;

    // The competing branch A -> P -> B -> E. P is more than the 5-slot Conway
    // window after X, so it cannot win a tiebreak against X: it is a side fork.
    let (p_slot, p_cbor) = h
        .honest_leader_block(Era::Conway, PV, x.0 + 20, x.0 + 300, 2, a.1)
        .await;
    let p = h.deliver(&p_cbor).await;
    assert_eq!(h.ledger_tip_point().await, point(x), "P is a side fork");
    let (b_slot, b_honest, b_bad) = honest_and_substituted(&mut h, (p_slot, *p.hash()), 3).await;
    let b = h.decode(&b_honest).unwrap();
    let (e_slot, e_cbor) = h
        .honest_leader_block(Era::Conway, PV, b_slot + 1, b_slot + 200, 4, *b.hash())
        .await;
    // B's copy is already stored, as one stored before the live path checked
    // bodies before storage: only fork replay can catch it now.
    let bad_block = h.decode(&b_bad).unwrap();
    h.node
        .chain_db
        .write()
        .await
        .add_block(
            *bad_block.hash(),
            bad_block.slot(),
            bad_block.block_number(),
            *bad_block.prev_hash(),
            b_bad,
        )
        .expect("store the copy");

    // E makes A -> P -> B -> E the longest chain: the switch replays P (valid),
    // then B (body does not bind).
    let e = h.deliver(&e_cbor).await;
    assert!(!h.is_marked_invalid(b.hash()).await, "B is not blacklisted");
    assert!(!h.is_marked_invalid(p.hash()).await, "P is not blacklisted");
    assert!(!h.is_marked_invalid(e.hash()).await, "E is not blacklisted");
    assert!(
        !h.node.chain_db.read().await.has_block(b.hash()),
        "the substituted copy is removed"
    );
    assert!(
        h.node.chain_db.read().await.has_block(p.hash()),
        "the valid prefix block is kept"
    );
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);

    // The honest B arrives: A -> P -> B -> E is adopted whole.
    h.deliver(&b_honest).await;
    assert!(!h.is_marked_invalid(b.hash()).await);
    assert_eq!(
        h.ledger_tip_point().await,
        point((e_slot, *e.hash())),
        "the honest branch is adopted"
    );
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
}

// ---------------------------------------------------------------------------
// The fork-switch replay stops at a block it cannot read
// ---------------------------------------------------------------------------

/// Going on would judge the child of the unreadable block against the state of
/// another block: the honest child would be cached invalid and its sender
/// reported. `copy` is what the store holds under the first block's hash.
async fn assert_fork_replay_stops_at(copy: Option<Vec<u8>>) {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    h.node.consensus.set_strict_verification(true);
    let tip = h.bootstrap(Era::Conway, PV).await;
    let (_, first) = h
        .honest_leader_block(Era::Conway, PV, tip.0 + 1, tip.0 + 200, 2, tip.1)
        .await;
    let first_block = h.decode(&first).unwrap();
    let first_at = (first_block.slot().0, *first_block.hash());
    let (_, child) = h
        .honest_leader_block(
            Era::Conway,
            PV,
            first_at.0 + 1,
            first_at.0 + 200,
            3,
            first_at.1,
        )
        .await;
    let child_block = h.decode(&child).unwrap();
    let child_hash = *child_block.hash();

    let stored = copy.map(|bytes| (&first_block, bytes));
    if let Some((_, bytes)) = &stored {
        assert!(h.decode(bytes).is_err(), "control: undecodable");
    }
    {
        let mut db = h.node.chain_db.write().await;
        for (block, bytes) in stored.into_iter().chain([(&child_block, child.clone())]) {
            db.add_block(
                *block.hash(),
                block.slot(),
                block.block_number(),
                *block.prev_hash(),
                bytes,
            )
            .expect("store the block");
        }
        db.rollback_to_point(&point(tip)).unwrap();
    }
    h.node.stored_block_peers.lock().record(
        &child_hash,
        &child,
        std::net::SocketAddr::from(([127, 0, 0, 1], 3001)),
    );

    h.node
        .apply_fork_switch_plan(
            None,
            tip.1,
            SlotNo(tip.0),
            Vec::new(),
            vec![first_at.1, child_hash],
        )
        .await;

    assert_eq!(h.ledger_tip_point().await, point(tip));
    assert_eq!(h.chain_db_tip_point().await, point(tip));
    assert!(
        !h.is_marked_invalid(&child_hash).await,
        "the child was not judged"
    );
    assert!(!h.is_marked_invalid(&first_at.1).await);
    assert!(
        !h.node.chain_db.read().await.has_block(&first_at.1),
        "the unreadable copy is gone"
    );
    assert!(h.peer_rx.try_recv().is_err(), "nobody is reported");

    // The honest block, fetched again, is adopted.
    h.deliver(&first).await;
    assert_ne!(h.ledger_tip_point().await, point(tip));
    assert!(h.peer_rx.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn fork_replay_stops_at_an_undecodable_stored_block() {
    assert_fork_replay_stops_at(Some(vec![0x82, 0x07, 0xff])).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn fork_replay_stops_at_a_block_missing_from_the_store() {
    assert_fork_replay_stops_at(None).await;
}

/// A Byron block whose stored body is not the one its header's proof commits to
/// ends the replay, and chain selection then runs again: the chain selected
/// before the switch comes back at once, not when another block arrives.
///
/// There is one real Byron chain, so the plan is made up: from block 3 back to
/// block 2, then the bad copy of block 4. The body proof is the first check a
/// Byron block meets, so its parent is not looked at.
#[tokio::test(flavor = "multi_thread")]
async fn fork_replay_reselects_after_a_byron_body_proof_failure() {
    let mut h = super::block_no_tests::preprod_harness().await;
    {
        let ls = h.node.ledger_state.read().await;
        let anchor = ls.clone_without_utxos();
        h.node.ledger_seq.write().await.reset_anchor(anchor);
    }
    let raw = super::block_no_tests::preprod_byron_era();
    let mut chain = Vec::new();
    for cbor in &raw[..4] {
        let block = h.deliver(cbor).await;
        chain.push((block.slot().0, *block.hash()));
    }
    assert_eq!(h.ledger_tip_point().await, point(chain[3]), "control");

    let honest = h.decode(&raw[4]).expect("decodes");
    // The body ends with an empty delegation payload, an empty update payload and
    // `extra`: put one delegation certificate into the first.
    let tail = [0x9f, 0xff, 0x82, 0x80, 0x9f, 0xff, 0x81, 0xa0];
    let (before, end) = raw[4].split_at(raw[4].len() - tail.len());
    assert_eq!(end, tail);
    let mut bad = before.to_vec();
    bad.extend([0x9f, 0x84, 0x00]);
    for _ in 0..3 {
        bad.extend([0x58, 0x40]);
        bad.extend([0x11; 64]);
    }
    bad.push(0xff);
    bad.extend(&tail[2..]);
    let changed = h.decode(&bad).expect("decodes");
    assert_eq!(changed.hash(), honest.hash(), "control: the same header");
    assert!(matches!(
        super::byron_body_proof_check(&changed),
        Some(Err(_))
    ));
    h.node
        .chain_db
        .write()
        .await
        .add_block(
            *honest.hash(),
            honest.slot(),
            honest.block_number(),
            *honest.prev_hash(),
            bad,
        )
        .expect("store the bad copy");

    h.node
        .apply_fork_switch_plan(
            None,
            chain[2].1,
            SlotNo(chain[2].0),
            vec![chain[3].1],
            vec![*honest.hash()],
        )
        .await;

    assert!(
        !h.node.chain_db.read().await.has_block(honest.hash()),
        "control: the bad copy is removed"
    );
    assert!(!h.is_marked_invalid(honest.hash()).await);
    assert_eq!(
        h.ledger_tip_point().await,
        point(chain[3]),
        "the chain selected before the switch is back"
    );
    assert_eq!(h.chain_db_tip_point().await, point(chain[3]));
}
