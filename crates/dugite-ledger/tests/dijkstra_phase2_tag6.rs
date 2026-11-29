//! Phase-2 evaluates a Dijkstra transaction under Dijkstra's grammar.
//!
//! A block-decoded Dijkstra tx carries a Conway-shaped `array(4)` `raw_cbor`, and phase-2
//! re-decodes those bytes. Decoding them as Conway refuses native-script tag 6
//! (`RequireGuard`), which only Dijkstra's decoder accepts (`Dijkstra/Scripts.hs:291`;
//! Conway's `Timelock` ends `decRaw n = Invalid n`, `Allegra/Scripts.hs:245`,
//! cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5). Without the era a valid
//! Dijkstra block would be `CollectError`: `tx decode failed` for a tag-6 witness-set
//! script, `utxo decode failed` for a tag-6 reference script on the spent output.
//!
//! Each case is driven through `decode_block` and `evaluate_plutus_scripts` at PV12, with a
//! Plutus V2 always-succeeds validator so a real redeemer is evaluated.

use dugite_ledger::plutus::{
    capture_phase2_work_item, evaluate_plutus_scripts, evaluate_plutus_scripts_with_reports,
    run_phase2_parallel, run_phase2_parallel_pooled, SlotConfig,
};
use dugite_ledger::utxo::UtxoSet;
use dugite_primitives::hash::{blake2b_224, Hash32};
use dugite_primitives::transaction::TransactionInput;
use dugite_serialization::{decode_block, decode_transaction_output};
use dugite_uplc::term::{Constant, Term};
use dugite_uplc::Program;
use std::rc::Rc;

const INPUT_ID: [u8; 32] = [0x61; 32];

/// `any[[6, [0, h]], [5, 2000]]`
fn tag6_script() -> Vec<u8> {
    let mut v = vec![0x82, 0x02, 0x82, 0x82, 0x06, 0x82, 0x00, 0x58, 0x1c];
    v.extend_from_slice(&[0x33; 28]);
    v.extend_from_slice(&[0x82, 0x05, 0x19, 0x07, 0xd0]);
    v
}

/// The same shape without tag 6.
fn plain_script() -> Vec<u8> {
    let mut v = vec![0x82, 0x02, 0x82, 0x82, 0x04, 0x07];
    v.extend_from_slice(&[0x82, 0x05, 0x19, 0x07, 0xd0]);
    v
}

/// PlutusV2 `\_ _ _ -> ()`, flat-encoded and CBOR-wrapped as the witness set carries it.
fn plutus_script() -> Vec<u8> {
    let term = Term::Lam(Rc::new(Term::Lam(Rc::new(Term::Lam(Rc::new(
        Term::Const(Constant::Unit),
    ))))));
    Program {
        version: Program::version_triple(1, 0, 0),
        term,
    }
    .to_cbor()
    .expect("encode")
}

fn plutus_hash(script: &[u8]) -> [u8; 28] {
    let mut tagged = vec![0x02u8];
    tagged.extend_from_slice(script);
    *blake2b_224(&tagged).as_bytes()
}

#[derive(Clone, Copy, PartialEq)]
enum Where {
    Witness,
    ReferenceScript,
}

/// `(block bytes, spent output cbor)`: a one-tx Dijkstra block whose tx spends the
/// Plutus-locked output and carries `native` in the witness set or on the spent output.
fn build(native: &[u8], at: Where) -> (Vec<u8>, Vec<u8>) {
    let plutus = plutus_script();
    // Spent output: `{0: script address, 1: coin, 2: [1, #6.24(d87980)], ?3: ref script}`.
    let mut addr = vec![0x71u8];
    addr.extend_from_slice(&plutus_hash(&plutus));
    let mut out = vec![0xa4 - u8::from(at == Where::Witness)];
    out.extend_from_slice(&[0x00, 0x58, 0x1d]);
    out.extend_from_slice(&addr);
    out.extend_from_slice(&[0x01, 0x1a, 0x00, 0x98, 0x96, 0x80]);
    out.extend_from_slice(&[0x02, 0x82, 0x01, 0xd8, 0x18, 0x43, 0xd8, 0x79, 0x80]);
    if at == Where::ReferenceScript {
        let mut inner = vec![0x82, 0x00];
        inner.extend_from_slice(native);
        out.extend_from_slice(&[0x03, 0xd8, 0x18, 0x58, inner.len() as u8]);
        out.extend_from_slice(&inner);
    }

    // Body `{0: [[id, 0]], 1: [out], 2: fee}`.
    let mut body = vec![0xa3, 0x00, 0x81, 0x82, 0x58, 0x20];
    body.extend_from_slice(&INPUT_ID);
    body.extend_from_slice(&[0x00, 0x01, 0x81, 0xa2, 0x00, 0x58, 0x1d, 0x61]);
    body.extend_from_slice(&[0xbb; 28]);
    body.extend_from_slice(&[
        0x01, 0x1a, 0x00, 0x8c, 0xa0, 0x00, 0x02, 0x1a, 0x00, 0x0f, 0x42, 0x40,
    ]);

    // Witness set: `{?1: [native], 5: [[0, 0, d87980, [mem, steps]]], 6: [plutus v2]}`.
    let mut ws = vec![if at == Where::Witness { 0xa3 } else { 0xa2 }];
    if at == Where::Witness {
        ws.extend_from_slice(&[0x01, 0x81]);
        ws.extend_from_slice(native);
    }
    ws.extend_from_slice(&[0x05, 0xa1, 0x82, 0x00, 0x00, 0x82, 0xd8, 0x79, 0x80, 0x82]);
    ws.extend_from_slice(&[0x1a, 0x00, 0x1e, 0x84, 0x80, 0x1a, 0x00, 0xd5, 0x9f, 0x80]);
    ws.extend_from_slice(&[0x06, 0x81, 0x58, plutus.len() as u8]);
    ws.extend_from_slice(&plutus);

    let path = format!(
        "{}/../dugite-serialization/tests/test_vectors/conway.hex",
        env!("CARGO_MANIFEST_DIR")
    );
    let full = hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap();
    let mut d = minicbor::Decoder::new(&full);
    d.array().unwrap();
    d.u64().unwrap();
    d.array().unwrap();
    let hs = d.position();
    d.skip().unwrap();
    // `[era 8, [header, [body], [ws], {}, []]]`
    let mut blk = vec![0x82, 0x08, 0x85];
    blk.extend_from_slice(&full[hs..d.position()]);
    blk.push(0x81);
    blk.extend(body);
    blk.push(0x81);
    blk.extend(ws);
    blk.extend_from_slice(&[0xa0, 0x80]);
    (blk, out)
}

/// The phase-2 entry points block apply and the RPC use. `parallel-verification` is a
/// default feature, so block apply goes through `capture_phase2_work_item` and the rayon
/// runners; `evaluate_plutus_scripts_with_reports` serves evaluate-tx style callers.
#[derive(Clone, Copy, Debug)]
enum Runner {
    Sequential,
    Reports,
    CaptureAndParallel,
    CaptureAndPooled,
}

const RUNNERS: [Runner; 4] = [
    Runner::Sequential,
    Runner::Reports,
    Runner::CaptureAndParallel,
    Runner::CaptureAndPooled,
];

fn run(native: &[u8], at: Where, runner: Runner) -> Result<(), String> {
    let (blk, out_cbor) = build(native, at);
    let block = decode_block(&blk).map_err(|e| format!("decode_block: {e}"))?;
    let tx = &block.transactions[0];
    // The tx is Dijkstra, with a Conway-shaped `raw_cbor`.
    assert_eq!(tx.era, dugite_primitives::era::Era::Dijkstra);
    let output = decode_transaction_output(7, &out_cbor).map_err(|e| format!("output: {e}"))?;
    let mut utxo = UtxoSet::new();
    let input = TransactionInput {
        transaction_id: Hash32::from_bytes(INPUT_ID),
        index: 0,
    };
    assert_eq!(tx.body.inputs, vec![input.clone()]);
    utxo.insert(input, output);
    let budget = (14_000_000, 2_000_000);
    let slot_config = SlotConfig::preview();
    match runner {
        Runner::Sequential => evaluate_plutus_scripts(tx, &utxo, None, budget, &slot_config, 12)
            .map_err(|e| e.to_string()),
        Runner::Reports => {
            let reports =
                evaluate_plutus_scripts_with_reports(tx, &utxo, None, budget, &slot_config, 12)
                    .map_err(|e| e.to_string())?;
            assert_eq!(reports.len(), 1, "one redeemer evaluated");
            Ok(())
        }
        Runner::CaptureAndParallel | Runner::CaptureAndPooled => {
            let item = capture_phase2_work_item(0, tx, &utxo, None, budget, slot_config, 12);
            assert!(item.utxo_complete, "every input resolved");
            let outcome = match runner {
                Runner::CaptureAndParallel => run_phase2_parallel(vec![item]).remove(0),
                _ => run_phase2_parallel_pooled(vec![vec![item]])
                    .remove(0)
                    .remove(0),
            };
            outcome.result.map_err(|e| e.to_string())
        }
    }
}

/// Control: a legal native script, so the harness itself evaluates the redeemer.
#[test]
fn control_dijkstra_block_without_tag6_evaluates() {
    for runner in RUNNERS {
        for at in [Where::Witness, Where::ReferenceScript] {
            run(&plain_script(), at, runner)
                .unwrap_or_else(|e| panic!("control {runner:?} failed: {e}"));
        }
    }
}

#[test]
fn dijkstra_block_with_tag6_witness_script_evaluates() {
    for runner in RUNNERS {
        run(&tag6_script(), Where::Witness, runner).unwrap_or_else(|e| panic!("{runner:?}: {e}"));
    }
}

#[test]
fn dijkstra_block_with_tag6_reference_script_on_the_spent_output_evaluates() {
    for runner in RUNNERS {
        run(&tag6_script(), Where::ReferenceScript, runner)
            .unwrap_or_else(|e| panic!("{runner:?}: {e}"));
    }
}
