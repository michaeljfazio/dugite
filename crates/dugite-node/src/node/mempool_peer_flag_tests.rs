//! `WhetherToIntervene` (ouroboros-consensus 11.2.4 `Ledger/SupportsMempool.hs` L73-97,
//! `Shelley/Eras.hs` L234-285): the scripts of a peer's transaction decide its `isValid`, and the
//! transaction is pooled, relayed and forged with that flag. A client's is judged as it claims.
//!
//! Through the node's own admission, forging and revalidation. The expected bytes are made here
//! by hand, by changing the one byte of the flag.

use std::rc::Rc;

use dugite_ledger::state::ledger_view::LedgerView;
use dugite_ledger::state::BlockValidationMode;
use dugite_ledger::validation::Phase2Basis;
use dugite_network::TxAdmission;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::ExUnits;
use dugite_uplc::{
    term::{Constant, Term},
    Program,
};

use super::forge_snapshot::tests::{block_on, slot_config, with_tip_in_epoch_4};
use super::forge_snapshot::{forge_snapshot, rematch_pool, revalidate_pool_after_rollback};
use super::mempool_capacity_tests::*;

const SCRIPT: Shape = Shape {
    fee: 3_000_000,
    ex_units: Some(ExUnits {
        mem: 1_000_000,
        steps: 500_000_000,
    }),
    reference_inputs: 0,
    datum_len: 0,
};
const PAYMENT: Shape = Shape {
    ex_units: None,
    ..SCRIPT
};
const VALID: u8 = 0xf5;
const INVALID: u8 = 0xf4;

/// PlutusV3 `\ctx -> error`.
fn always_fails() -> Vec<u8> {
    let term = Term::Lam(Rc::new(Term::Error));
    let version = Program::version_triple(1, 1, 0);
    Program { version, term }.to_cbor().expect("encodes")
}

fn failing(i: u32, shape: Shape, p: &ProtocolParameters) -> Vec<u8> {
    tx_bytes_with_script(i, shape, p, always_fails())
}

/// `bytes` with `flag`, the byte before the `null` of the absent auxiliary data.
fn claims(mut bytes: Vec<u8>, flag: u8) -> Vec<u8> {
    let at = bytes.len() - 2;
    assert_eq!(bytes[at..], [VALID, 0xf6]);
    bytes[at] = flag;
    bytes
}

fn id(bytes: &[u8]) -> Hash32 {
    let tx = dugite_serialization::decode_transaction(CONWAY, bytes);
    tx.expect("decodes").hash
}

fn node(p: &ProtocolParameters) -> (Fixture, u64) {
    let mut ledger = ledger_with_funds(8, 0, 0, p);
    let slot = with_tip_in_epoch_4(&mut ledger);
    (fixture(ledger), slot)
}

/// Whatever the peer claims, the pool holds the transaction with the flag that its scripts give
/// it: in its value, in the bytes that it is relayed with, and under the same id and measure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_scripts_of_a_peers_transaction_decide_its_flag() {
    let p = params();
    let cases = [
        (
            "fails, claims valid",
            failing(0, SCRIPT, &p),
            VALID,
            INVALID,
        ),
        (
            "fails, claims invalid",
            failing(1, SCRIPT, &p),
            INVALID,
            INVALID,
        ),
        (
            "passes, claims invalid",
            tx_bytes(2, SCRIPT, &p),
            INVALID,
            VALID,
        ),
        (
            "passes, claims valid",
            tx_bytes(3, SCRIPT, &p),
            VALID,
            VALID,
        ),
        (
            "no script, claims invalid",
            tx_bytes(4, PAYMENT, &p),
            INVALID,
            VALID,
        ),
    ];
    for (case, bytes, claimed, decided) in cases {
        let (f, _) = node(&p);
        let sent = claims(bytes.clone(), claimed);
        assert_eq!(f.submit_n2n(&sent).await, TxAdmission::Accepted, "{case}");
        let pooled = f.mempool.get_tx(&id(&bytes)).expect(case);
        assert_eq!(pooled.is_valid, decided == VALID, "{case}");
        assert_eq!(
            pooled.raw_cbor,
            Some(claims(bytes.clone(), decided)),
            "{case}"
        );

        let (as_decided, _) = node(&p);
        let sent = claims(bytes, decided);
        as_decided.submit_n2c(&sent).expect(case);
        let (a, b) = (
            pool_snapshot(&f.mempool),
            pool_snapshot(&as_decided.mempool),
        );
        assert!(
            a == b,
            "{case}: the same pool as from a client with the right flag"
        );
    }
}

/// A client's transaction is refused if its flag is wrong, so its author keeps the collateral.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clients_transaction_with_a_wrong_flag_is_refused() {
    let p = params();
    let (f, _) = node(&p);
    for sent in [
        failing(0, SCRIPT, &p),
        claims(tx_bytes(1, SCRIPT, &p), INVALID),
        claims(tx_bytes(2, PAYMENT, &p), INVALID),
    ] {
        f.submit_n2c(&sent).expect_err("the flag is wrong");
    }
    assert!(f.mempool.is_empty());
    f.submit_n2c(&claims(failing(3, SCRIPT, &p), INVALID))
        .expect("it says itself that its script fails");
}

/// Only the wrong flag is forgiven. Another failure refuses a peer's transaction, whatever it
/// claims and whether or not its script would fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peers_transaction_with_another_failure_is_refused() {
    let p = params();
    let (f, _) = node(&p);
    let low_fee = Shape {
        fee: 1_000,
        ..SCRIPT
    };
    let unknown_input = 100;
    for bytes in [
        failing(0, low_fee, &p),
        tx_bytes(1, low_fee, &p),
        failing(unknown_input, SCRIPT, &p),
    ] {
        for flag in [VALID, INVALID] {
            let sent = claims(bytes.clone(), flag);
            assert_eq!(f.submit_n2n(&sent).await, TxAdmission::Rejected);
        }
    }
    assert!(f.mempool.is_empty());
}

/// The block that we forge names the failing transaction as invalid and applies with full
/// validation: the collateral is spent, the inputs are not. The transaction outlives a
/// revalidation, with its scripts run again and without.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peers_failing_transaction_pays_its_collateral_in_our_block() {
    let p = params();
    let (f, slot) = node(&p);
    let (fails, passes) = (failing(0, SCRIPT, &p), tx_bytes(1, SCRIPT, &p));
    for sent in [fails.clone(), claims(passes.clone(), INVALID)] {
        assert_eq!(f.submit_n2n(&sent).await, TxAdmission::Accepted);
    }

    let mut ls = f.validator.ledger.read().await.clone();
    for rerun_phase2 in [false, true] {
        let window = f.mempool.begin_sync().await;
        let gone = tokio::task::block_in_place(|| {
            let config = &f.validator.slot_config;
            revalidate_pool_after_rollback(
                &f.mempool,
                &window,
                &ls,
                ls.era,
                slot,
                config,
                rerun_phase2,
            )
        });
        assert_eq!(gone, [], "scripts run again: {rerun_phase2}");
    }

    let basis = Phase2Basis::of(&ls.epochs.protocol_params);
    let view = LedgerView::tip(&ls);
    let forged = forge_snapshot(
        &f.mempool,
        &view,
        &slot_config(),
        SlotNo(slot),
        Some(&basis),
        500,
    );
    let flags: Vec<_> = forged.iter().map(|tx| (tx.hash, tx.is_valid)).collect();
    assert_eq!(flags, [(id(&fails), false), (id(&passes), true)]);

    let block = block_on(&ls, slot, forged);
    ls.apply_block(&block, BlockValidationMode::ValidateAll)
        .expect("the block applies");
    let unspent = |i, tag| ls.utxo.utxo_set.contains(&txin(i, tag));
    assert_eq!((unspent(0, 0x10), unspent(0, 0x11)), (true, false));
    assert_eq!((unspent(1, 0x10), unspent(1, 0x11)), (false, true));
}

/// A Dijkstra transaction says only in its block whether it is valid (cardano-ledger 12.0.1
/// `Dijkstra/Tx.hs`). One of a peer whose script fails is pooled as invalid, goes to our peers
/// without a flag, and is marked in our block, which applies with full validation: the collateral
/// is spent, the inputs are not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peers_failing_dijkstra_transaction_is_marked_in_our_block_only() {
    let dijkstra = Era::Dijkstra.to_era_index() as u16;
    let mut p = params();
    p.protocol_version_major = 12;
    let genesis = dugite_primitives::genesis::DijkstraGenesis::shipped_for_tests();
    p.dijkstra = Some(genesis.pparams);
    let mut ledger = ledger_with_funds(8, 0, 0, &p);
    ledger.era = Era::Dijkstra;
    let slot = with_tip_in_epoch_4(&mut ledger);
    let f = fixture(ledger);
    let history = &f.validator.era_history;
    let started = history
        .write()
        .await
        .record_era_transition(Era::Dijkstra, 2);
    started.expect("valid transition");

    let without_flag = |bytes: Vec<u8>| {
        let end = bytes.len() - 2;
        assert_eq!((bytes[0], &bytes[end..]), (0x84, &[VALID, 0xf6][..]));
        [&[0x83], &bytes[1..end], &[0xf6]].concat()
    };
    let fails = without_flag(failing(0, SCRIPT, &p));
    let passes = without_flag(tx_bytes(1, SCRIPT, &p));
    let id = |bytes: &[u8]| {
        let tx = dugite_serialization::decode_transaction(dijkstra, bytes);
        tx.expect("decodes").hash
    };
    let refused = f.validator.validate_tx_for_mempool(dijkstra, &fails);
    refused.expect_err("a client keeps its collateral");
    for (bytes, is_valid) in [(&fails, false), (&passes, true)] {
        let admission = super::connection_lifecycle::admit_n2n_tx(
            "127.0.0.1:3001".parse().unwrap(),
            dijkstra as u8,
            *id(bytes).as_bytes(),
            bytes,
            &f.mempool,
            &f.metrics,
            &f.validator,
        );
        assert_eq!(admission.await, TxAdmission::Accepted);
        let pooled = f.mempool.get_tx(&id(bytes)).expect("pooled");
        assert_eq!(pooled.is_valid, is_valid);
        assert_eq!(f.mempool.get_tx_cbor(&id(bytes)).as_ref(), Some(bytes));
    }

    let mut ls = f.validator.ledger.read().await.clone();
    let basis = Phase2Basis::of(&ls.epochs.protocol_params);
    let view = LedgerView::tip(&ls);
    let config = slot_config();
    let forged = forge_snapshot(&f.mempool, &view, &config, SlotNo(slot), Some(&basis), 500);
    let mut block = block_on(&ls, slot, forged);
    let body =
        dugite_serialization::encode_dijkstra_block_body(&block.transactions, &Default::default());
    let header = &mut block.header;
    header.body_size = body.len() as u64;
    header.body_hash = dugite_primitives::hash::blake2b_256(&body);
    header.issuer_vkey = vec![0; 32];
    header.vrf_vkey = vec![0; 32];
    header.vrf_result.output = vec![0; 64];
    header.vrf_result.proof = vec![0; 80];
    header.operational_cert.hot_vkey = vec![0; 32];
    header.operational_cert.sigma = vec![0; 64];

    // As the others get it, from its bytes.
    let bytes = dugite_serialization::encode_block(&block, &[0; 448]);
    let block = dugite_serialization::decode_block(&bytes).expect("decodes");
    let flags = block.transactions.iter().map(|tx| (tx.hash, tx.is_valid));
    assert_eq!(
        flags.collect::<Vec<_>>(),
        [(id(&fails), false), (id(&passes), true)]
    );
    ls.apply_block(&block, BlockValidationMode::ValidateAll)
        .expect("the block applies");
    let unspent = |i, tag| ls.utxo.utxo_set.contains(&txin(i, tag));
    assert_eq!((unspent(0, 0x10), unspent(0, 0x11)), (true, false));
    assert_eq!((unspent(1, 0x10), unspent(1, 0x11)), (false, true));
}

/// After a hard fork the scripts decide again, whoever sent the transaction (`foldApplyTxs`,
/// ouroboros-consensus 12.0.1 `HardFork/Combinator/Mempool.hs` L205-221). A failing Conway
/// transaction stays, and what Dijkstra peers get of it has no flag, which their decoder refuses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_transaction_goes_through_the_fork_to_dijkstra() {
    let dijkstra = Era::Dijkstra.to_era_index() as u16;
    let p = params();
    let (f, slot) = node(&p);
    let (fails, passes) = (failing(0, SCRIPT, &p), tx_bytes(1, SCRIPT, &p));
    for sent in [&fails, &passes] {
        assert_eq!(f.submit_n2n(sent).await, TxAdmission::Accepted);
    }
    let mut ls = f.validator.ledger.read().await.clone();
    ls.era = Era::Dijkstra;
    ls.epochs.protocol_params.protocol_version_major = 12;
    let _window = f.mempool.begin_sync().await;
    let config = &f.validator.slot_config;
    let evicted =
        tokio::task::block_in_place(|| rematch_pool(&f.mempool, &ls, dijkstra, slot, config));
    assert_eq!(evicted, 0);
    for (bytes, is_valid) in [(&fails, false), (&passes, true)] {
        let pooled = f.mempool.get_tx(&id(bytes)).expect("stays");
        assert_eq!((pooled.era, pooled.is_valid), (Era::Dijkstra, is_valid));
        let sent = pooled.raw_cbor.expect("bytes");
        let read =
            dugite_serialization::decode_transaction(dijkstra, &sent).expect("a peer reads it");
        assert_eq!(read.hash, pooled.hash);
        assert_eq!(sent[0] == 0x83, !is_valid);
    }
}

/// PlutusV3 `\ctx -> case True of { () ; () }`: `case` on a constant fails below protocol version
/// 11 (`defaultCaserBuiltinFor`, plutus 1.71.0.0).
fn passes_from_version_11() -> Vec<u8> {
    let unit = || Rc::new(Term::Const(Constant::Unit));
    let case = Term::Case {
        scrutinee: Rc::new(Term::Const(Constant::Bool(true))),
        branches: vec![unit(), unit()],
    };
    let term = Term::Lam(Rc::new(case));
    let version = Program::version_triple(1, 1, 0);
    Program { version, term }.to_cbor().expect("encodes")
}

/// A transaction whose scripts decide otherwise after the fork stays, with the new flag. What it
/// no longer creates is gone for the ones behind it, and so is what it spends now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_verdict_can_change_at_a_fork() {
    let dijkstra = Era::Dijkstra.to_era_index() as u16;
    for (before, after) in [(11, 10), (10, 11)] {
        let now_valid = after == 11;
        let mut p = params();
        p.protocol_version_major = before;
        let (f, slot) = node(&p);
        let changes = tx_bytes_with_script(0, SCRIPT, &p, passes_from_version_11());
        let apart = tx_bytes(1, SCRIPT, &p);
        for sent in [&changes, &apart] {
            assert_eq!(f.submit_n2n(sent).await, TxAdmission::Accepted);
        }
        let pooled = f.mempool.get_tx(&id(&changes)).expect("pooled");
        assert_eq!(pooled.is_valid, !now_valid, "control");
        // Behind it: one that needs what only the old verdict leaves. Before, a valid one makes its
        // output, and a failed one leaves its input.
        let input = match now_valid {
            true => pooled.body.inputs[0].clone(),
            false => pooled.created_outputs().next().expect("an output").0,
        };
        let mut behind = f.mempool.get_tx(&id(&apart)).expect("pooled");
        behind.hash = Hash32::from_bytes([0xbe; 32]);
        behind.body.inputs = vec![input];
        behind.body.collateral.clear();
        let hash = behind.hash;
        let added = f.mempool.add_tx(hash, behind, 300);
        added.expect("control: free before the fork");

        let mut ls = f.validator.ledger.read().await.clone();
        ls.era = Era::Dijkstra;
        ls.epochs.protocol_params.protocol_version_major = after;
        let _window = f.mempool.begin_sync().await;
        let config = &f.validator.slot_config;
        let evicted =
            tokio::task::block_in_place(|| rematch_pool(&f.mempool, &ls, dijkstra, slot, config));
        assert_eq!(evicted, 1, "now valid: {now_valid}");
        assert!(!f.mempool.contains(&hash), "now valid: {now_valid}");
        let pooled = f.mempool.get_tx(&id(&changes)).expect("stays");
        assert_eq!((pooled.era, pooled.is_valid), (Era::Dijkstra, now_valid));
        assert!(f.mempool.contains(&id(&apart)));
        let spent = |tag| f.mempool.is_spent_by_a_pooled_tx(&txin(0, tag));
        assert_eq!([spent(0x10), spent(0x11)], [now_valid, !now_valid]);
    }
}
