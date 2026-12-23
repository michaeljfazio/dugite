//! A block read back from the VolatileDB gets the full Praos header check
//! (VRF, leader threshold, KES, opcert) before the ledger applies it, in the
//! startup replay and in the ledger gap bridge.
//!
//! Haskell applies every block it has not applied before with `ApplyVal`, which
//! runs `validateHeader` inside `applyHelper` (ouroboros-consensus 5.4.0.1
//! `Ledger/Extended.hs` L296-302); `initialChainSelection` applies the
//! VolatileDB that way (`ChainSel.hs` L115-258) and `validateCandidate`
//! truncates at the last valid block, records the bad one invalid
//! (L1318-1350). Each bad block below has a body that binds to its header and
//! that the ledger would apply, so only the header check stops it.

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;

use super::body_binding_tests::restarted_with_stored_copy;
use super::connection_lifecycle::PeerFailureKind;
use super::era_tag_tests::Harness;

const PV: u64 = 10;

fn point(p: (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(p.0), p.1)
}

fn server() -> std::net::SocketAddr {
    "127.0.0.1:3778".parse().unwrap()
}

/// `cbor` with the first byte of `needle` (a field of its header) flipped.
fn flip_in(cbor: &[u8], needle: &[u8]) -> Vec<u8> {
    let at = cbor
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("the field is in the block bytes");
    let mut out = cbor.to_vec();
    out[at + needle.len() / 2] ^= 0x01;
    out
}

fn bad_kes(honest: &[u8], h: &Harness) -> Vec<u8> {
    let b = h.decode(honest).unwrap();
    flip_in(honest, &b.header.kes_signature)
}

/// A byte of the VRF proof flipped, and the header signed again with the pool's
/// KES key: the KES signature of a Praos header is judged before its VRF
/// certificate and covers it, so only a signed bad proof reaches the VRF check.
fn bad_vrf(honest: &[u8], h: &Harness) -> Vec<u8> {
    let proof = h.decode(honest).unwrap().header.vrf_result.proof;
    let mut bad = flip_in(honest, &proof);
    let header = h.decode(&bad).unwrap().header;
    assert_eq!(header.operational_cert.hot_vkey, h.creds.kes_vkey);
    let body = dugite_serialization::encode_header_body_for_kes(&header);
    let signature = h.creds.kes_skey.sign(0, &body).expect("kes");
    let at = bad
        .windows(header.kes_signature.len())
        .position(|w| w == header.kes_signature)
        .expect("the signature is in the block bytes");
    bad[at..at + signature.len()].copy_from_slice(&signature);
    bad
}

/// Bytes of a block at the first slot after `after` where the pool is NOT
/// elected: a STRICT node refuses its VRF leader value as over the threshold.
/// (The harness engine is non-strict and tolerates that failure at every slot,
/// so the slot is chosen with `validate_strict`, and the failure must be the
/// leader-threshold check itself, not for example a forecast-range error.)
async fn not_elected(h: &mut Harness, after: u64, block_no: u64, prev: Hash32) -> Vec<u8> {
    for slot in after + 1..after + 400 {
        let cbor = h.forge_at(Era::Conway, PV, slot, block_no, prev).await;
        let block = h.decode(&cbor).unwrap();
        h.node.skip_block_no_check_for_test = true;
        let checked = h.validate_strict(&block).await;
        h.node.skip_block_no_check_for_test = false;
        if let Err(e) = checked {
            let text = e.to_string();
            assert!(
                text.contains("VRF leader eligibility"),
                "slot {slot}: the failure must be the leader threshold, got: {text}"
            );
            return cbor;
        }
    }
    panic!("a slot where the pool is not elected");
}

// ---------------------------------------------------------------------------
// The gap bridge
// ---------------------------------------------------------------------------

/// Store `cbor` as an unapplied VolatileDB block, served by [`server`].
async fn store_unapplied_bytes(h: &mut Harness, cbor: Vec<u8>) -> (u64, Hash32) {
    let block = h.decode(&cbor).expect("decodes");
    assert!(
        super::body_bound_to_header(&block),
        "control: the body binds to the header"
    );
    h.node
        .stored_block_peers
        .lock()
        .record(block.hash(), &cbor, server());
    h.node
        .chain_db
        .write()
        .await
        .add_block(
            *block.hash(),
            block.slot(),
            block.block_number(),
            *block.prev_hash(),
            cbor,
        )
        .expect("store");
    (block.slot().0, *block.hash())
}

/// The error the stored-block check gives `cbor` against the CURRENT ledger
/// state, which must be the block's parent (the bridge and replay call the same
/// function against that state). Lets a negative test say WHY a block is
/// refused, not only that it is.
async fn stored_header_error(h: &Harness, cbor: &[u8]) -> String {
    let block = h.decode(cbor).expect("decodes");
    let ls = h.node.ledger_state.read().await;
    match h.node.validate_stored_header(&ls, &block, false) {
        Ok(()) => panic!("the block's header must be refused"),
        Err(e) => e.to_string(),
    }
}

/// [`stored_header_error`] contains `fragment`.
async fn assert_refused_because(h: &Harness, cbor: &[u8], fragment: &str) {
    let e = stored_header_error(h, cbor).await;
    assert!(e.contains(fragment), "expected `{fragment}`, got: {e}");
}

async fn harness() -> (Harness, (u64, Hash32)) {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    (h, tip)
}

/// What the bridge must leave after a stored block that is refused: the ledger
/// and chain stay at the parent, the hash is invalid, and nothing was applied.
async fn assert_bridge_refused(h: &mut Harness, tip: (u64, Hash32), bad: (u64, Hash32)) {
    let reached = h.node.handle_ledger_rollback(&point(bad)).await;
    assert!(!reached, "the rollback target was not reached");
    assert_eq!(
        h.ledger_tip_point().await,
        point(tip),
        "a block with a bad header must not reach the ledger"
    );
    assert_eq!(h.node.ledger_seq.read().await.tip_point(), point(tip));
    assert!(h.is_marked_invalid(&bad.1).await, "cached invalid");
    assert_eq!(h.chain_db_tip_point().await, point(tip), "chain truncated");
}

/// [`assert_bridge_refused`] for a bad header, whose server is reported.
async fn assert_bridge_rejected(h: &mut Harness, tip: (u64, Hash32), bad: (u64, Hash32)) {
    assert_bridge_refused(h, tip, bad).await;
    let (peer, kind) = h.peer_rx.try_recv().expect("the serving peer is reported");
    assert_eq!(
        (peer, kind),
        (
            server(),
            PeerFailureKind::ProtocolFault(super::peer_connection::ConnectionNumber::NONE)
        )
    );
}

/// An honest block stored on top of `parent` at a slot where the pool leads.
async fn honest_on(h: &mut Harness, parent: (u64, Hash32), block_no: u64) -> Vec<u8> {
    h.honest_leader_block(
        Era::Conway,
        PV,
        parent.0 + 1,
        parent.0 + 200,
        block_no,
        parent.1,
    )
    .await
    .1
}

#[tokio::test(flavor = "multi_thread")]
async fn bridge_rejects_a_stored_block_with_a_bad_kes_signature() {
    let (mut h, tip) = harness().await;
    let honest = honest_on(&mut h, tip, 2).await;
    let bad = bad_kes(&honest, &h);
    assert_refused_because(&h, &bad, "KES").await;
    let bad = store_unapplied_bytes(&mut h, bad).await;
    assert_bridge_rejected(&mut h, tip, bad).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn bridge_rejects_a_stored_block_with_a_bad_vrf_proof() {
    let (mut h, tip) = harness().await;
    let honest = honest_on(&mut h, tip, 2).await;
    let bad = bad_vrf(&honest, &h);
    assert_refused_because(&h, &bad, "VRF").await;
    let bad = store_unapplied_bytes(&mut h, bad).await;
    assert_bridge_rejected(&mut h, tip, bad).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn bridge_rejects_a_stored_block_from_a_slot_the_pool_did_not_lead() {
    let (mut h, tip) = harness().await;
    let bad = not_elected(&mut h, tip.0, 2, tip.1).await;
    assert_refused_because(&h, &bad, "VRF leader eligibility").await;
    let bad = store_unapplied_bytes(&mut h, bad).await;
    assert_bridge_rejected(&mut h, tip, bad).await;
}

/// The counter `m` comes from the ledger state at the block's parent (Haskell's
/// `csCounters`): a pool whose parent state already holds a higher counter than
/// the block carries is refused (`CounterTooSmallOCERT`), though the consensus
/// engine's own map has never seen that counter.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_takes_the_opcert_counter_from_the_parent_ledger_state() {
    let (mut h, tip) = harness().await;
    let honest = honest_on(&mut h, tip, 2).await;
    let block = h.decode(&honest).unwrap();
    let pool = dugite_primitives::hash::blake2b_224(&block.header.issuer_vkey);
    h.node
        .ledger_state
        .write()
        .await
        .consensus
        .opcert_counters
        .insert(pool, block.header.operational_cert.sequence_number + 5);
    assert_refused_because(&h, &honest, "sequence number regression").await;
    let bad = store_unapplied_bytes(&mut h, honest).await;
    assert_bridge_rejected(&mut h, tip, bad).await;
}

/// The valid prefix is applied, the bad block and what follows are not.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_applies_the_valid_prefix_then_rejects_the_bad_header() {
    let (mut h, tip) = harness().await;
    let honest2 = honest_on(&mut h, tip, 2).await;
    let good = store_unapplied_bytes(&mut h, honest2).await;
    let honest3 = honest_on(&mut h, good, 3).await;
    let bad_bytes = bad_kes(&honest3, &h);
    let bad = store_unapplied_bytes(&mut h, bad_bytes).await;

    let reached = h.node.handle_ledger_rollback(&point(bad)).await;

    assert!(!reached);
    assert_eq!(h.ledger_tip_point().await, point(good));
    assert!(h.is_marked_invalid(&bad.1).await);
    assert_eq!(h.chain_db_tip_point().await, point(good));
}

/// Happy path: honest stored blocks with the pool's counter at its current
/// value are bridged, and the counter the ledger holds afterwards is the
/// block's (the ChainDepState update is the ledger apply's).
#[tokio::test(flavor = "multi_thread")]
async fn bridge_applies_honest_stored_blocks_and_records_their_counter() {
    let (mut h, tip) = harness().await;
    let honest2 = honest_on(&mut h, tip, 2).await;
    let b2 = store_unapplied_bytes(&mut h, honest2.clone()).await;
    let honest3 = honest_on(&mut h, b2, 3).await;
    let b3 = store_unapplied_bytes(&mut h, honest3).await;
    let block = h.decode(&honest2).unwrap();
    let pool = dugite_primitives::hash::blake2b_224(&block.header.issuer_vkey);

    assert!(h.node.handle_ledger_rollback(&point(b3)).await);

    assert_eq!(h.ledger_tip_point().await, point(b3));
    assert_eq!(
        h.node
            .ledger_state
            .read()
            .await
            .consensus
            .opcert_counters
            .get(&pool),
        Some(&block.header.operational_cert.sequence_number)
    );
    assert!(h.peer_rx.try_recv().is_err(), "no one is punished");
    assert!(!h.is_marked_invalid(&b3.1).await);
}

// ---------------------------------------------------------------------------
// The startup replay
// ---------------------------------------------------------------------------

/// What the replay must leave after a stored block with a bad header: the
/// ledger and chain stay at the parent, the hash is invalid, and the honest
/// block then applies.
async fn assert_replay_rejected(
    mut h: Harness,
    tip: (u64, Hash32),
    honest: Vec<u8>,
    bad: dugite_primitives::block::Block,
) {
    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    h.node.replay_ledger_from_storage(shutdown_rx).await;

    assert_eq!(h.ledger_tip_point().await, point(tip), "ledger stays");
    assert_eq!(h.chain_db_tip_point().await, point(tip), "chain cut back");
    assert!(h.is_marked_invalid(bad.hash()).await, "its hash is invalid");

    let ok = h.deliver(&honest).await;
    assert_eq!(h.ledger_tip_point().await, point((ok.slot().0, *ok.hash())));
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_replay_refuses_a_stored_block_with_a_bad_kes_signature() {
    // The harness is rebuilt below; the field is read off the honest bytes.
    let probe = Harness::new(PV).await;
    let (h, tip, honest, bad) =
        restarted_with_stored_copy(false, |honest, _| bad_kes(honest, &probe)).await;
    assert_replay_rejected(h, tip, honest, bad).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_replay_refuses_a_stored_block_with_a_bad_vrf_proof() {
    let probe = Harness::new(PV).await;
    let (h, tip, honest, bad) =
        restarted_with_stored_copy(false, |honest, _| bad_vrf(honest, &probe)).await;
    assert_replay_rejected(h, tip, honest, bad).await;
}

/// The consensus engine is not strict during the startup replay (initial sync
/// mode); the stored-block check is strict regardless.
#[tokio::test(flavor = "multi_thread")]
async fn startup_replay_check_is_strict_though_the_engine_is_not() {
    let probe = Harness::new(PV).await;
    let (h, tip, honest, bad) =
        restarted_with_stored_copy(false, |honest, _| bad_kes(honest, &probe)).await;
    assert!(
        !h.node.consensus.strict_verification(),
        "control: the engine is non-strict while replaying"
    );
    assert_replay_rejected(h, tip, honest, bad).await;
}

/// Happy path: a restart over a real valid volatile chain keeps every block and
/// caches nothing as invalid.
#[tokio::test(flavor = "multi_thread")]
async fn startup_replay_keeps_an_honest_stored_chain() {
    let (mut h, tip, honest, stored) =
        restarted_with_stored_copy(false, |honest, _| honest.to_vec()).await;
    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    h.node.replay_ledger_from_storage(shutdown_rx).await;

    assert_eq!(
        h.ledger_tip_point().await,
        point((stored.slot().0, *stored.hash())),
        "the stored block applies (parent {tip:?}, honest {} bytes)",
        honest.len()
    );
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
    assert!(!h.is_marked_invalid(stored.hash()).await);
}

/// The counter comes from the ledger state at the parent: a ledger that holds
/// a higher counter for the pool than the stored blocks carry refuses the FIRST
/// stored block, the chain is cut back to the ledger tip, that block is cached
/// invalid, and the refusal is a header failure.
#[tokio::test(flavor = "multi_thread")]
async fn startup_replay_takes_the_opcert_counter_from_the_ledger_state() {
    let (mut h, tip, _honest, stored) =
        restarted_with_stored_copy(false, |honest, _| honest.to_vec()).await;
    let pool = dugite_primitives::hash::blake2b_224(&stored.header.issuer_vkey);
    let (ledger_tip, first) = {
        let mut ls = h.node.ledger_state.write().await;
        ls.consensus
            .opcert_counters
            .insert(pool, stored.header.operational_cert.sequence_number + 5);
        let tip = ls.tip.point.clone();
        let db = h.node.chain_db.read().await;
        let (slot, hash, _) = db
            .get_next_block_after_point(tip.slot().unwrap(), tip.hash().unwrap())
            .expect("read")
            .expect("a stored successor");
        (tip, (slot.0, hash))
    };
    assert_ne!(point(first), point((stored.slot().0, *stored.hash())));
    let failures = h.header_failures();

    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    h.node.replay_ledger_from_storage(shutdown_rx).await;

    assert_eq!(h.ledger_tip_point().await, ledger_tip, "nothing applied");
    assert_eq!(h.chain_db_tip_point().await, ledger_tip, "chain cut back");
    assert!(
        h.is_marked_invalid(&first.1).await,
        "the first stored block is the one refused"
    );
    assert_eq!(h.header_failures(), failures + 1, "a header failure");
    let _ = tip;
}

/// The UTxO store is not known to be at the ledger tip: no stored block can be judged,
/// so none is applied. The node halts.
#[tokio::test(flavor = "multi_thread")]
async fn startup_replay_halts_on_an_unpaired_store() {
    let (mut h, tip, _honest, stored) =
        restarted_with_stored_copy(false, |honest, _| honest.to_vec()).await;
    let _ = tip;
    let before = h.ledger_tip_point().await;
    unpair(&h).await;
    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    h.node.replay_ledger_from_storage(shutdown_rx).await;
    let halted = h.node.ledger_halted().expect("halted");
    assert!(halted.contains("not known to hold"), "{halted}");
    assert_eq!(h.ledger_tip_point().await, before, "nothing applied");
    assert!(!h.is_marked_invalid(stored.hash()).await, "nothing judged");
}

// ---------------------------------------------------------------------------
// The counters are the chain's, not the engine's
// ---------------------------------------------------------------------------

/// A snapshot persists the ledger's counters as they are: they were once
/// overwritten from the engine's map, which is stale.
#[tokio::test(flavor = "multi_thread")]
async fn a_ledger_snapshot_keeps_the_chains_opcert_counters() {
    let (h, tip) = harness().await;
    let _ = tip;
    let pool = h.creds.pool_id;
    h.node
        .ledger_state
        .write()
        .await
        .consensus
        .opcert_counters
        .insert(pool, 7);
    h.node.save_ledger_snapshot().await;
    assert_eq!(
        h.node
            .ledger_state
            .read()
            .await
            .consensus
            .opcert_counters
            .get(&pool),
        Some(&7)
    );
}

/// A pool rotates its opcert twice. The first rotation reaches the ledger by
/// the gap bridge (which never touches the engine), a snapshot is saved, and
/// the pool's next block carries the second rotation. The counter that block is
/// judged against is the chain's (1), so n = 2 is `m + 1` and the block applies.
/// With the engine's map (empty here) as the counter, 2 > 0 + 1 is an
/// over-increment and the honest block is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_rotation_after_a_bridged_first_is_accepted() {
    let (mut h, tip) = harness().await;
    // A live node is strict (set once the startup replay is over).
    h.node.consensus.set_strict_verification(true);
    h.creds = super::era_tag_tests::pool_credentials_with_counter(1).0;
    let honest2 = honest_on(&mut h, tip, 2).await;
    let b2 = store_unapplied_bytes(&mut h, honest2).await;
    assert!(h.node.handle_ledger_rollback(&point(b2)).await);
    h.node.save_ledger_snapshot().await;

    h.creds = super::era_tag_tests::pool_credentials_with_counter(2).0;
    let honest3 = honest_on(&mut h, b2, 3).await;
    // `honest_on` ran the live check, which in the old engine-recording form warms
    // the engine's map with this very counter. A forged or bridged block never
    // does, so drop what the search left.
    h.node.consensus.set_opcert_counters(Default::default());
    let b3 = h.deliver(&honest3).await;

    assert_eq!(
        h.ledger_tip_point().await,
        point((b3.slot().0, *b3.hash())),
        "the honest block applies"
    );
    assert!(!h.is_marked_invalid(b3.hash()).await);
}

/// Counters of an abandoned fork do not survive the switch: a block whose
/// opcert carries the counter the pool had before the abandoned fork's rotation
/// is accepted on the new chain. With the engine's map, which is never rolled
/// back, the abandoned block's counter 1 makes the honest counter 0 a
/// regression.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_switch_forgets_the_abandoned_forks_opcert_counter() {
    let (mut h, tip) = harness().await;
    // A live node is strict (set once the startup replay is over).
    h.node.consensus.set_strict_verification(true);
    // The harness seeds its stake snapshot after `Node::new`, so the LedgerSeq's
    // anchor lacks it and a rollback would rebuild a ledger without the pool.
    // Re-anchor on the seeded state at the bootstrap tip.
    {
        let ls = h.node.ledger_state.read().await;
        h.node
            .ledger_seq
            .write()
            .await
            .reset_anchor(ls.clone_without_utxos());
    }
    // The abandoned fork: one block carrying counter 1, applied live.
    h.creds = super::era_tag_tests::pool_credentials_with_counter(1).0;
    let x = honest_on(&mut h, tip, 2).await;
    let x = h.deliver(&x).await;
    let pool = h.creds.pool_id;
    assert_eq!(
        h.node
            .ledger_state
            .read()
            .await
            .consensus
            .opcert_counters
            .get(&pool),
        Some(&1)
    );
    // The winning fork: two blocks with counter 0 on the same parent. The
    // harness picks their slots against the ledger it has, whose tip is X
    // (counter 1), so the counter is put back to the parent's 0 while it
    // searches and restored for the delivery.
    let set_counter = |h: &Harness, n: u64| {
        let ls = h.node.ledger_state.clone();
        async move {
            ls.write().await.consensus.opcert_counters.insert(pool, n);
        }
    };
    h.creds = super::era_tag_tests::pool_credentials_with_counter(0).0;
    set_counter(&h, 0).await;
    let (_, y_bytes) = h
        .honest_leader_block(Era::Conway, PV, x.slot().0 + 1, x.slot().0 + 200, 2, tip.1)
        .await;
    let y_block = h.decode(&y_bytes).unwrap();
    let y = (y_block.slot().0, *y_block.hash());
    let y2_bytes = honest_on(&mut h, y, 3).await;
    set_counter(&h, 1).await;
    // The engine, which is never rolled back, has seen the abandoned fork's
    // counter 1 (the old live check recorded it there); the chain has not.
    h.node
        .consensus
        .set_opcert_counters(std::collections::HashMap::from([(pool, 1)]));
    h.deliver(&y_bytes).await;
    let y2 = h.deliver(&y2_bytes).await;

    assert_eq!(
        h.ledger_tip_point().await,
        point((y2.slot().0, *y2.hash())),
        "the longer fork is adopted"
    );
    assert_eq!(
        h.node
            .ledger_state
            .read()
            .await
            .consensus
            .opcert_counters
            .get(&pool),
        Some(&0),
        "the abandoned fork's counter is gone with its block"
    );
}

// ---------------------------------------------------------------------------
// Counter bounds, an epoch boundary, an unpaired store, in the bridge
// ---------------------------------------------------------------------------

/// Praos' upper bound (`CounterOverIncrementedOCERT`, `Protocol/Praos.hs`
/// L653): n = m + 1 is accepted, n = m + 2 is refused.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_refuses_an_opcert_over_increment_and_accepts_the_next_counter() {
    let (mut h, tip) = harness().await;
    let pool = h.creds.pool_id;
    h.node
        .ledger_state
        .write()
        .await
        .consensus
        .opcert_counters
        .insert(pool, 4);

    h.creds = super::era_tag_tests::pool_credentials_with_counter(6).0;
    let over = honest_on(&mut h, tip, 2).await;
    assert_refused_because(&h, &over, "over-incremented").await;
    let over = store_unapplied_bytes(&mut h, over).await;
    assert_bridge_rejected(&mut h, tip, over).await;

    h.creds = super::era_tag_tests::pool_credentials_with_counter(5).0;
    let next = h
        .honest_leader_block(Era::Conway, PV, over.0 + 1, over.0 + 200, 2, tip.1)
        .await
        .1;
    let next = store_unapplied_bytes(&mut h, next).await;
    assert!(h.node.handle_ledger_rollback(&point(next)).await);
    assert_eq!(h.ledger_tip_point().await, point(next));
}

/// The bridged span crosses an epoch boundary: the first block is in epoch 1,
/// judged by the pre-rotation `mark` distribution, the second by the rotated
/// `set`.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_validates_headers_across_an_epoch_boundary() {
    let (mut h, tip) = harness().await;
    let epoch_start = super::era_tag_tests::EPOCH_LENGTH;
    assert!(tip.0 < epoch_start);
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, PV, epoch_start, epoch_start + 50, 2, tip.1)
        .await;
    assert!(slot >= epoch_start);
    let b2 = store_unapplied_bytes(&mut h, cbor).await;
    let honest3 = honest_on(&mut h, b2, 3).await;
    let b3 = store_unapplied_bytes(&mut h, honest3).await;

    assert!(h.node.handle_ledger_rollback(&point(b3)).await);
    assert_eq!(h.ledger_tip_point().await, point(b3));
    assert_eq!(h.ledger_epoch().await, 1, "the span crossed the boundary");
    assert!(!h.is_marked_invalid(&b3.1).await);
}

async fn unpair(h: &Harness) {
    let mut ls = h.node.ledger_state.write().await;
    ls.utxo.utxo_set.set_store_paired(false);
}

/// The same in the bridge.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_halts_on_an_unpaired_store() {
    let (mut h, tip) = harness().await;
    unpair(&h).await;
    let honest = honest_on(&mut h, tip, 2).await;
    let b2 = store_unapplied_bytes(&mut h, honest).await;
    assert!(!h.node.handle_ledger_rollback(&point(b2)).await);
    let halted = h.node.ledger_halted().expect("halted");
    assert!(halted.contains("not known to hold"), "{halted}");
    assert_eq!(h.ledger_tip_point().await, point(tip), "nothing applied");
    assert!(!h.is_marked_invalid(&b2.1).await, "nothing judged");
}

// ---------------------------------------------------------------------------
// The background snapshot path persists the chain's counters
// ---------------------------------------------------------------------------

/// `try_snapshot_async` (the apply path's snapshot) hands the state to the
/// snapshot worker; read the file back from disk: the counters are the
/// ledger's, not the engine's (here empty).
#[tokio::test(flavor = "multi_thread")]
async fn a_background_snapshot_persists_the_chains_opcert_counters() {
    let (mut h, _tip) = harness().await;
    let pool = h.creds.pool_id;
    h.node
        .ledger_state
        .write()
        .await
        .consensus
        .opcert_counters
        .insert(pool, 7);
    let (tx, worker) = super::snapshot_worker::spawn_snapshot_worker(
        h.node.database_path.clone(),
        2,
        h.node.metrics.clone(),
    );
    h.node.snapshot_tx = Some(tx);
    assert_eq!(
        h.node.try_snapshot_async().await,
        super::snapshot_worker::SnapshotEnqueue::Enqueued
    );
    // Dropping the only sender lets the worker drain and exit.
    h.node.snapshot_tx = None;
    tokio::time::timeout(std::time::Duration::from_secs(30), worker)
        .await
        .expect("worker exits")
        .expect("worker ran");

    let on_disk = dugite_ledger::LedgerState::load_snapshot(
        &h.node.database_path.join("ledger-snapshot.bin"),
    )
    .expect("the snapshot reloads from disk");
    assert_eq!(on_disk.consensus.opcert_counters.get(&pool), Some(&7));
}

// ---------------------------------------------------------------------------
// The startup replay's tip guard and its trusted-catchup block-number check
// ---------------------------------------------------------------------------

/// Set in the child process [`run_in_trusted_catchup_child`] starts.
const TRUSTED_CATCHUP_CHILD: &str = "DUGITE_STORED_HEADER_TESTS_TRUSTED_CATCHUP_CHILD";

/// `DUGITE_TRUSTED_CATCHUP` is read from the process environment (and cached in
/// a process-wide `OnceLock` by `trusted_catchup_enabled`), so a test that sets
/// it with `set_var` turns header checking off for every later or concurrent
/// test in the same process. Under `cargo test` (and so `cargo llvm-cov`) all of
/// a binary's tests share one process, and the startup-replay tests in this file
/// then saw their bad blocks applied; nextest hid that by running each test in
/// its own process. So a trusted-catchup test runs its body in a child process
/// of this test binary, the only process with the variable set.
///
/// `test` is its path under `node`.
///
/// Returns `true` in the child, which then runs the body. In the parent it runs
/// the child, requires that exactly this one test ran and passed there, and
/// returns `false`.
pub(super) fn run_in_trusted_catchup_child(test: &str) -> bool {
    if std::env::var_os(TRUSTED_CATCHUP_CHILD).is_some() {
        assert_eq!(
            std::env::var("DUGITE_TRUSTED_CATCHUP").as_deref(),
            Ok("1"),
            "the child runs with trusted catchup on"
        );
        return true;
    }
    let name = format!("node::{test}");
    let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([name.as_str(), "--exact", "--test-threads=1"])
        .env(TRUSTED_CATCHUP_CHILD, "1")
        .env("DUGITE_TRUSTED_CATCHUP", "1")
        .output()
        .expect("start the child test process");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("test result: ok. 1 passed;"),
        "`{name}` must run and pass in the child ({}):\n{stdout}\n{stderr}",
        out.status
    );
    false
}

/// `DUGITE_TRUSTED_CATCHUP` is about the blocks peers send. A stored block is judged
/// in full whatever it says: here its header's crypto and its body, in the startup
/// replay and in the gap bridge.
#[tokio::test(flavor = "multi_thread")]
async fn trusted_catchup_does_not_excuse_a_stored_block() {
    if !run_in_trusted_catchup_child(
        "stored_header_tests::trusted_catchup_does_not_excuse_a_stored_block",
    ) {
        return;
    }
    let probe = Harness::new(PV).await;
    let (h, tip, honest, bad) =
        restarted_with_stored_copy(false, |honest, _| bad_kes(honest, &probe)).await;
    assert_replay_rejected(h, tip, honest, bad).await;

    let spend = super::body_binding_tests::missing_input_spend;
    let (mut h, tip, honest, stored) =
        restarted_with_stored_copy(false, |honest, _| honest.to_vec()).await;
    let position = stored.block_number().0 + 1;
    let slot = stored.slot().0;
    let bad =
        super::body_binding_tests::forge_with(&mut h, slot, position, tip.1, vec![spend()]).await;
    let block = h.decode(&bad).expect("decodes");
    {
        let mut db = h.node.chain_db.write().await;
        db.remove_volatile_blocks_durable(&[*stored.hash()])
            .unwrap();
        let (hash, prev) = (*block.hash(), *block.prev_hash());
        db.add_block(hash, block.slot(), block.block_number(), prev, bad)
            .expect("store");
    }
    assert_replay_rejected(h, tip, honest, block).await;

    let (mut h, tip) = harness().await;
    let honest = honest_on(&mut h, tip, 2).await;
    let kes = bad_kes(&honest, &h);
    let bad = store_unapplied_bytes(&mut h, kes).await;
    assert_bridge_rejected(&mut h, tip, bad).await;

    let (mut h, tip) = harness().await;
    let honest = honest_on(&mut h, tip, 2).await;
    let slot = h.decode(&honest).unwrap().slot().0;
    let bad = super::body_binding_tests::forge_with(&mut h, slot, 2, tip.1, vec![spend()]).await;
    let block = h.decode(&bad).expect("decodes");
    let bad = store_unapplied_bytes(&mut h, bad).await;
    assert_bridge_refused(&mut h, tip, bad).await;
    super::deferred_phase2_tests::assert_forgiven_once(&mut h, server(), &block).await;
}

/// Nor is a stored block with an inflated number excused.
#[tokio::test(flavor = "multi_thread")]
async fn trusted_catchup_replay_still_refuses_an_inflated_block_number() {
    if !run_in_trusted_catchup_child(
        "stored_header_tests::trusted_catchup_replay_still_refuses_an_inflated_block_number",
    ) {
        return;
    }
    let (mut h, tip, _honest, stored) =
        restarted_with_stored_copy(false, |honest, _| honest.to_vec()).await;
    let inflated_position = stored.block_number().0 + 1 + 5;
    let bad_cbor = h
        .forge_at(
            Era::Conway,
            PV,
            stored.slot().0,
            inflated_position,
            *stored.prev_hash(),
        )
        .await;
    let bad = h.decode(&bad_cbor).expect("decodes");
    {
        let mut db = h.node.chain_db.write().await;
        db.remove_volatile_blocks_durable(&[*stored.hash()])
            .unwrap();
        db.add_block(
            *bad.hash(),
            bad.slot(),
            bad.block_number(),
            *bad.prev_hash(),
            bad_cbor,
        )
        .expect("store the inflated block");
    }
    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    h.node.replay_ledger_from_storage(shutdown_rx).await;

    assert!(h.is_marked_invalid(bad.hash()).await, "refused");
    assert_ne!(
        h.ledger_tip_point().await,
        point((bad.slot().0, *bad.hash())),
        "not applied"
    );
    let _ = tip;
}

/// Nor does `DUGITE_TRUSTED_CATCHUP` opt out of the checkpoints, in the startup
/// replay and in the gap bridge.
#[tokio::test(flavor = "multi_thread")]
async fn trusted_catchup_still_holds_stored_blocks_to_the_checkpoints() {
    if !run_in_trusted_catchup_child(
        "stored_header_tests::trusted_catchup_still_holds_stored_blocks_to_the_checkpoints",
    ) {
        return;
    }
    let other = Hash32::from_bytes([0xcc; 32]);
    let (mut h, _tip, _honest, stored) =
        restarted_with_stored_copy(false, |honest, _| honest.to_vec()).await;
    h.node
        .consensus
        .set_checkpoints([(stored.block_number().0, other)].into_iter().collect());
    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    h.node.replay_ledger_from_storage(shutdown_rx).await;
    assert!(h.is_marked_invalid(stored.hash()).await, "startup replay");
    assert_ne!(
        h.ledger_tip_point().await,
        point((stored.slot().0, *stored.hash()))
    );

    let (mut h, tip) = harness().await;
    let honest = honest_on(&mut h, tip, 2).await;
    let bad = store_unapplied_bytes(&mut h, honest).await;
    h.node
        .consensus
        .set_checkpoints([(1, other)].into_iter().collect());
    assert_bridge_rejected(&mut h, tip, bad).await;
}

/// The replay stops at a stored copy it discards. The block after that copy does not
/// extend the ledger tip then and must not be refused: judged against the wrong parent
/// state its honest hash would be blacklisted.
#[tokio::test(flavor = "multi_thread")]
async fn replay_stops_without_refusing_a_block_that_does_not_extend_the_ledger_tip() {
    let (mut h, _tip, _honest, retagged) =
        restarted_with_stored_copy(false, |honest, _| super::era_tag_tests::retag(honest, 6)).await;
    // An honest child of the retagged copy, stored after it.
    let child_cbor = h
        .forge_at(
            Era::Conway,
            PV,
            retagged.slot().0 + 1,
            retagged.block_number().0 + 2,
            *retagged.hash(),
        )
        .await;
    let child = h.decode(&child_cbor).expect("decodes");
    h.node
        .chain_db
        .write()
        .await
        .add_block(
            *child.hash(),
            child.slot(),
            child.block_number(),
            *child.prev_hash(),
            child_cbor,
        )
        .expect("store the child");

    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    h.node.replay_ledger_from_storage(shutdown_rx).await;

    assert!(
        !h.is_marked_invalid(child.hash()).await,
        "a block judged against the wrong parent must not be blacklisted"
    );
    assert!(
        h.node.chain_db.read().await.has_block(child.hash()),
        "and its copy stays"
    );
}

// ---------------------------------------------------------------------------
// The fork-switch replay reports the sender
// ---------------------------------------------------------------------------

/// A block stored as a side fork is first judged when a later block makes its
/// branch win. A bad header found there is reported to the peer that delivered
/// it and to the one whose block started the switch, not to the one that offered
/// the same block again.
async fn assert_fork_replay_reports_the_sender(spoil: fn(&[u8], &Harness) -> Vec<u8>) {
    let (mut h, tip) = harness().await;
    h.node.consensus.set_strict_verification(true);
    // A rollback rebuilds the ledger from the LedgerSeq anchor, which lacks the
    // stake the harness seeded after `Node::new`.
    {
        let ls = h.node.ledger_state.read().await;
        let anchor = ls.clone_without_utxos();
        h.node.ledger_seq.write().await.reset_anchor(anchor);
    }
    let peer = |port: u16| std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let (sender, repeater, extender) = (peer(4001), peer(4002), peer(4003));

    // The branch's first block, honest but for the spoilt field.
    let honest = honest_on(&mut h, tip, 2).await;
    let bad = spoil(&honest, &h);
    let bad_block = h.decode(&bad).unwrap();
    let refused = h.validate_strict(&bad_block).await;
    assert!(refused.is_err(), "control: the header is bad");
    let control = h.decode(&honest).unwrap();
    h.validate_strict(&control)
        .await
        .expect("control: without the spoilt field it is good");

    // The selected chain, one block longer than the branch so far.
    let mut x = (bad_block.slot().0, tip.1);
    for block_no in [2, 3] {
        let (_, cbor) = h
            .honest_leader_block(Era::Conway, PV, x.0 + 1, x.0 + 200, block_no, x.1)
            .await;
        let block = h.deliver(&cbor).await;
        x = (block.slot().0, *block.hash());
        assert_eq!(h.ledger_tip_point().await, point(x), "control: X applied");
    }
    let x = point(x);

    h.deliver_from(sender, &bad).await;
    h.deliver_from(repeater, &bad).await;
    assert!(
        h.node.chain_db.read().await.has_block(bad_block.hash()),
        "control: stored as a side fork"
    );
    assert!(
        h.peer_rx.try_recv().is_err(),
        "control: nothing judged it yet"
    );

    // Two more blocks make the branch the longer one, whatever a tie decides.
    let mut parent = (bad_block.slot().0, *bad_block.hash());
    for block_no in [3, 4] {
        let cbor = h
            .forge_at(Era::Conway, PV, parent.0 + 1, block_no, parent.1)
            .await;
        let block = h.deliver_from(extender, &cbor).await;
        parent = (block.slot().0, *block.hash());
    }

    assert!(h.is_marked_invalid(bad_block.hash()).await);
    assert_eq!(h.ledger_tip_point().await, x, "the good chain is kept");
    assert_eq!(h.chain_db_tip_point().await, x);
    assert_eq!(
        h.peer_rx.try_recv().ok(),
        Some((
            sender,
            PeerFailureKind::ProtocolFault(super::peer_connection::ConnectionNumber::NONE)
        )),
        "the peer that delivered the bad header is reported"
    );
    assert_eq!(
        h.peer_rx.try_recv().ok(),
        Some((
            extender,
            PeerFailureKind::ProtocolFault(super::peer_connection::ConnectionNumber::NONE)
        )),
        "and the peer whose block made that chain win"
    );
    assert!(h.peer_rx.try_recv().is_err(), "and nobody else");
}

#[tokio::test(flavor = "multi_thread")]
async fn fork_replay_reports_the_sender_of_a_bad_kes_signature() {
    assert_fork_replay_reports_the_sender(bad_kes).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn fork_replay_reports_the_sender_of_a_bad_vrf_proof() {
    assert_fork_replay_reports_the_sender(bad_vrf).await;
}

/// A block whose header is good and whose body the ledger refuses is cached as
/// invalid, but its sender is not reported: with diffusion pipelining an honest
/// relay passes a block on before it has checked the body. No block started this
/// switch, so nobody else is either.
#[tokio::test(flavor = "multi_thread")]
async fn fork_replay_does_not_report_the_sender_of_a_bad_body() {
    let (mut h, tip) = harness().await;
    h.node.consensus.set_strict_verification(true);
    let honest = honest_on(&mut h, tip, 2).await;
    let slot = h.decode(&honest).unwrap().slot().0;
    let spend = super::body_binding_tests::missing_input_spend();
    let bad = super::body_binding_tests::forge_with(&mut h, slot, 2, tip.1, vec![spend]).await;
    let block = h.decode(&bad).unwrap();
    h.validate_strict(&block)
        .await
        .expect("control: the header is good");
    {
        let mut db = h.node.chain_db.write().await;
        db.add_block(
            *block.hash(),
            block.slot(),
            block.block_number(),
            *block.prev_hash(),
            bad.clone(),
        )
        .expect("store the block");
        db.rollback_to_point(&point(tip)).unwrap();
    }
    h.node
        .stored_block_peers
        .lock()
        .record(block.hash(), &bad, server());

    h.node
        .apply_fork_switch_plan(None, tip.1, SlotNo(tip.0), Vec::new(), vec![*block.hash()])
        .await;

    assert!(
        h.is_marked_invalid(block.hash()).await,
        "control: the ledger refused it"
    );
    assert_eq!(h.ledger_tip_point().await, point(tip));
    assert!(h.peer_rx.try_recv().is_err(), "the sender is not reported");
}
