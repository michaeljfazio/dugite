//! A transaction whose witness set carries an EMPTY vkey, native-script, bootstrap or datum
//! field is refused where it enters the node: by the N2N TxSubmission2 server, so that it is
//! neither pooled nor forged, and by the block decoder BlockFetch runs, so that a block holding
//! one is never applied.
//!
//! Haskell (cardano-ledger 8af7a3a915, cardano-node 11.2.4): from decoder version 9 the fields
//! 0, 1, 2 and 4 decode with `decodeNonEmptyList` (`Alonzo/TxWits.hs` L632-636, L711-714,
//! L351-355), which fails with "Empty list found, expected non-empty".
//!
//! Witnesses are not part of the transaction id, so anyone who relays a valid transaction can
//! add such a field to it: every transaction here is a fully valid one plus the empty field.

use std::sync::Arc;
use std::time::Duration;

use dugite_network::protocol::txsubmission::{
    decode_message, encode_message, TxIdAndSize, TxSubmissionMessage,
};
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::block::Point;
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224_tagged, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{
    NativeScript, Transaction, TransactionInput, TransactionOutput,
};
use tokio_util::bytes::Bytes;

use super::body_binding_tests::forge_with;
use super::era_tag_tests::Harness;
use super::forge_snapshot::tests::{forge_and_apply, with_tip_in_epoch_4};
use super::mempool_capacity_tests::{
    fixture, ledger_with_funds, params, tx_bytes, txin, Fixture, Shape, CONWAY,
};
use super::serve::LedgerTxValidator;
use super::startup_replay_tests::{output_to, signed_spend, spender};

const PV: u64 = 10;
/// The four fields, by witness-set key.
const FIELDS: [(u8, &str); 4] = [
    (0, "vkey witnesses"),
    (1, "native scripts"),
    (2, "bootstrap witnesses"),
    (4, "datums"),
];
/// Every wire form of an empty list or set.
const EMPTY: [(&[u8], &str); 4] = [
    (&[0x80], "bare"),
    (&[0x9f, 0xff], "bare indefinite"),
    (&[0xd9, 0x01, 0x02, 0x80], "tagged"),
    (&[0xd9, 0x01, 0x02, 0x9f, 0xff], "tagged indefinite"),
];

/// `all []`: satisfied with no signature.
fn no_signature_script() -> NativeScript {
    NativeScript::ScriptAll(vec![])
}

/// An output only [`no_signature_script`] locks: spending it needs no vkey witness, so an empty
/// field 0 is the only thing wrong with a transaction that carries one.
pub(super) fn script_locked(coin: u64) -> TransactionOutput {
    TransactionOutput {
        address: Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Testnet,
            payment: Credential::Script(blake2b_224_tagged(0, &[0x82, 0x01, 0x80])),
        }),
        ..output_to(&spender(), coin)
    }
}

/// A spend of a [`script_locked`] output, witnessed by the script alone.
fn script_spend(input: TransactionInput, coin: u64) -> Transaction {
    let mut tx = signed_spend(&spender(), input, coin);
    tx.witness_set.vkey_witnesses.clear();
    tx.witness_set.native_scripts = vec![no_signature_script()];
    tx
}

/// `wits`, a definite witness-set map, with the entry `key: value` added.
pub(super) fn with_field(wits: &[u8], key: u8, value: &[u8]) -> Vec<u8> {
    assert!((0xa0..0xb7).contains(&wits[0]), "a short definite map");
    let mut out = vec![wits[0] + 1];
    out.extend_from_slice(&wits[1..]);
    out.push(key);
    out.extend_from_slice(value);
    out
}

/// The wire form `[body, wits, true, null]`.
pub(super) fn wire(body: &[u8], wits: &[u8]) -> Vec<u8> {
    [&[0x84][..], body, wits, &[0xf5, 0xf6]].concat()
}

/// A valid transaction for `key` as `(id, body, witness set)`, and the pool and ledger it is
/// valid against.
fn valid_tx(key: u8) -> (Fixture, u64, Hash32, Vec<u8>, Vec<u8>) {
    let p = params();
    let mut ls = ledger_with_funds(1, 0, 0, &p);
    let bytes = if key == 0 {
        ls.utxo
            .utxo_set
            .insert(txin(0, 0x12), script_locked(10_000_000));
        dugite_serialization::encode_transaction(&script_spend(txin(0, 0x12), 10_000_000))
    } else {
        let shape = Shape {
            fee: 1_000_000,
            ex_units: None,
            reference_inputs: 0,
            datum_len: 0,
        };
        tx_bytes(0, shape, &p)
    };
    let slot = with_tip_in_epoch_4(&mut ls);
    let tx = dugite_serialization::decode_transaction(CONWAY, &bytes).expect("valid");
    (
        fixture(ls),
        slot,
        tx.hash,
        tx.raw_body_cbor.expect("body bytes"),
        tx.raw_witness_cbor.expect("witness bytes"),
    )
}

/// A peer offers `bytes` as the transaction `id` to the node's own N2N TxSubmission2 server.
/// Returns once the server asked for more or ended; the error is the server's.
pub(super) async fn offer_n2n(f: &Fixture, id: Hash32, bytes: &[u8]) -> Result<(), String> {
    let (egress_tx, mut egress) = tokio::sync::mpsc::channel(64);
    let (ingress, ingress_rx) = tokio::sync::mpsc::channel(64);
    let mut channel = dugite_network::MuxChannel::new(
        4,
        dugite_network::Direction::ResponderDir,
        egress_tx,
        ingress_rx,
        1024 * 1024,
        Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    );
    let validator: Arc<dyn dugite_network::TxValidator> = Arc::new(LedgerTxValidator {
        ledger: f.validator.ledger.clone(),
        slot_config: f.validator.slot_config,
        metrics: f.metrics.clone(),
        mempool: Some(f.mempool.clone()),
        network: NetworkId::Testnet,
        era_history: f.validator.era_history.clone(),
    });
    let (mempool, metrics) = (f.mempool.clone(), f.metrics.clone());
    let server = tokio::spawn(async move {
        super::connection_lifecycle::run_n2n_txsubmission_server(
            "127.0.0.1:3001".parse().unwrap(),
            &mut channel,
            mempool,
            metrics,
            validator,
            // `NoTxSubmissionInitDelay`: these tests are not about the wait.
            std::time::Duration::ZERO,
        )
        .await
    });
    let announced = TxIdAndSize {
        era_id: CONWAY as u8,
        tx_id: *id.as_bytes(),
        size_in_bytes: bytes.len() as u32 + 8,
    };
    let body = (CONWAY as u8, *id.as_bytes(), bytes.to_vec());
    // The server asks for more ids right behind the tx, so the answer to the tx is the request
    // after the one that the empty `MsgReplyTxIds` answers.
    for msg in [
        TxSubmissionMessage::MsgInit,
        TxSubmissionMessage::MsgReplyTxIds(vec![announced]),
        reply_txs(body),
        TxSubmissionMessage::MsgReplyTxIds(vec![]),
    ] {
        let last = matches!(&msg, TxSubmissionMessage::MsgReplyTxIds(ids) if ids.is_empty());
        let sent = ingress.send(Bytes::from(encode_message(&msg))).await;
        assert!(last || sent.is_ok(), "the server is listening");
        let answer = tokio::time::timeout(Duration::from_secs(20), egress.recv())
            .await
            .expect("the server answers or ends");
        match answer {
            Some((_, _, m)) => {
                decode_message(m.as_ref()).expect("a message");
            }
            None => {
                assert!(last, "the server ended before the transaction was sent");
                let ended = server.await.expect("no panic");
                return Err(format!("{:?}", ended.expect_err("a refusal")));
            }
        }
    }
    server.abort();
    Ok(())
}

fn reply_txs((era, _id, bytes): (u8, [u8; 32], Vec<u8>)) -> TxSubmissionMessage {
    TxSubmissionMessage::MsgReplyTxs(vec![(era, bytes)])
}

/// Offer the valid transaction of `key` with `extra` appended to its witness set. `Some` is the
/// witness bytes of it in the block the node then forges.
async fn offered_then_forged(
    key: u8,
    extra: Option<&[u8]>,
) -> (Result<(), String>, Option<String>) {
    let (f, slot, id, body, wits) = valid_tx(key);
    let wits = extra.map_or(wits.clone(), |v| with_field(&wits, key, v));
    let served = offer_n2n(&f, id, &wire(&body, &wits)).await;
    let ls = f.validator.ledger.read().await;
    let (forged, verdict) = forge_and_apply(&f.mempool, &ls, slot);
    verdict.expect("the node's own ledger applies what it forged");
    let in_block = forged.contains(&id).then(|| {
        let tx = f.mempool.get_tx(&id).expect("pooled");
        let segment = dugite_serialization::encode_witness_sets_segment(std::slice::from_ref(&tx));
        assert_eq!(
            segment[1..],
            wits,
            "the forge writes the bytes the peer sent"
        );
        hex::encode(&wits[..wits.len().min(6)])
    });
    (served, in_block)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peers_tx_with_an_empty_witness_field_is_neither_pooled_nor_forged() {
    let mut wrong = Vec::new();
    for (key, field) in FIELDS {
        // Control: the same transaction as its author wrote it is pooled and forged.
        let (served, forged) = offered_then_forged(key, None).await;
        served.unwrap_or_else(|e| panic!("{field}: the valid transaction: {e}"));
        assert!(forged.is_some(), "{field}: the valid transaction is forged");

        for (empty, form) in EMPTY {
            let (served, forged) = offered_then_forged(key, Some(empty)).await;
            match (served, forged) {
                (Err(e), None) if e.contains("expected non-empty") => {}
                (served, forged) => wrong.push(format!(
                    "field {key} ({field}), {form}: served {served:?}, in the forged block: {forged:?}"
                )),
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// Blocks a pool forged with such a transaction, through the decoder BlockFetch runs and then,
/// if that takes the block, the node's apply path.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_with_an_empty_witness_field_is_never_applied() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let mut tip = h.bootstrap(Era::Conway, PV).await;
    let mut block_no = 1;
    let mut wrong = Vec::new();
    // The last round adds nothing: that block applies.
    for (i, extra) in FIELDS.iter().map(Some).chain([None]).enumerate() {
        let input = txin(i as u32, 0x5e);
        let key = extra.map_or(1, |(k, _)| *k);
        let (output, mut tx) = if key == 0 {
            (
                script_locked(10_000_000),
                script_spend(input.clone(), 10_000_000),
            )
        } else {
            (
                output_to(&spender(), 10_000_000),
                signed_spend(&spender(), input.clone(), 10_000_000),
            )
        };
        h.node
            .ledger_state
            .write()
            .await
            .utxo
            .utxo_set
            .insert(input, output);
        let wits = dugite_serialization::decode_transaction(
            CONWAY,
            &dugite_serialization::encode_transaction(&tx),
        )
        .expect("valid")
        .raw_witness_cbor
        .expect("witness bytes");
        tx.raw_witness_cbor = Some(match extra {
            Some((key, _)) => with_field(&wits, *key, &[0x80]),
            None => wits,
        });
        let (slot, _) = h
            .honest_leader_block(Era::Conway, PV, tip.0 + 1, tip.0 + 200, block_no + 1, tip.1)
            .await;
        let cbor = forge_with(&mut h, slot, block_no + 1, tip.1, vec![tx]).await;
        let fetched =
            super::connection_lifecycle::decode_fetched_block(&cbor, h.node.byron_epoch_length);
        match (extra, fetched) {
            (Some(_), Err(e)) if e.to_string().contains("expected non-empty") => {}
            (None, Err(e)) => panic!("control: the block without an empty field: {e}"),
            (Some((key, field)), Err(e)) => {
                wrong.push(format!(
                    "field {key} ({field}): refused for another reason: {e}"
                ));
            }
            (extra, Ok(_)) => {
                let block = h.deliver(&cbor).await;
                let applied =
                    h.ledger_tip_point().await == Point::Specific(SlotNo(slot), *block.hash());
                match extra {
                    None => assert!(applied, "control: the valid block applies"),
                    Some((key, field)) => wrong.push(format!(
                        "field {key} ({field}): decoded, applied to the ledger: {applied}"
                    )),
                }
                if applied {
                    tip = (slot, *block.hash());
                    block_no += 1;
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}
