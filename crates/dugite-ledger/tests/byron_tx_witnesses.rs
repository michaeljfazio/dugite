//! Byron-era transaction witnesses on REAL mainnet blocks.
//!
//! cardano-ledger `cardano-ledger-byron-1.3.0.0` (rev 30a3e666b84f), `Cardano/Chain/UTxO/Validation.hs`
//! L379-L394 `updateUTxOTxWitness` and L297-L323 `validateWitness`; see
//! `dugite_ledger::eras::byron_witness` for the quoted source.
//!
//! The corpus is `dugite-serialization/tests/fixtures/byron_blocks` (README
//! there): 42 mainnet Byron blocks carrying 143 transactions fetched over
//! node-to-node BlockFetch (epochs 1, 2, 10, 40, 80, 120, 160, 200, including the
//! two blocks that redeem AVVM vouchers) plus four mainnet blocks from the
//! `pallas` test data, and `mainnet_tx_utxos.json`, the output every input of those
//! transactions spends (address and value, from a public indexer). Nothing in
//! the corpus is edited; the tests below tamper in memory.
//!
//! Every test runs the code the node runs when it applies a Byron block from the
//! network: `apply_byron_block(.., ValidateAll, ..)` fed by the block decoder.

use std::collections::HashMap;

use dugite_ledger::eras::byron::{
    apply_byron_block, ByronApplyMode, ByronBlockError, ByronError, ByronFeePolicy, ByronTxEnv,
};
use dugite_ledger::eras::byron_witness::{decode_byron_witnesses, ByronInWitness};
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

fn txin(spec: &str) -> TransactionInput {
    let (id, ix) = spec.split_once('#').expect("txid#ix");
    TransactionInput {
        transaction_id: Hash32::from_bytes(hex::decode(id).unwrap().try_into().unwrap()),
        index: ix.parse().unwrap(),
    }
}

fn output(address_wire: &[u8], lovelace: u64) -> TransactionOutput {
    TransactionOutput {
        address: Address::from_bytes(address_wire).expect("address"),
        value: Value::lovelace(lovelace),
        datum: dugite_primitives::transaction::OutputDatum::None,
        script_ref: None,
        is_legacy: true,
        raw_cbor: None,
    }
}

/// Every output the corpus's transactions spend.
fn corpus_utxo() -> Utxo {
    let text = std::fs::read_to_string(format!("{FIXTURES}/mainnet_tx_utxos.json")).unwrap();
    let json: serde_json::Value = serde_json::from_str(&text).unwrap();
    json.as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| {
            (
                txin(k),
                output(
                    &hex::decode(v["address"].as_str().unwrap()).unwrap(),
                    v["lovelace"].as_u64().unwrap(),
                ),
            )
        })
        .collect()
}

/// `(name, block)` for every real mainnet Byron block in the corpus.
fn corpus_blocks() -> Vec<(String, Block)> {
    let mut out = Vec::new();
    let text = std::fs::read_to_string(format!("{FIXTURES}/mainnet_tx_blocks.txt")).unwrap();
    for line in text.lines() {
        let (hash, hexblock) = line.split_once(' ').unwrap();
        let block = dugite_serialization::decode_block(&hex::decode(hexblock).unwrap())
            .unwrap_or_else(|e| panic!("{hash}: {e}"));
        assert_eq!(
            block.hash().to_hex(),
            hash,
            "the decoded header hash must be the hash the chain gave the block"
        );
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
/// seeing the outputs of the earlier ones. `utxo` is updated.
fn apply_txs(
    txs: &[Transaction],
    utxo: &mut Utxo,
    mode: ByronApplyMode,
    magic: u64,
) -> Result<(), ByronBlockError> {
    for tx in txs {
        let effect = apply_byron_block(
            std::slice::from_ref(tx),
            ByronTxEnv {
                fee_policy: ByronFeePolicy::canonical(),
                // This file is about witnesses: the size rule is `byron_tx_aux_rules.rs`'s
                // (a real epoch-120 transaction is 4525 bytes, over the genesis 4096).
                max_tx_size: u64::MAX,
                protocol_magic: None,
            },
            1,
            mode,
            magic,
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

fn apply_block(
    block: &Block,
    base: &Utxo,
    mode: ByronApplyMode,
    magic: u64,
) -> Result<(), ByronBlockError> {
    let mut utxo = base.clone();
    apply_txs(&block.transactions, &mut utxo, mode, magic)
}

fn witnesses_of(tx: &Transaction) -> Vec<ByronInWitness> {
    decode_byron_witnesses(
        tx.raw_witness_cbor
            .as_deref()
            .expect("decoder keeps witnesses"),
    )
    .expect("real witnesses decode")
}

/// The first transaction in the corpus whose first witness satisfies `pred`.
fn find_tx(pred: impl Fn(&ByronInWitness) -> bool) -> (Block, usize) {
    for (_, b) in corpus_blocks() {
        for (i, tx) in b.transactions.iter().enumerate() {
            if witnesses_of(tx).first().is_some_and(&pred) {
                return (b, i);
            }
        }
    }
    panic!("no such transaction in the corpus");
}

fn is_vk(w: &ByronInWitness) -> bool {
    matches!(w, ByronInWitness::Vk { .. })
}
fn is_redeem(w: &ByronInWitness) -> bool {
    matches!(w, ByronInWitness::Redeem { .. })
}

fn expect_err(r: Result<(), ByronBlockError>) -> ByronError {
    r.expect_err("must be rejected").reason
}

// ---------------------------------------------------------------------------
// Positive controls: real chain data
// ---------------------------------------------------------------------------

#[test]
fn every_real_mainnet_byron_block_applies_in_validate_all() {
    let utxo = corpus_utxo();
    let blocks = corpus_blocks();
    let (mut txs, mut vk, mut redeem, mut full_pairs) = (0, 0, 0, 0);
    for (name, block) in &blocks {
        apply_block(block, &utxo, ByronApplyMode::ValidateAll, MAINNET_MAGIC)
            .unwrap_or_else(|e| panic!("{name}: a real, accepted block was rejected: {e}"));
        for tx in &block.transactions {
            txs += 1;
            let ws = witnesses_of(tx);
            if ws.len() == tx.body.inputs.len() {
                full_pairs += 1;
            }
            for w in ws {
                match w {
                    ByronInWitness::Vk { .. } => vk += 1,
                    ByronInWitness::Redeem { .. } => redeem += 1,
                }
            }
        }
    }
    // The corpus must actually exercise the check, both kinds of witness.
    assert!(txs >= 140, "corpus has {txs} transactions");
    assert!(vk >= 200, "{vk} verification-key witnesses");
    assert!(redeem >= 2, "{redeem} redeem witnesses (AVVM redemptions)");
    // Real transactions carry one witness per input.
    assert_eq!(full_pairs, txs);
}

// ---------------------------------------------------------------------------
// Negative tests: each one starts from a real, accepted transaction
// ---------------------------------------------------------------------------

#[test]
fn a_flipped_bit_in_a_vk_signature_is_rejected() {
    let (block, i) = find_tx(is_vk);
    let base = corpus_utxo();
    let mut txs = block.transactions.clone();
    // The first witness is `[0, #6.24(bytes(cbor [xpub, sig]))]`; the last byte
    // of the whole vector is inside the last witness's signature, so flip the
    // signature of the LAST witness and the error names that input.
    let n = witnesses_of(&txs[i]).len();
    let raw = txs[i].raw_witness_cbor.as_mut().unwrap();
    let last = raw.len() - 1;
    raw[last] ^= 0x01;
    let mut utxo = base;
    let err = expect_err(apply_txs(
        &txs,
        &mut utxo,
        ByronApplyMode::ValidateAll,
        MAINNET_MAGIC,
    ));
    assert!(
        matches!(err, ByronError::WitnessWrongSignature { input_index, sign_tag: 1 } if input_index == n - 1),
        "{err:?}"
    );
}

#[test]
fn a_flipped_bit_in_a_redeem_signature_is_rejected() {
    let (block, i) = find_tx(is_redeem);
    let mut txs = block.transactions.clone();
    let raw = txs[i].raw_witness_cbor.as_mut().unwrap();
    let last = raw.len() - 1;
    raw[last] ^= 0x80;
    let mut utxo = corpus_utxo();
    let err = expect_err(apply_txs(
        &txs,
        &mut utxo,
        ByronApplyMode::ValidateAll,
        MAINNET_MAGIC,
    ));
    assert!(
        matches!(err, ByronError::WitnessWrongSignature { sign_tag: 2, .. }),
        "{err:?}"
    );
}

#[test]
fn a_tampered_block_is_rejected_through_the_decoder() {
    // Tamper with the block's WIRE bytes (one bit in a witness signature), decode
    // it again, and apply: the whole decode -> raw witness -> verify path.
    let (block, i) = find_tx(is_vk);
    let wire = block.raw_cbor.clone().expect("raw block bytes");
    let raw_w = block.transactions[i].raw_witness_cbor.clone().unwrap();
    let at = wire
        .windows(raw_w.len())
        .position(|w| w == raw_w.as_slice())
        .expect("the witness bytes are a span of the block bytes");
    let mut bad = wire.clone();
    // A bit in the final signature byte of the first witness: re-derive its
    // offset from the decoded witness (its signature is the last 64 bytes of the
    // first witness's payload; search for them).
    let ByronInWitness::Vk { sig, .. } = witnesses_of(&block.transactions[i])[0].clone() else {
        unreachable!()
    };
    let off = at
        + raw_w
            .windows(64)
            .position(|w| w == sig.as_slice())
            .expect("signature bytes");
    bad[off + 10] ^= 0x04;
    let tampered = dugite_serialization::decode_block(&bad).expect("still decodes");
    let utxo = corpus_utxo();
    apply_block(&block, &utxo, ByronApplyMode::ValidateAll, MAINNET_MAGIC).expect("honest block");
    let err = expect_err(apply_block(
        &tampered,
        &utxo,
        ByronApplyMode::ValidateAll,
        MAINNET_MAGIC,
    ));
    assert!(
        matches!(err, ByronError::WitnessWrongSignature { .. }),
        "{err:?}"
    );
}

#[test]
fn a_witness_for_a_different_address_is_rejected() {
    // The signature is untouched and valid; the input's output is at someone
    // else's address, so the key does not hash to it.
    let (block, i) = find_tx(is_vk);
    let tx = &block.transactions[i];
    let mut utxo = corpus_utxo();
    let spent = &tx.body.inputs[0];
    let other = utxo
        .iter()
        .find(|(k, v)| *k != spent && v.address != utxo[spent].address)
        .map(|(_, v)| v.address.clone())
        .unwrap();
    utxo.get_mut(spent).unwrap().address = other;
    let err = expect_err(apply_txs(
        &block.transactions[..=i],
        &mut utxo,
        ByronApplyMode::ValidateAll,
        MAINNET_MAGIC,
    ));
    // an earlier transaction of the same block is checked first; it is honest
    assert!(
        matches!(err, ByronError::WitnessWrongKey { input_index: 0 }),
        "{err:?}"
    );
}

#[test]
fn a_vk_witness_on_a_redeem_address_and_the_reverse_are_rejected() {
    let base = corpus_utxo();
    let redeem_addr = {
        let (b, i) = find_tx(is_redeem);
        base[&b.transactions[i].body.inputs[0]].address.clone()
    };
    // vk witness, redeem address: the address TYPE differs
    let (b, i) = find_tx(is_vk);
    let mut utxo = base.clone();
    utxo.get_mut(&b.transactions[i].body.inputs[0])
        .unwrap()
        .address = redeem_addr;
    let e = expect_err(apply_txs(
        &b.transactions[..=i],
        &mut utxo,
        ByronApplyMode::ValidateAll,
        MAINNET_MAGIC,
    ));
    assert!(
        matches!(e, ByronError::WitnessWrongKey { input_index: 0 }),
        "{e:?}"
    );

    // redeem witness, pubkey address
    let vk_addr = {
        let (b, i) = find_tx(is_vk);
        base[&b.transactions[i].body.inputs[0]].address.clone()
    };
    let (b, i) = find_tx(is_redeem);
    let mut utxo = base;
    utxo.get_mut(&b.transactions[i].body.inputs[0])
        .unwrap()
        .address = vk_addr;
    let e = expect_err(apply_txs(
        &b.transactions[..=i],
        &mut utxo,
        ByronApplyMode::ValidateAll,
        MAINNET_MAGIC,
    ));
    assert!(
        matches!(e, ByronError::WitnessWrongKey { input_index: 0 }),
        "{e:?}"
    );
}

#[test]
fn the_wrong_protocol_magic_is_rejected_for_both_kinds_of_witness() {
    for pred in [is_vk as fn(&ByronInWitness) -> bool, is_redeem] {
        let (block, i) = find_tx(pred);
        let mut utxo = corpus_utxo();
        for magic in [1u64, 2, MAINNET_MAGIC + 1] {
            let mut u = utxo.clone();
            let e = expect_err(apply_txs(
                &block.transactions[..=i],
                &mut u,
                ByronApplyMode::ValidateAll,
                magic,
            ));
            assert!(
                matches!(e, ByronError::WitnessWrongSignature { .. }),
                "magic {magic}: {e:?}"
            );
        }
        apply_txs(
            &block.transactions[..=i],
            &mut utxo,
            ByronApplyMode::ValidateAll,
            MAINNET_MAGIC,
        )
        .unwrap();
    }
}

#[test]
fn the_witness_after_a_valid_one_is_checked_at_its_own_input() {
    // Haskell pairs witnesses with inputs by position: swap the first two
    // witnesses of a multi-input transaction and the first pair fails.
    let (block, i) = {
        let mut found = None;
        'o: for (_, b) in corpus_blocks() {
            for (i, tx) in b.transactions.iter().enumerate() {
                if tx.body.inputs.len() >= 2 {
                    let ws = witnesses_of(tx);
                    if ws.len() >= 2 && ws[0] != ws[1] {
                        found = Some((b, i));
                        break 'o;
                    }
                }
            }
        }
        found.expect("a multi-input transaction")
    };
    let ws = witnesses_of(&block.transactions[i]);
    // Rebuild the vector with witness 0 and 1 swapped, using the original bytes
    // of each witness.
    let raw = block.transactions[i].raw_witness_cbor.clone().unwrap();
    let spans = witness_spans(&raw);
    let mut swapped = raw[..spans[0].start].to_vec();
    swapped.extend_from_slice(&raw[spans[1].clone()]);
    swapped.extend_from_slice(&raw[spans[0].clone()]);
    for s in &spans[2..] {
        swapped.extend_from_slice(&raw[s.clone()]);
    }
    assert_eq!(decode_byron_witnesses(&swapped).unwrap().len(), ws.len());
    let mut txs = block.transactions.clone();
    txs[i].raw_witness_cbor = Some(swapped);
    let mut utxo = corpus_utxo();
    let e = expect_err(apply_txs(
        &txs,
        &mut utxo,
        ByronApplyMode::ValidateAll,
        MAINNET_MAGIC,
    ));
    // Both witnesses sign the same tx id, so the signatures verify; the KEY at
    // position 0 is input 1's.
    assert!(
        matches!(e, ByronError::WitnessWrongKey { input_index: 0 }),
        "{e:?}"
    );
}

/// Byte ranges of each witness inside a witness vector.
fn witness_spans(raw: &[u8]) -> Vec<std::ops::Range<usize>> {
    let mut d = minicbor::Decoder::new(raw);
    let n = d.array().unwrap();
    let mut spans = Vec::new();
    let mut count = 0;
    loop {
        if n.is_some_and(|n| count == n) {
            break;
        }
        if n.is_none() && d.datatype().unwrap() == minicbor::data::Type::Break {
            break;
        }
        let start = d.position();
        d.skip().unwrap();
        spans.push(start..d.position());
        count += 1;
    }
    spans
}

#[test]
fn witnesses_pair_with_inputs_by_position_and_zip_truncates_as_upstream() {
    // Haskell `zip addresses (V.toList witness)`: fewer witnesses than inputs
    // leaves the trailing inputs unchecked; more witnesses than inputs ignores
    // the extras; there is no length check anywhere. cardano-node accepts all of
    // these, so a node that rejected them would reject real chain history.
    let (block, i) = find_tx(is_vk);
    let base = corpus_utxo();
    let tx = &block.transactions[i];
    let raw = tx.raw_witness_cbor.clone().unwrap();
    let spans = witness_spans(&raw);

    // no witnesses at all
    let mut txs = block.transactions.clone();
    txs[i].raw_witness_cbor = Some(vec![0x80]);
    apply_txs(
        &txs,
        &mut base.clone(),
        ByronApplyMode::ValidateAll,
        MAINNET_MAGIC,
    )
    .expect("an empty witness vector pairs with nothing and is accepted upstream");

    // one extra witness (a copy of the last one) appended
    // (a DEFINITE vector: upstream reads the vector with `decodeListLen`)
    assert!(spans.len() < 23, "short vector");
    let mut extra = vec![0x80 | (spans.len() as u8 + 1)];
    for s in &spans {
        extra.extend_from_slice(&raw[s.clone()]);
    }
    extra.extend_from_slice(&raw[spans.last().unwrap().clone()]);
    let mut txs = block.transactions.clone();
    txs[i].raw_witness_cbor = Some(extra);
    apply_txs(
        &txs,
        &mut base.clone(),
        ByronApplyMode::ValidateAll,
        MAINNET_MAGIC,
    )
    .expect("extra witnesses are ignored upstream");
}

#[test]
fn a_malformed_witness_vector_is_a_decode_failure() {
    let (block, i) = find_tx(is_vk);
    let wit = |tag: u8, key: usize, sig: usize| -> Vec<u8> {
        // `[tag, #6.24(bytes(cbor [key, sig]))]` inside a one-element vector
        let mut inner = vec![0x82, 0x58, key as u8];
        inner.extend(vec![7u8; key]);
        inner.extend([0x58, sig as u8]);
        inner.extend(vec![9u8; sig]);
        let mut w = vec![0x81, 0x82, tag, 0xd8, 0x18, 0x58, inner.len() as u8];
        w.extend(inner);
        w
    };
    // sanity: a well-formed one decodes
    assert!(decode_byron_witnesses(&wit(0, 64, 64)).is_ok());
    assert!(decode_byron_witnesses(&wit(2, 32, 64)).is_ok());
    for (name, bad) in [
        ("unknown tag 1", wit(1, 64, 64)),
        ("unknown tag 3", wit(3, 64, 64)),
        ("63-byte key", wit(0, 63, 64)),
        ("redeem key of 64 bytes", wit(2, 64, 64)),
        ("63-byte signature", wit(0, 64, 63)),
        ("not an array", vec![0xa0]),
        ("witness not an array", vec![0x81, 0x80]),
    ] {
        let mut txs = block.transactions.clone();
        txs[i].raw_witness_cbor = Some(bad);
        let e = expect_err(apply_txs(
            &txs,
            &mut corpus_utxo(),
            ByronApplyMode::ValidateAll,
            MAINNET_MAGIC,
        ));
        assert!(matches!(e, ByronError::WitnessDecode(_)), "{name}: {e:?}");
    }
}

#[test]
fn the_witness_vector_is_definite_and_the_vk_key_head_is_canonical() {
    // `decodeVector` reads `decodeListLen` (definite only); a verification key
    // is `decodeBytesCanonical`. Both are decode failures upstream.
    let (block, i) = find_tx(is_vk);
    let good = block.transactions[i].raw_witness_cbor.clone().unwrap();
    assert_ne!(good[0], 0x9f, "real vectors are definite");
    let spans = witness_spans(&good);
    let mut indef = vec![0x9f];
    for s in &spans {
        indef.extend_from_slice(&good[s.clone()]);
    }
    indef.push(0xff);
    assert!(matches!(
        decode_byron_witnesses(&indef),
        Err(ByronError::WitnessDecode(_))
    ));
    // `58 40` -> `59 00 40` for the key inside the first witness
    let w = good[spans[0].clone()].to_vec();
    // rebuild the nested payload with the wide head
    let nested_start = w.iter().position(|b| *b == 0x58).unwrap(); // `58 <len>` of the tag-24 bytes
    let nested = &w[nested_start + 2..];
    let mut wide = vec![0x82, 0x59, 0x00, 0x40];
    wide.extend_from_slice(&nested[3..]);
    let mut rebuilt = w[..nested_start].to_vec();
    rebuilt.extend([0x58, wide.len() as u8]);
    rebuilt.extend(wide);
    let mut v = vec![0x81];
    v.extend(rebuilt);
    assert!(matches!(
        decode_byron_witnesses(&v),
        Err(ByronError::WitnessDecode(_))
    ));
}

#[test]
fn wide_heads_in_a_spent_addresses_attributes_do_not_change_its_root() {
    // `checkAddrSpendingData` hashes the RE-ENCODED attributes
    // (`encCBORAttributes`: definite map, minimal heads, ascending keys), not the
    // wire bytes; the decoder accepts wide heads (`decodeMapLen`, `decodeWord8`,
    // `decodeBytes`). So an address whose attributes were written with wide
    // heads is the same address and its witness must be accepted.
    use dugite_primitives::address::byron::ByronAddressPayload;
    use dugite_primitives::address::ByronAddress;

    fn widen(attrs: &[u8]) -> Vec<u8> {
        let mut d = minicbor::Decoder::new(attrs);
        let n = d.map().unwrap().unwrap();
        let mut out = vec![0xb8, n as u8]; // map head, 1-byte argument
        for _ in 0..n {
            let k = d.u8().unwrap();
            let v = d.bytes().unwrap();
            out.extend([0x18, k]); // key as a 1-byte-argument uint
            out.extend([0x59, 0, v.len() as u8]); // bytes head, 2-byte argument
            out.extend_from_slice(v);
        }
        out
    }

    let utxo = corpus_utxo();
    let (mut checked, mut with_attrs) = (0, 0);
    for (_, block) in corpus_blocks() {
        for tx in &block.transactions {
            if !tx.body.inputs.iter().all(|i| utxo.contains_key(i)) {
                continue; // spends an output created in the same block
            }
            let verify = |u: &Utxo| {
                dugite_ledger::eras::byron_witness::verify_byron_tx_witnesses(
                    tx,
                    |i| u.get(i).cloned(),
                    MAINNET_MAGIC,
                )
            };
            verify(&utxo).expect("honest");
            let mut wide = utxo.clone();
            for i in &tx.body.inputs {
                let Address::Byron(b) = &wide[i].address else {
                    panic!()
                };
                let mut p = ByronAddressPayload::from_wire_bytes(&b.payload).unwrap();
                if p.attributes != [0xa0] {
                    with_attrs += 1;
                }
                p.attributes = widen(&p.attributes);
                wide.get_mut(i).unwrap().address = Address::Byron(ByronAddress {
                    payload: p.to_wire_bytes(),
                });
            }
            verify(&wide).unwrap_or_else(|e| {
                panic!("wide-head attributes must hash as their minimal form: {e:?}")
            });
            checked += 1;
        }
    }
    assert!(checked >= 100, "{checked} transactions checked");
    assert!(with_attrs >= 1, "the corpus has addresses with attributes");
}

#[test]
fn replay_does_not_verify_witnesses() {
    // `reapply` (`NoTxValidation`) skips the check; so does ApplyOnly.
    let (block, i) = find_tx(is_vk);
    let mut txs = block.transactions.clone();
    let raw = txs[i].raw_witness_cbor.as_mut().unwrap();
    let last = raw.len() - 1;
    raw[last] ^= 0x01;
    apply_txs(
        &txs,
        &mut corpus_utxo(),
        ByronApplyMode::ApplyOnly,
        MAINNET_MAGIC,
    )
    .expect("ApplyOnly does not verify");
    assert!(apply_txs(
        &txs,
        &mut corpus_utxo(),
        ByronApplyMode::ValidateAll,
        MAINNET_MAGIC
    )
    .is_err());
}

#[test]
fn a_missing_input_is_reported_before_any_witness_is_looked_at() {
    let (block, i) = find_tx(is_vk);
    let mut utxo = corpus_utxo();
    utxo.remove(block.transactions[i].body.inputs.last().unwrap());
    let mut txs = block.transactions.clone();
    let raw = txs[i].raw_witness_cbor.as_mut().unwrap();
    let last = raw.len() - 1;
    raw[last] ^= 0x01; // would also be a signature failure
    let e = expect_err(apply_txs(
        &txs,
        &mut utxo,
        ByronApplyMode::ValidateAll,
        MAINNET_MAGIC,
    ));
    assert!(matches!(e, ByronError::InputNotFound(_)), "{e:?}");
}

/// The same through `LedgerState::apply_block` (what the node calls), with the
/// network magic the ledger carries. A lone mid-chain block cannot satisfy the
/// block-signature or delegation checks that follow the UTxO step (the
/// delegation state is not the chain's), so the honest block is expected to
/// pass the transaction stage and stop later; the tampered one stops AT it.
#[test]
fn block_apply_enforces_witnesses_with_the_ledgers_network_magic() {
    use dugite_ledger::state::{BlockValidationMode, LedgerError, LedgerState};
    use dugite_primitives::protocol_params::ProtocolParameters;

    let (block, i) = find_tx(is_redeem);
    let mut tampered = block.clone();
    let raw = tampered.transactions[i].raw_witness_cbor.as_mut().unwrap();
    let last = raw.len() - 1;
    raw[last] ^= 0x01;

    let fresh = |magic: u64| {
        let mut st = LedgerState::new(ProtocolParameters::mainnet_defaults());
        st.network_magic = magic;
        for (k, v) in corpus_utxo() {
            st.utxo.utxo_set.insert(k, v);
        }
        st
    };
    let stage = |r: Result<(), LedgerError>| match r {
        Err(LedgerError::BlockTxValidationFailed { errors, .. }) => errors,
        Err(other) => format!("later stage: {other}"),
        Ok(()) => "applied".to_string(),
    };

    let honest = stage(fresh(MAINNET_MAGIC).apply_block(&block, BlockValidationMode::ValidateAll));
    assert!(
        !honest.contains("witness"),
        "an honest block must pass the witness stage: {honest}"
    );
    let bad = stage(fresh(MAINNET_MAGIC).apply_block(&tampered, BlockValidationMode::ValidateAll));
    assert!(bad.contains("wrong signature"), "{bad}");
    let wrong_magic = stage(fresh(1).apply_block(&block, BlockValidationMode::ValidateAll));
    assert!(wrong_magic.contains("wrong signature"), "{wrong_magic}");
    let replay = stage(fresh(MAINNET_MAGIC).apply_block(&tampered, BlockValidationMode::ApplyOnly));
    assert!(!replay.contains("witness"), "{replay}");
}

#[test]
fn an_address_claiming_the_other_type_with_the_witness_key_root_is_rejected() {
    // `checkAddrSpendingData` requires the address TYPE to equal the spending
    // data's type as well as the root to match: an address whose root is the
    // key's (type 0) root but whose type byte says "redeem" is not the key's
    // address. Crafted here from a real one.
    use dugite_primitives::address::byron::{ByronAddrType, ByronAddressPayload};
    use dugite_primitives::address::ByronAddress;
    let (block, i) = find_tx(is_vk);
    let tx = &block.transactions[i];
    let mut utxo = corpus_utxo();
    let spent = tx.body.inputs[0].clone();
    let Address::Byron(b) = &utxo[&spent].address else {
        panic!()
    };
    let mut payload = ByronAddressPayload::from_wire_bytes(&b.payload).unwrap();
    assert_eq!(payload.addr_type, ByronAddrType::PubKey);
    payload.addr_type = ByronAddrType::Redeem;
    utxo.get_mut(&spent).unwrap().address = Address::Byron(ByronAddress {
        payload: payload.to_wire_bytes(),
    });
    let e = expect_err(apply_txs(
        &block.transactions[..=i],
        &mut utxo,
        ByronApplyMode::ValidateAll,
        MAINNET_MAGIC,
    ));
    assert!(
        matches!(e, ByronError::WitnessWrongKey { input_index: 0 }),
        "{e:?}"
    );
}

/// `UTxO/TxWitness.hs` L136-L140 `recoverSigData = hashDecoded atx`: a witness
/// signs the hash of the ORIGINAL `Tx` bytes, not the transaction id
/// (`UTxO/UTxO.hs` L176-L188 `txId`, a hash of the re-encoded `Tx`), and the two
/// differ for a `Tx` whose output address is not canonically encoded.
///
/// Construction: the corpus holds no such transaction, so the stored id is set
/// directly to a value that is not the raw-bytes hash. The real witnesses were
/// signed over the raw bytes, so they must verify whatever `tx.hash` says.
#[test]
fn witnesses_sign_the_hash_of_the_original_tx_bytes_not_the_stored_id() {
    let (block, i) = find_tx(is_vk);
    let base = corpus_utxo();
    let mut txs = block.transactions.clone();

    let raw = txs[i]
        .raw_body_cbor
        .clone()
        .expect("decoder keeps tx bytes");
    assert_eq!(
        txs[i].hash,
        dugite_primitives::hash::blake2b_256(&raw),
        "premise: the id is the raw-bytes hash before the test edits it"
    );
    txs[i].hash = Hash32::from_bytes([0xAB; 32]);
    assert_ne!(txs[i].hash, dugite_primitives::hash::blake2b_256(&raw));

    // Through the Byron block-apply path, ValidateAll: the witness stage must
    // pass. A later stage may still look at the id, so only witness errors
    // are excluded.
    let mut utxo = base.clone();
    if let Err(e) = apply_txs(&txs, &mut utxo, ByronApplyMode::ValidateAll, MAINNET_MAGIC) {
        assert!(
            !matches!(
                e.reason,
                ByronError::WitnessWrongSignature { .. } | ByronError::WitnessWrongKey { .. }
            ),
            "witnesses signed over the original bytes must verify: {e:?}"
        );
    }

    // The other direction: leave the id as it was, but change the original
    // bytes. The witnesses no longer sign them, so they are refused, even
    // though the unchanged id is the hash the witnesses DID sign.
    let mut txs = block.transactions.clone();
    let id_before = txs[i].hash;
    let n = txs[i].raw_body_cbor.as_ref().unwrap().len();
    txs[i].raw_body_cbor.as_mut().unwrap()[n - 1] ^= 0x01;
    assert_eq!(txs[i].hash, id_before);
    let mut utxo = base;
    let err = expect_err(apply_txs(
        &txs,
        &mut utxo,
        ByronApplyMode::ValidateAll,
        MAINNET_MAGIC,
    ));
    assert!(
        matches!(err, ByronError::WitnessWrongSignature { sign_tag: 1, .. }),
        "{err:?}"
    );
}
