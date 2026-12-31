//! Scripts that decode to very much, and the permit to decode one (`dugite_uplc::big_decode`):
//! no submitter and no evaluation for an RPC client waits for it with the ledger or the pool
//! held, whatever part of a tx the script is in, and a pooled tx is not decoded again when the
//! state of the pool is made anew.

use std::rc::Rc;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use dugite_network::{AdmissionBlock, TxAdmission, TxValidator};
use dugite_primitives::block::{Point, Tip};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash32};
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{AuxiliaryData, ExUnits, ScriptRef, Transaction, VKeyWitness};
use dugite_primitives::value::{Lovelace, Value};
use dugite_uplc::term::{Constant, Term, TypeTag};
use dugite_uplc::Program;

use super::forge_snapshot::{mempool_slot, rematch_pool, sweep_pool_after_block};
use super::mempool_capacity_tests::{
    always_succeeds, env_over, key_address, ledger_with_funds, output, params, sk, tx_bytes,
    tx_bytes_with_script, txin, Fixture, Shape, CONWAY,
};
use super::serve::admit_n2c_tx;

/// Ends a hang, nothing else.
const HANG: Duration = Duration::from_secs(60);

/// PlutusV3 `\ctx -> (\x -> ()) [True, ..]`: passes, and has about 20,000 constant nodes, more
/// than a decode may build without the permit (16,384).
pub(super) fn large_script() -> Vec<u8> {
    let list = Term::Const(Constant::ProtoList {
        elem_type: TypeTag::Bool,
        elements: vec![Constant::Bool(true); 20_000].into(),
    });
    let unit = Term::Lam(Rc::new(Term::Const(Constant::Unit)));
    Program {
        version: Program::version_triple(1, 1, 0),
        term: Term::Lam(Rc::new(Term::App(Rc::new(unit), Rc::new(list)))),
    }
    .to_cbor()
    .expect("encodes")
}

const KEY_ONLY: Shape = Shape {
    fee: 10_000_000,
    ex_units: None,
    reference_inputs: 0,
    datum_len: 0,
};
const RUNS_A_SCRIPT: Shape = Shape {
    ex_units: Some(ExUnits {
        mem: 1_000_000,
        steps: 1_000_000_000,
    }),
    ..KEY_ONLY
};

fn decoded(bytes: &[u8]) -> Transaction {
    dugite_serialization::decode_transaction(CONWAY, bytes).expect("decodes")
}

/// `bytes` with `change` made to it, signed anew.
fn altered(bytes: &[u8], change: impl FnOnce(&mut Transaction)) -> Vec<u8> {
    let mut tx = decoded(bytes);
    (tx.raw_cbor, tx.raw_body_cbor, tx.raw_witness_cbor) = (None, None, None);
    change(&mut tx);
    let hash = decoded(&dugite_serialization::encode_transaction(&tx)).hash;
    tx.witness_set.vkey_witnesses = vec![VKeyWitness {
        vkey: sk().verification_key().to_bytes().to_vec(),
        signature: sk().sign(hash.as_bytes()),
    }];
    dugite_serialization::encode_transaction(&tx)
}

fn with_reference_script(i: u32) -> Vec<u8> {
    altered(&tx_bytes(i, KEY_ONLY, &params()), |tx| {
        tx.body.outputs[0].script_ref = Some(ScriptRef::PlutusV3(large_script()));
    })
}

fn with_auxiliary_scripts(i: u32, fill: impl FnOnce(&mut AuxiliaryData)) -> Vec<u8> {
    altered(&tx_bytes(i, KEY_ONLY, &params()), |tx| {
        let mut aux = AuxiliaryData {
            metadata: Default::default(),
            native_scripts: vec![],
            plutus_v1_scripts: vec![],
            plutus_v2_scripts: vec![],
            plutus_v3_scripts: vec![],
            plutus_v4_scripts: vec![],
            raw_cbor: None,
        };
        fill(&mut aux);
        let bytes = dugite_serialization::encode_auxiliary_data(&aux);
        tx.body.auxiliary_data_hash = Some(blake2b_256(&bytes));
        tx.auxiliary_data = Some(aux);
    })
}

/// A tx for each part of a tx that a script can be in, valid and with [`large_script`] there.
fn sources() -> Vec<(&'static str, Vec<u8>)> {
    let p = params();
    vec![
        (
            "a witness that runs",
            tx_bytes_with_script(0, RUNS_A_SCRIPT, &p, large_script()),
        ),
        ("an output", with_reference_script(1)),
        (
            "the collateral return",
            altered(&tx_bytes(2, RUNS_A_SCRIPT, &p), |tx| {
                let mut back = output(key_address(), Value::lovelace(0));
                back.script_ref = Some(ScriptRef::PlutusV3(large_script()));
                // The rest is the total collateral of 15 ada.
                back.value.coin = Lovelace(FUNDED_COLLATERAL - 15_000_000);
                // It holds its own bytes' price.
                tx.body.collateral = vec![txin(2, 0x10)];
                tx.body.collateral_return = Some(back);
            }),
        ),
        (
            "PlutusV1 auxiliary data",
            with_auxiliary_scripts(3, |aux| aux.plutus_v1_scripts = vec![version_1_0_0()]),
        ),
        (
            "PlutusV2 auxiliary data",
            with_auxiliary_scripts(4, |aux| aux.plutus_v2_scripts = vec![version_1_0_0()]),
        ),
        (
            "PlutusV3 auxiliary data",
            with_auxiliary_scripts(5, |aux| aux.plutus_v3_scripts = vec![large_script()]),
        ),
    ]
}

const FUNDED_COLLATERAL: u64 = super::mempool_capacity_tests::FUND;

/// The script as PlutusV1 and V2 have it.
fn version_1_0_0() -> Vec<u8> {
    let mut program = Program::from_cbor(&large_script()).expect("decodes");
    program.version = Program::version_triple(1, 0, 0);
    program.to_cbor().expect("encodes")
}

fn funded() -> Fixture {
    super::mempool_capacity_tests::fixture(ledger())
}

fn ledger() -> dugite_ledger::LedgerState {
    let mut ledger = ledger_with_funds(200, 0, 0, &params());
    ledger.era = Era::Conway;
    ledger
}

/// Another thread of the node has the permit until this is dropped.
struct Held(
    Option<mpsc::Sender<()>>,
    Option<std::thread::JoinHandle<()>>,
);

fn hold_the_permit() -> Held {
    let (release, released) = mpsc::channel::<()>();
    let (taken, is_taken) = mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _permit = reserve();
        taken.send(()).unwrap();
        let _ = released.recv();
    });
    is_taken.recv_timeout(HANG).expect("the permit is taken");
    Held(Some(release), Some(holder))
}

impl Drop for Held {
    fn drop(&mut self) {
        drop(self.0.take());
        self.1.take().unwrap().join().unwrap();
    }
}

fn reserve() -> dugite_uplc::big_decode::Reserved {
    loop {
        // Other tests of this process take it for a moment each.
        if let Some(permit) = dugite_uplc::big_decode::try_reserve() {
            return permit;
        }
        dugite_uplc::big_decode::wait_until_free();
    }
}

/// `f` on a thread of its own, which a hang leaves behind.
fn within<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, result) = mpsc::channel();
    std::thread::spawn(move || done.send(f()));
    result
        .recv_timeout(HANG)
        .unwrap_or_else(|_| panic!("{what}: no end after {HANG:?}"))
}

fn admits(f: &Fixture, bytes: &[u8]) -> Hash32 {
    let charge = f
        .validator
        .validate_tx_for_mempool(CONWAY, bytes)
        .expect("valid");
    admit_n2c_tx(&f.validator, &f.mempool, CONWAY, bytes, charge).expect("admitted")
}

/// The circle: a submitter makes the state of the pool, under that state's lock, and a pooled tx
/// has a script that needs the permit; the thread that has the permit wants the same state. A
/// submitter needs no permit for what is already in the pool.
#[test]
fn a_pooled_tx_with_a_large_script_does_not_make_the_next_submitter_wait_for_the_permit() {
    let f = Arc::new(funded());
    admits(&f, &with_reference_script(0));
    // A block, so that the state is made anew and every pooled tx judged for it.
    f.validator.ledger.blocking_write().tip.point =
        Point::Specific(SlotNo(1), Hash32::from_bytes([1; 32]));

    let permit = reserve();
    let submitter = {
        let f = f.clone();
        std::thread::spawn(move || {
            let tx = tx_bytes(1, KEY_ONLY, &params());
            f.validator.judge_for_admission(CONWAY, &tx).verdict.is_ok()
        })
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !submitter.is_finished() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let alone = submitter.is_finished();
    // This thread has the permit, as an evaluation for an RPC client has, and wants the state.
    let (done, judged) = mpsc::channel();
    let validator = f.clone();
    std::thread::spawn(move || {
        // It waits for the submitter only if the submitter waits.
        let tx = tx_bytes(2, KEY_ONLY, &params());
        done.send(validator.validator.validate_tx(CONWAY, &tx).is_ok())
    });
    let other = judged.recv_timeout(Duration::from_secs(20));
    assert!(
        alone,
        "the submitter waits for the permit with the state of the pool held; another thread \
         that wants that state: {other:?}"
    );
    assert_eq!(other, Ok(true));
    assert!(submitter.join().unwrap());
    assert_eq!(f.mempool.judged_for_pooled_state(), 1);
    drop(permit);
}

/// Wherever the script is, a submitter that finds the permit taken says so instead of waiting
/// with the ledger held, for the admission and for an evaluation alike. With the permit free the
/// tx is valid.
#[test]
fn no_submitter_waits_for_the_permit_with_the_ledger_held_whatever_part_the_script_is_in() {
    let mut failed = vec![];
    for (source, tx) in sources() {
        let f = Arc::new(funded());
        let held = hold_the_permit();
        let judge = |f: &Arc<Fixture>| {
            let (f, tx) = (f.clone(), tx.clone());
            let (done, result) = mpsc::channel();
            std::thread::spawn(move || {
                done.send(f.validator.judge_for_admission(CONWAY, &tx))
                    .unwrap();
            });
            result
        };
        let waiting = judge(&f);
        match waiting.recv_timeout(Duration::from_secs(20)) {
            Ok(judged) => {
                if !matches!(judged.verdict, Err(AdmissionBlock::Busy(_))) {
                    failed.push(format!("{source}: judged {:?}", judged.verdict.map(|_| ())));
                }
                if judged.timing.is_some() {
                    failed.push(format!("{source}: a judgement that was not made is timed"));
                }
            }
            Err(_) => failed.push(format!("{source}: waits for the permit")),
        }
        if f.validator.ledger.try_write().is_err() {
            failed.push(format!("{source}: no block can be applied"));
        }
        // It waits outside of the ledger for the permit.
        let validating = {
            let (f, tx) = (f.clone(), tx.clone());
            std::thread::spawn(move || f.validator.validate_tx(CONWAY, &tx).map_err(Box::new))
        };
        std::thread::sleep(Duration::from_millis(200));
        if validating.is_finished() {
            failed.push(format!("{source}: a verdict without the permit"));
        }
        if f.metrics
            .to_prometheus()
            .contains("dugite_validation_errors_total{")
        {
            failed.push(format!("{source}: an error is counted of no verdict"));
        }
        drop(held);
        let verdict = within("the validation", move || validating.join().unwrap());
        if let Err(e) = verdict {
            failed.push(format!("{source}: refused: {e:?}"));
        }
        let judged = judge(&f).recv_timeout(HANG).expect("judged");
        match judged.verdict {
            Err(AdmissionBlock::Busy(_)) | Ok(_) => {}
            Err(e) => failed.push(format!("{source}: refused at admission: {e:?}")),
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

/// The report on the scripts of a tx, for an RPC client, as well: both when it validates the tx
/// and when it runs the scripts again for the report.
///
/// The runtime has one worker, which must stay free too.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn an_evaluation_holds_neither_the_ledger_nor_a_thread_of_the_runtime() {
    let env = env_over(ledger()).await;
    let tx = tx_bytes_with_script(0, RUNS_A_SCRIPT, &params(), large_script());
    for all_of_it in [true, false] {
        let held = hold_the_permit();
        let evaluation = {
            let (env, tx) = (env.clone(), tx.clone());
            tokio::spawn(async move {
                if !all_of_it {
                    return env.adapter.script_reports(&decoded(&tx)).await.unwrap();
                }
                let report = dugite_rpc::LedgerContext::eval_tx(&env.adapter, CONWAY, &tx)
                    .await
                    .unwrap();
                assert!(report.error.is_none(), "{:?}", report.error);
                report.redeemers
            })
        };
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let block = tokio::time::timeout(HANG, env.f.validator.ledger.write()).await;
            drop(block.expect("the ledger is free for a block"));
            let other = tokio::time::timeout(HANG, tokio::spawn(async {})).await;
            other.expect("the worker is free for another task").unwrap();
        }
        assert!(!evaluation.is_finished(), "it needs the permit");
        drop(held);
        let redeemers = tokio::time::timeout(HANG, evaluation)
            .await
            .expect("it ends with the permit free")
            .unwrap();
        assert_eq!(redeemers.len(), 1);
        assert!(redeemers[0].ex_units.0 > 0, "it has run");
    }
}

/// Without a ledger to run them on, an evaluation is refused. It does not come back without the
/// scripts, as if there were none.
#[tokio::test(flavor = "multi_thread")]
async fn an_evaluation_without_a_ledger_is_refused() {
    use dugite_rpc::{LedgerContext, RpcError};
    let h = super::era_tag_tests::Harness::new(10).await;
    let validator = Arc::new(h.node.ledger_tx_validator());
    let slots = validator.slot_config;
    let rpc = crate::rpc_adapter::NodeRpcAdapter::new(
        h.node.chain_db.clone(),
        h.node.settled_ledger(),
        h.node.mempool.clone(),
        validator,
        slots,
        None,
        h.node.era_history.clone(),
    );
    let tx = tx_bytes_with_script(0, RUNS_A_SCRIPT, &params(), always_succeeds());
    assert!(rpc.eval_tx(CONWAY, &tx).await.is_ok(), "control");
    h.node.switching_fork.begin();
    let refused = rpc.eval_tx(CONWAY, &tx).await;
    assert!(matches!(refused, Err(RpcError::Unavailable(_))));
}

/// An ordinary script needs no permit: it is judged while another thread has it.
#[test]
fn a_tx_with_an_ordinary_script_is_judged_while_another_thread_has_the_permit() {
    let f = funded();
    let _held = hold_the_permit();
    let tx = tx_bytes(0, RUNS_A_SCRIPT, &params());
    let tx = altered(&tx, |tx| {
        tx.body.outputs[0].script_ref = Some(ScriptRef::PlutusV3(always_succeeds()));
    });
    let judged = within("the judgement", move || {
        f.validator.judge_for_admission(CONWAY, &tx)
    });
    assert!(judged.verdict.is_ok(), "{:?}", judged.verdict.err());
}

/// Submitters, evaluations, blocks and the pool's syncs, all at once and with large scripts in
/// the pool and out of it, come to an end.
#[test]
fn submitters_evaluations_and_blocks_all_get_on_with_large_scripts_in_the_pool() {
    within("all of them together", || {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(6)
            .enable_all()
            .build()
            .unwrap()
            .block_on(all_at_once())
    });
}

async fn all_at_once() {
    const EACH: u32 = 12;
    let p = params();
    let env = env_over(ledger()).await;
    let mut tasks = tokio::task::JoinSet::new();
    // The scripts' txs come from two peers, the others from a third.
    for submitter in 0..3u32 {
        let (env, p) = (env.clone(), p.clone());
        tasks.spawn(async move {
            for k in 0..EACH {
                let i = submitter * EACH + k;
                let tx = match submitter {
                    0 => tx_bytes_with_script(i, RUNS_A_SCRIPT, &p, large_script()),
                    1 => with_reference_script(i),
                    _ => tx_bytes(i, KEY_ONLY, &p),
                };
                let verdict = env.f.submit_n2n(&tx).await;
                assert_eq!(verdict, TxAdmission::Accepted, "{submitter}: {k}");
            }
        });
    }
    // One client asks about txs with a large script, two about many without.
    for client in 0..3u32 {
        let (env, p) = (env.clone(), p.clone());
        tasks.spawn(async move {
            let (each, large) =
                [(2 * EACH, true), (20 * EACH, false), (20 * EACH, false)][client as usize];
            for k in 0..each {
                let i = 100 + client * 30 + k % 30;
                let tx = match large {
                    true => tx_bytes_with_script(i, RUNS_A_SCRIPT, &p, large_script()),
                    false => tx_bytes(i, KEY_ONLY, &p),
                };
                let report = dugite_rpc::LedgerContext::eval_tx(&env.adapter, CONWAY, &tx)
                    .await
                    .unwrap();
                assert!(report.error.is_none(), "{client}: {:?}", report.error);
            }
        });
    }
    // The run loop. Its last pass is after all others.
    let mut blocks = 0u64;
    while !tasks.is_empty() {
        while let Some(ended) = tasks.try_join_next() {
            ended.expect("a task failed");
        }
        blocks += 1;
        let f = &env.f;
        {
            let mut ls = f.validator.ledger.write().await;
            ls.tip = Tip {
                point: Point::Specific(SlotNo(blocks), blake2b_256(&blocks.to_be_bytes())),
                block_number: dugite_primitives::time::BlockNo(blocks),
            };
        }
        // Submitters find the pool behind the ledger, and make its state anew.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let window = f.mempool.begin_sync().await;
        let ls = f.validator.ledger.read().await;
        let slot = mempool_slot(&ls.tip.point).0;
        // As after a change of the protocol version now and then.
        let rerun_phase2 = blocks.is_multiple_of(3);
        let config = &f.validator.slot_config;
        rematch_pool(&f.mempool, &ls, CONWAY, slot, config);
        let evicted = sweep_pool_after_block(&f.mempool, &ls, slot, config, rerun_phase2);
        assert_eq!(evicted, [], "nothing it needs has changed");
        drop(ls);
        drop(window);
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(env.f.mempool.len() as u32, 3 * EACH);
}
