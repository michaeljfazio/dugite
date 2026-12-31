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
use dugite_primitives::hash::Hash32;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::ExUnits;
use dugite_uplc::{term::Term, Program};

use super::forge_snapshot::tests::{block_on, slot_config, with_tip_in_epoch_4};
use super::forge_snapshot::{forge_snapshot, revalidate_pool_after_rollback};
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
