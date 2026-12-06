//! Byron `validateTxAux` on REAL mainnet transactions: the size of the whole
//! `TxAux` (body AND witnesses) drives both `TxValidationTxTooLarge` and the
//! minimum fee.
//!
//! cardano-ledger rev 95b369053fd3, `eras/byron/ledger/impl/src/Cardano/Chain/`:
//!
//! * `UTxO/Validation.hs` L189-193, L224-225: `txSize = BS.length txBytes`,
//!   `txBytes` the annotation of the `ATxAux`; `txSize <= maxTxSize` or
//!   `TxValidationTxTooLarge txSize maxTxSize`.
//! * `UTxO/Validation.hs` L196-199, L216-217: `minFee = calculateTxSizeLinear
//!   feePolicy txSize` (0 for an all-redeem spend) and `minFee <= fee` or
//!   `TxValidationFeeTooSmall`.
//! * `UTxO/TxAux.hs` L108-115: the annotation spans the array head, the `Tx` and
//!   the witnesses (`annotatedDecoder` around `enforceSize "TxAux" 2` ..).
//! * `Common/TxSizeLinear.hs` L81-86 and `Common/Lovelace.hs` L246-248:
//!   `a + ceiling (size * b)`.
//!
//! The corpus is the same real mainnet Byron blocks `byron_tx_witnesses.rs`
//! uses (README beside them). Nothing in it is edited: the tests below change
//! the value of the output a transaction SPENDS (the witnesses sign the
//! transaction hash, not the spent values) or the limit it is checked against,
//! and apply through `apply_byron_block(.., ValidateAll, ..)` fed by the block
//! decoder.

use std::collections::HashMap;

use dugite_ledger::eras::byron::{
    apply_byron_block, ByronApplyMode, ByronBlockError, ByronError, ByronFeePolicy,
    ByronProtocolParameters, ByronTxEnv,
};
use dugite_primitives::address::Address;
use dugite_primitives::block::Block;
use dugite_primitives::hash::Hash32;
use dugite_primitives::transaction::{Transaction, TransactionInput, TransactionOutput};
use dugite_primitives::value::Value;

const MAINNET_MAGIC: u64 = 764_824_073;
const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../dugite-serialization/tests/fixtures/byron_blocks"
);

type Utxo = HashMap<TransactionInput, TransactionOutput>;

fn env(max_tx_size: u64) -> ByronTxEnv {
    ByronTxEnv {
        fee_policy: ByronFeePolicy::canonical(),
        max_tx_size,
        protocol_magic: None,
    }
}

/// Mainnet's adopted `maxTxSize` at `slot`. The history (from the staged
/// mainnet chain's update payloads): the genesis 4096; block version 0.1.0
/// (proposed in epoch 14, slot 20476) set it to 65536, adopted by epoch 16;
/// block version 0.2.0 (proposed in epoch 82, slot 13695) set it to 8192 (and
/// `maxBlockSize` to 32768), in force from epoch 83 on. The largest real TxAux
/// is 62442 bytes in the 65536 era and 8182 after the 8192 one.
fn adopted_max_tx_size(slot: u64) -> u64 {
    match slot / 21_600 {
        0..=15 => 4_096,
        16..=82 => 65_536,
        _ => 8_192,
    }
}

/// The ADOPTED Byron parameters of mainnet at `slot` (genesis values, with the
/// `maxTxSize` of [`adopted_max_tx_size`]), as the ledger's state holds them.
fn adopted_params(slot: u64) -> ByronProtocolParameters {
    ByronProtocolParameters {
        script_version: 0,
        slot_duration: 20_000,
        max_block_size: 2_000_000,
        max_header_size: 2_000_000,
        max_tx_size: adopted_max_tx_size(slot),
        max_proposal_size: 700,
        mpc_thd: 20_000_000_000_000,
        heavy_del_thd: 300_000_000_000,
        update_vote_thd: 1_000_000_000_000,
        update_proposal_thd: 100_000_000_000_000,
        update_implicit: 10_000,
        soft_fork_rule: (900_000_000_000_000, 600_000_000_000_000, 50_000_000_000_000),
        tx_fee_policy: (155_381, (21_973, 500)),
        unlock_stake_epoch: u64::MAX,
    }
}

fn txin(spec: &str) -> TransactionInput {
    let (id, ix) = spec.split_once('#').expect("txid#ix");
    TransactionInput {
        transaction_id: Hash32::from_bytes(hex::decode(id).unwrap().try_into().unwrap()),
        index: ix.parse().unwrap(),
    }
}

fn corpus_utxo() -> Utxo {
    let text = std::fs::read_to_string(format!("{FIXTURES}/mainnet_tx_utxos.json")).unwrap();
    let json: serde_json::Value = serde_json::from_str(&text).unwrap();
    json.as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| {
            (
                txin(k),
                TransactionOutput {
                    address: Address::from_bytes(
                        &hex::decode(v["address"].as_str().unwrap()).unwrap(),
                    )
                    .expect("address"),
                    value: Value::lovelace(v["lovelace"].as_u64().unwrap()),
                    datum: dugite_primitives::transaction::OutputDatum::None,
                    script_ref: None,
                    is_legacy: true,
                    raw_cbor: None,
                },
            )
        })
        .collect()
}

fn corpus_blocks() -> Vec<(String, Block)> {
    let mut out = Vec::new();
    let text = std::fs::read_to_string(format!("{FIXTURES}/mainnet_tx_blocks.txt")).unwrap();
    for line in text.lines() {
        let (hash, hexblock) = line.split_once(' ').unwrap();
        let block = dugite_serialization::decode_block(&hex::decode(hexblock).unwrap())
            .unwrap_or_else(|e| panic!("{hash}: {e}"));
        out.push((hash.to_string(), block));
    }
    for n in [2, 4, 5, 6] {
        let hexblock = std::fs::read_to_string(format!("{FIXTURES}/pallas_byron{n}.hex")).unwrap();
        let block = dugite_serialization::decode_block(&hex::decode(hexblock.trim()).unwrap())
            .unwrap_or_else(|e| panic!("pallas_byron{n}: {e}"));
        out.push((format!("pallas_byron{n}"), block));
    }
    out
}

/// What `apply_block` does for a Byron block: one transaction at a time, each
/// seeing the outputs of the earlier ones.
fn apply_txs(txs: &[Transaction], utxo: &mut Utxo, env: ByronTxEnv) -> Result<(), ByronBlockError> {
    for tx in txs {
        let effect = apply_byron_block(
            std::slice::from_ref(tx),
            env,
            1,
            ByronApplyMode::ValidateAll,
            MAINNET_MAGIC,
            |i| utxo.get(i).cloned(),
        )?;
        for i in &effect.spent {
            utxo.remove(i);
        }
        for (i, o) in effect.created {
            utxo.insert(i, o);
        }
    }
    Ok(())
}

fn size_of(tx: &Transaction) -> u64 {
    tx.raw_cbor.as_ref().expect("a decoded Byron tx").len() as u64
}

fn is_redeem_spend(tx: &Transaction, utxo: &Utxo) -> bool {
    tx.body
        .inputs
        .iter()
        .all(|i| matches!(&utxo[i].address, Address::Byron(b) if b.is_redeem()))
}

/// The UTxO just before transaction `ti` of `block`, with every earlier
/// transaction of the block applied.
fn utxo_before(block: &Block, ti: usize) -> Utxo {
    let mut utxo = corpus_utxo();
    apply_txs(&block.transactions[..ti], &mut utxo, env(u64::MAX)).unwrap();
    utxo
}

/// `(block index, tx index, fee)` for every transaction of the corpus.
fn fees(blocks: &[(String, Block)]) -> Vec<(usize, usize, u64)> {
    let mut out = Vec::new();
    for (bi, (_, block)) in blocks.iter().enumerate() {
        for (ti, tx) in block.transactions.iter().enumerate() {
            let utxo = utxo_before(block, ti);
            let inputs: u64 = tx.body.inputs.iter().map(|i| utxo[i].value.coin.0).sum();
            let outputs: u64 = tx.body.outputs.iter().map(|o| o.value.coin.0).sum();
            out.push((bi, ti, inputs - outputs));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// The bytes
// ---------------------------------------------------------------------------

/// `raw_cbor` is the `ATxAux` annotation: the array head, the `Tx`, the
/// witnesses, exactly as they sit in the block.
#[test]
fn a_decoded_byron_tx_carries_the_whole_txaux_bytes() {
    let mut checked = 0;
    for (name, block) in corpus_blocks() {
        let wire = block.raw_cbor.as_ref().expect("raw block bytes");
        for tx in &block.transactions {
            let aux = tx.raw_cbor.as_ref().unwrap();
            let body = tx.raw_body_cbor.as_ref().unwrap();
            let wit = tx.raw_witness_cbor.as_ref().unwrap();
            assert_eq!(aux[0], 0x82, "{name}: array(2) head");
            assert_eq!(&aux[1..1 + body.len()], &body[..], "{name}: the Tx");
            assert_eq!(&aux[1 + body.len()..], &wit[..], "{name}: the witnesses");
            assert!(
                wire.windows(aux.len()).any(|w| w == aux.as_slice()),
                "{name}: the TxAux is a span of the block bytes"
            );
            assert!(aux.len() > body.len(), "{name}: witnesses add bytes");
            checked += 1;
        }
    }
    assert!(checked >= 140, "{checked} transactions");
}

// ---------------------------------------------------------------------------
// Positive controls: every real transaction passes the rule as Haskell has it
// ---------------------------------------------------------------------------

/// Every real mainnet transaction pays at least `a + ceiling (b * |TxAux|)`
/// (unless it only spends redeem outputs) and fits the genesis `maxTxSize`.
/// The margins are the evidence that the rule cannot falsely reject history.
#[test]
fn every_real_mainnet_tx_satisfies_the_txaux_rules() {
    let blocks = corpus_blocks();
    let policy = ByronFeePolicy::canonical();
    let (mut checked, mut redeem, mut tight) = (0, 0, 0);
    let (mut min_margin, mut max_size) = (u64::MAX, 0u64);
    for (bi, ti, fee) in fees(&blocks) {
        let (name, block) = &blocks[bi];
        let tx = &block.transactions[ti];
        let size = size_of(tx);
        max_size = max_size.max(size);
        if is_redeem_spend(tx, &utxo_before(block, ti)) {
            redeem += 1;
            continue;
        }
        let min = policy.min_fee(size).unwrap();
        assert!(
            fee >= min,
            "{name}: fee {fee} < minimum {min} over {size} B"
        );
        min_margin = min_margin.min(fee - min);
        if fee - min < 44 {
            tight += 1; // less than one byte of slack
        }
        checked += 1;
    }
    eprintln!(
        "txs checked={checked} redeem-exempt={redeem} within-one-byte-of-minimum={tight} \
         smallest margin={min_margin} lovelace, largest TxAux={max_size} bytes"
    );
    assert!(checked + redeem >= 140);
    // Real transactions pay EXACTLY the TxAux minimum (margin 0), so the
    // measure is byte-exact: any other size would have refused one of them.
    assert_eq!(min_margin, 0);
    // The genesis `maxTxSize` is 4096, yet a real epoch-120 transaction is 4525
    // bytes: the limit is the ADOPTED parameter (Byron's update system moved
    // it), which is why the ledger hands `ByronTxEnv` the adopted record. The
    // largest real TxAux is the tightest limit the corpus can hold to.
    assert_eq!(max_size, 4_525, "the largest real TxAux in the corpus");
    // Every real block applies under the ADOPTED parameters of its slot (4096,
    // 65536, 8192 by epoch range), with the fee policy from the same record.
    let (mut early, mut late) = (0, 0);
    for (name, block) in &blocks {
        let slot = block.slot().0;
        let env = ByronTxEnv::from_adopted(&adopted_params(slot));
        assert_eq!(env.max_tx_size, adopted_max_tx_size(slot));
        let mut utxo = corpus_utxo();
        apply_txs(&block.transactions, &mut utxo, env)
            .unwrap_or_else(|e| panic!("{name}: real block rejected at slot {slot}: {e}"));
        for tx in &block.transactions {
            assert!(size_of(tx) <= adopted_max_tx_size(slot), "{name}");
            if slot / 21_600 < 16 {
                early += tx.raw_cbor.as_ref().map_or(0, |_| 1);
            } else {
                late += 1;
            }
        }
    }
    assert!(
        early > 0 && late > 0,
        "both limits exercised: {early}/{late}"
    );
    // The genesis limit is not enough after the updates: the 4525-byte epoch-120
    // transaction is refused under 4096 and accepted under the adopted 8192.
    let (_, big) = blocks
        .iter()
        .find(|(_, b)| b.transactions.iter().any(|t| size_of(t) == max_size))
        .unwrap();
    let mut utxo = corpus_utxo();
    let err = apply_txs(&big.transactions, &mut utxo, env(4_096)).expect_err("4096");
    assert!(matches!(err.reason, ByronError::TxTooLarge { .. }), "{err}");
}

// ---------------------------------------------------------------------------
// RED/GREEN: the whole TxAux, not the body
// ---------------------------------------------------------------------------

/// A fee at the body-only minimum but below the `TxAux` minimum is refused; a
/// fee at exactly the `TxAux` minimum is accepted. The old code (sizing the
/// body only) accepted both.
#[test]
fn the_minimum_fee_is_over_the_txaux_not_the_body() {
    let blocks = corpus_blocks();
    let policy = ByronFeePolicy::canonical();
    let base = corpus_utxo();
    // The transaction with the most witness bytes whose first input comes from
    // the corpus (so its spent value can be changed) and which is not a redeem
    // spend.
    let (bi, ti, fee) = fees(&blocks)
        .into_iter()
        .filter(|&(bi, ti, _)| {
            let tx = &blocks[bi].1.transactions[ti];
            base.contains_key(&tx.body.inputs[0])
                && !is_redeem_spend(tx, &utxo_before(&blocks[bi].1, ti))
        })
        .max_by_key(|&(bi, ti, _)| {
            blocks[bi].1.transactions[ti]
                .raw_witness_cbor
                .as_ref()
                .unwrap()
                .len()
        })
        .expect("a transaction");
    let block = &blocks[bi].1;
    let tx = &block.transactions[ti];

    let aux_min = policy.min_fee(size_of(tx)).unwrap();
    let body_min = policy
        .min_fee(tx.raw_body_cbor.as_ref().unwrap().len() as u64)
        .unwrap();
    assert!(body_min < aux_min, "the witnesses must add to the minimum");
    assert!(fee >= aux_min);

    // Set the fee by lowering the value of the first spent output.
    let run = |target_fee: u64| {
        let mut utxo = utxo_before(block, ti);
        utxo.get_mut(&tx.body.inputs[0]).unwrap().value.coin.0 -= fee - target_fee;
        apply_txs(std::slice::from_ref(tx), &mut utxo, env(u64::MAX))
    };
    // Exactly the TxAux minimum: GREEN.
    run(aux_min).expect("a fee of exactly the TxAux minimum is valid");
    // One lovelace below it, but above what the body alone would need: RED.
    assert!(aux_min > body_min); // so `aux_min - 1` is still >= the body-only minimum
    let err = run(aux_min - 1)
        .expect_err("under the TxAux minimum")
        .reason;
    assert!(
        matches!(err, ByronError::FeeTooSmall { minimum, actual }
            if minimum == aux_min && actual == aux_min - 1),
        "{err:?}"
    );
    eprintln!(
        "tx in {}: body {} B (min {body_min}), TxAux {} B (min {aux_min}), real fee {fee}",
        blocks[bi].0,
        tx.raw_body_cbor.as_ref().unwrap().len(),
        size_of(tx)
    );
}

/// `TxValidationTxTooLarge`: `size <= maxTxSize` passes at the boundary and
/// fails one byte below; a limit that the BODY alone would meet still refuses.
#[test]
fn a_txaux_over_max_tx_size_is_refused() {
    let blocks = corpus_blocks();
    let (name, block) = blocks
        .iter()
        .find(|(_, b)| !b.transactions.is_empty())
        .unwrap();
    let tx = &block.transactions[0];
    let size = size_of(tx);
    let apply_with = |max: u64| {
        let mut utxo = corpus_utxo();
        apply_txs(std::slice::from_ref(tx), &mut utxo, env(max))
    };
    apply_with(size).unwrap_or_else(|e| panic!("{name}: at the limit: {e}"));
    let err = apply_with(size - 1).expect_err("one byte over").reason;
    assert!(
        matches!(err, ByronError::TxTooLarge { size: s, max } if s == size && max == size - 1),
        "{err:?}"
    );
    let body = tx.raw_body_cbor.as_ref().unwrap().len() as u64;
    assert!(body < size);
    assert!(matches!(
        apply_with(body).expect_err("body-sized limit").reason,
        ByronError::TxTooLarge { .. }
    ));
}
