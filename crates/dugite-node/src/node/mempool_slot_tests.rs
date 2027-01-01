//! The mempool judges at the slot after the tip's, as `tickLedgerState` does (ouroboros-consensus
//! 5.5.0.0 `Mempool/Impl/Common.hs` L338-357), on every path that judges a tx. The validity
//! interval is half open (cardano-ledger `Allegra/Scripts.hs` L528-533).

use super::body_binding_tests::point;
use super::era_tag_tests::Harness;
use super::forge_snapshot::mempool_slot;
use super::mempool_capacity_tests::{
    fixture, ledger_with_funds, params, tx_bytes_until, Shape, CONWAY,
};
use super::startup_replay_tests::{extend, output_to, spender};
use crate::node::serve::LedgerTxValidator;
use dugite_network::TxValidator;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{ExUnits, Transaction, TransactionInput, VKeyWitness};
use dugite_primitives::value::Lovelace;

const COIN: u64 = 10_000_000;
const FEE: u64 = 400_000;

/// With the tip at `t`: the bounds `(invalid_before, invalid_hereafter)`, and whether
/// cardano-node's mempool takes the tx.
fn cases(t: u64) -> [(Option<u64>, Option<u64>, bool); 7] {
    [
        (None, None, true),
        (None, Some(t), false),
        (None, Some(t + 1), false),
        (None, Some(t + 2), true),
        (Some(t), None, true),
        (Some(t + 1), None, true),
        (Some(t + 2), None, false),
    ]
}

fn funding(n: usize) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([0x60 + n as u8; 32]),
        index: 0,
    }
}

/// The bytes of a signed tx of `era`, in that era's own encoding: Babbage's decoder refuses the
/// set tag that Conway's inputs carry (cardano-ledger `Decoder.hs`, `decodeSet`).
fn spend_within(era: Era, n: usize, before: Option<u64>, hereafter: Option<u64>) -> Vec<u8> {
    let sk = spender();
    let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
    tx.era = era;
    tx.body.inputs = vec![funding(n)];
    tx.body.outputs = vec![output_to(&sk, COIN - FEE)];
    tx.body.fee = Lovelace(FEE);
    tx.body.validity_interval_start = before.map(SlotNo);
    tx.body.ttl = hereafter.map(SlotNo);
    let unsigned = dugite_serialization::encode_transaction(&tx);
    let id = decode(era, &unsigned).hash;
    tx.witness_set.vkey_witnesses.push(VKeyWitness {
        vkey: sk.verification_key().to_bytes().to_vec(),
        signature: sk.sign(id.as_bytes()),
    });
    dugite_serialization::encode_transaction(&tx)
}

fn decode(era: Era, bytes: &[u8]) -> Transaction {
    dugite_serialization::decode_transaction(era.to_era_index() as u16, bytes).expect("decodes")
}

async fn fund(h: &Harness) {
    let mut ls = h.node.ledger_state.write().await;
    for n in 0..cases(0).len() {
        ls.utxo
            .utxo_set
            .insert(funding(n), output_to(&spender(), COIN));
    }
}

/// Pool the txs of [`cases`] for the tip `t`, as txs of `era`.
fn pool_cases(h: &Harness, t: u64, era: Era) -> Vec<(Hash32, bool)> {
    cases(t)
        .into_iter()
        .enumerate()
        .map(|(n, (before, hereafter, kept))| {
            let bytes = spend_within(era, n, before, hereafter);
            let tx = decode(era, &bytes);
            let hash = tx.hash;
            h.node
                .mempool
                .add_tx(hash, tx, bytes.len())
                .expect("pooled");
            (hash, kept)
        })
        .collect()
}

fn assert_kept(h: &Harness, t: u64, pooled: &[(Hash32, bool)]) {
    for ((hash, kept), case) in pooled.iter().zip(cases(t)) {
        assert_eq!(h.node.mempool.contains(hash), *kept, "tip {t}, tx {case:?}");
    }
}

async fn harness() -> (Harness, (u64, Hash32)) {
    let mut h = Harness::new_with(10, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, 10).await;
    (h, tip)
}

#[test]
fn the_mempools_slot_is_the_one_after_the_tip_and_zero_at_the_origin() {
    let block = Hash32::from_bytes([1; 32]);
    assert_eq!(mempool_slot(&Point::Origin), SlotNo(0));
    // The storage layer's spelling of the origin.
    assert_eq!(
        mempool_slot(&Point::Specific(SlotNo(0), Hash32::ZERO)),
        SlotNo(0)
    );
    assert_eq!(
        mempool_slot(&Point::Specific(SlotNo(0), block)),
        SlotNo(1),
        "a block at slot 0 is not the origin"
    );
    assert_eq!(
        mempool_slot(&Point::Specific(SlotNo(99), block)),
        SlotNo(100)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admission_judges_at_the_slot_after_the_tip() {
    let (h, tip) = harness().await;
    fund(&h).await;
    let validator: LedgerTxValidator = h.node.ledger_tx_validator();
    for (n, (before, hereafter, admitted)) in cases(tip.0).into_iter().enumerate() {
        let bytes = spend_within(Era::Conway, n, before, hereafter);
        let verdict = validator.validate_tx(CONWAY, &bytes);
        assert_eq!(
            verdict.is_ok(),
            admitted,
            "tip {}, before {before:?}, hereafter {hereafter:?}: {verdict:?}",
            tip.0
        );
        // The rejection names the slot the tx was judged at.
        if let Err(e) = verdict {
            let named = format!("current_slot: {}", tip.0 + 1);
            assert!(format!("{e:?}").contains(&named), "{e:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sweep_after_a_block_judges_at_the_slot_after_it() {
    let (mut h, a) = harness().await;
    fund(&h).await;
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, 10, a.0 + 1, a.0 + 200, 2, a.1)
        .await;
    let pooled = pool_cases(&h, slot, Era::Conway);
    h.deliver(&cbor).await;
    assert_kept(&h, slot, &pooled);
}

/// Pooled txs of an earlier era are decoded again in the ledger's, and judged in full.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_re_decode_after_a_hard_fork_judges_at_the_slot_after_the_tip() {
    let (mut h, a) = harness().await;
    fund(&h).await;
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, 10, a.0 + 1, a.0 + 200, 2, a.1)
        .await;
    let pooled = pool_cases(&h, slot, Era::Babbage);
    assert_eq!(
        h.node.mempool.tx_hashes_not_of_era(Era::Conway).len(),
        pooled.len()
    );
    h.deliver(&cbor).await;
    assert_kept(&h, slot, &pooled);
    assert!(
        h.node.mempool.tx_hashes_not_of_era(Era::Conway).is_empty(),
        "every tx that stayed was decoded again"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pass_after_a_rollback_judges_at_the_slot_after_the_new_tip() {
    let (mut h, a) = harness().await;
    fund(&h).await;
    h.node.save_ledger_snapshot().await;
    let x1 = extend(&mut h, a.0 + 1, 2, a.1).await;
    extend(&mut h, x1.0 + 1, 3, x1.1).await;
    // The in-memory window cannot serve the rollback, so the path that revalidates runs.
    {
        let mut anchor = h.node.ledger_state.read().await.clone_without_utxos();
        anchor.tip.point = point((a.0 + 500, Hash32::from_bytes([0x77; 32])));
        h.node.ledger_seq.write().await.reset_anchor(anchor);
    }
    let pooled = pool_cases(&h, x1.0, Era::Conway);
    assert!(h.node.handle_ledger_rollback(&point(x1)).await);
    assert_kept(&h, x1.0, &pooled);
}

/// The snapshot that LocalTxMonitor answers from carries the slot of the ledger its txs were
/// judged on: 0 at the origin, then the one after the tip, also with an empty pool. It does not
/// wait for a block that is being applied, and has no other slot until the mempool follows it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_snapshot_carries_the_slot_of_the_ledger_the_pool_follows() {
    let mut h = Harness::new_with(10, 40, dugite_storage::StorageConfig::default()).await;
    let _ = h.node.start_tx_admission().await;
    let slot = |h: &Harness| h.node.mempool.snapshot().slot;
    assert_eq!(slot(&h), 0, "at the origin");

    let a = h.bootstrap(Era::Conway, 10).await;
    assert!(h.node.mempool.is_empty());
    assert_eq!(slot(&h), a.0 + 1, "after a block");
    let applying = h.node.ledger_state.clone().write_owned().await;
    assert_eq!(slot(&h), a.0 + 1, "while a block is being applied");
    drop(applying);
    let b = extend(&mut h, a.0 + 1, 2, a.1).await;
    assert_eq!(slot(&h), b.0 + 1);
    assert!(h.node.handle_ledger_rollback(&point(a)).await);
    assert_eq!(slot(&h), a.0 + 1, "after a rollback");

    // A node that starts on this ledger, before the first block.
    h.node.mempool.follow_ledger(
        0,
        &params(),
        Era::Conway,
        dugite_mempool::TxMeasure::default(),
    );
    let _ = h.node.start_tx_admission().await;
    assert_eq!(slot(&h), a.0 + 1, "at startup");
}

/// The horizon is counted from the tip, not from the slot the tx is judged at. At the one tip
/// per epoch where the safe zone ends exactly at a boundary, the two differ by an epoch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_horizon_is_counted_from_the_tip_and_not_from_the_mempools_slot() {
    let p = params();
    let f = fixture(ledger_with_funds(1, 0, 0, &p));
    let shape = Shape {
        fee: 2_000_000,
        ex_units: Some(ExUnits {
            mem: 100_000,
            steps: 100_000_000,
        }),
        reference_inputs: 0,
        datum_len: 0,
    };
    // The last tip whose horizon is still `boundary`.
    let (edge, boundary) = {
        let history = f.validator.era_history.read().await;
        let horizon = |tip| {
            history
                .forecast_horizon(Some(SlotNo(tip)), None, None)
                .expect("bounded")
        };
        let boundary = horizon(500_000);
        let edge = (500_000..boundary)
            .find(|tip| horizon(tip + 1) != boundary)
            .expect("the horizon moves before the tip reaches it");
        (edge, boundary)
    };
    for (tip, ttl, taken) in [
        (edge, boundary - 1, true),
        (edge, boundary, false),
        (edge + 1, boundary, true),
    ] {
        f.validator.ledger.write().await.tip.point = point((tip, Hash32::from_bytes([1; 32])));
        let verdict = f
            .validator
            .validate_tx(CONWAY, &tx_bytes_until(0, shape, &p, ttl));
        let shown = format!("{verdict:?}");
        assert_eq!(verdict.is_ok(), taken, "tip {tip}, ttl {ttl}: {shown}");
        assert_eq!(shown.contains("PastHorizon"), !taken, "{shown}");
    }
}

/// A hard fork that is known has the horizon at the end of the new era's first epoch, for the
/// mempool as for a block. Before it is known, the same tip has the horizon an epoch earlier.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_known_hard_fork_lets_a_submitted_tx_reach_further() {
    use dugite_ledger::state::FuturePParams;
    let p = params();
    let f = fixture(ledger_with_funds(1, 0, 0, &p));
    let shape = Shape {
        fee: 2_000_000,
        ex_units: Some(ExUnits {
            mem: 100_000,
            steps: 100_000_000,
        }),
        reference_inputs: 0,
        datum_len: 0,
    };
    // The first slot of an epoch: its safe zone ends before the next one.
    let (epoch, tip, [next, after]) = {
        let history = f.validator.era_history.read().await;
        let (epoch, _) = history.slot_to_epoch(SlotNo(500_000)).unwrap();
        let start = |n| {
            let epoch = dugite_primitives::time::EpochNo(epoch.0 + n);
            history.epoch_first_slot(epoch).unwrap().0
        };
        (epoch, start(0), [start(1), start(2)])
    };
    {
        let mut ls = f.validator.ledger.write().await;
        ls.set_shelley_transition(0, 21_600, 2);
        ls.epoch = epoch;
        assert_eq!(ls.epoch_of_slot(tip + 1), epoch.0);
        ls.tip.point = point((tip, Hash32::from_bytes([1; 32])));
        let mut pp = p.clone();
        pp.protocol_version_major = 12;
        std::sync::Arc::make_mut(&mut ls.gov.governance).future_pparams =
            FuturePParams::DefinitePParamsUpdate(Box::new(pp));
    }
    for (is_certain, horizon) in [(false, next), (true, after)] {
        {
            let mut ls = f.validator.ledger.write().await;
            let k = ls.security_param as u32;
            ls.blocks_after_voting = Some(if is_certain { k } else { k - 1 });
            assert_eq!(ls.known_hard_fork().is_some(), is_certain);
        }
        for (ttl, taken) in [(horizon - 1, true), (horizon, false)] {
            let verdict = f
                .validator
                .validate_tx(CONWAY, &tx_bytes_until(0, shape, &p, ttl));
            let shown = format!("{verdict:?}");
            assert_eq!(verdict.is_ok(), taken, "certain: {is_certain}, {shown}");
            assert_eq!(shown.contains("PastHorizon"), !taken, "{shown}");
        }
    }
}
