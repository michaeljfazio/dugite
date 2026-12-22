//! A Conway transaction whose required signers (body key 14) are written as credentials is
//! refused where it enters the node: by the N2N TxSubmission2 server, so that it is neither
//! pooled nor forged, and by the block decoder BlockFetch runs, so that a block holding one is
//! never applied.
//!
//! Haskell (cardano-ledger 8af7a3a915, cardano-node 11.2.4): `ctbrReqSignerHashes ::
//! Set (KeyHash Guard)` (`Conway/TxBody.hs` L136, L229-234), so every element is a 28-byte
//! string. Only Dijkstra's `decodeGuards` reads credentials.
//!
//! Every transaction here is signed over the body it carries and pays its way: the form of key
//! 14 is the only thing wrong with it.

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash32};
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{Transaction, TransactionInput, VKeyWitness};

use super::body_binding_tests::forge_with;
use super::empty_witness_field_tests::{offer_n2n, wire, with_field};
use super::era_tag_tests::Harness;
use super::forge_snapshot::tests::{forge_and_apply, with_tip_in_epoch_4};
use super::mempool_capacity_tests::{fixture, ledger_with_funds, params, txin};
use super::startup_replay_tests::{output_to, signed_spend, spender};

const PV: u64 = 10;
const COIN: u64 = 10_000_000;

/// The value of key 14 in each refused form. The key hash is the spender's, so the signature
/// every transaction carries satisfies it.
fn refused_forms() -> Vec<(&'static str, Vec<u8>)> {
    let bare = key_hash();
    let key = [&[0x82, 0x00][..], &bare].concat();
    let script = [&[0x82, 0x01, 0x58, 0x1c][..], &[0x5c; 28]].concat();
    vec![
        ("a key credential", [&[0x81][..], &key].concat()),
        ("a script credential", [&[0x81][..], &script].concat()),
        (
            "a key hash, then a credential",
            [&[0x82][..], &bare, &script].concat(),
        ),
        (
            "a credential, then a key hash",
            [&[0x82][..], &script, &bare].concat(),
        ),
        (
            "a tagged set of a script credential",
            [&[0xd9, 0x01, 0x02, 0x81][..], &script].concat(),
        ),
    ]
}

/// The spender's key hash as a CBOR byte string.
fn key_hash() -> Vec<u8> {
    let hash = spender().verification_key().hash();
    [&[0x58, 0x1c][..], hash.as_bytes()].concat()
}

/// `[key hash]`, the form cardano-node takes.
fn accepted_form() -> Vec<u8> {
    [&[0x81][..], &key_hash()].concat()
}

/// A spend of `input` with `value` under body key 14, signed over that body.
fn spend_with_key_14(input: TransactionInput, value: &[u8]) -> Transaction {
    spend_with_field(input, COIN, 14, value)
}

/// The spender's spend of `input` (its `coin`, less the fee, goes back) with `key: value` added
/// to the body, signed over that body.
pub(super) fn spend_with_field(
    input: TransactionInput,
    coin: u64,
    key: u8,
    value: &[u8],
) -> Transaction {
    let sk = spender();
    let mut tx = signed_spend(&sk, input, coin);
    let body = with_field(&tx.raw_body_cbor.take().expect("body bytes"), key, value);
    tx.hash = blake2b_256(&body);
    tx.raw_body_cbor = Some(body);
    tx.witness_set.vkey_witnesses = vec![VKeyWitness {
        vkey: sk.verification_key().to_bytes().to_vec(),
        signature: sk.sign(tx.hash.as_bytes()),
    }];
    tx
}

/// Offer the transaction to the node's N2N server, then let the node forge from its pool.
/// Returns what the server said and whether the transaction is in the forged block.
async fn offered_then_forged(value: &[u8]) -> (Result<(), String>, bool) {
    let mut ls = ledger_with_funds(1, 0, 0, &params());
    ls.utxo
        .utxo_set
        .insert(txin(0, 0x12), output_to(&spender(), COIN));
    let slot = with_tip_in_epoch_4(&mut ls);
    let f = fixture(ls);
    let tx = spend_with_key_14(txin(0, 0x12), value);
    let id: Hash32 = tx.hash;
    let body = tx.raw_body_cbor.clone().expect("body bytes");
    let wits = dugite_serialization::encode_witness_set(&tx.witness_set);
    let served = offer_n2n(&f, id, &wire(&body, &wits)).await;
    let ls = f.validator.ledger.read().await;
    let (forged, verdict) = forge_and_apply(&f.mempool, &ls, slot);
    verdict.expect("the node's own ledger applies what it forged");
    let in_block = forged.contains(&id);
    if in_block {
        let pooled = f.mempool.get_tx(&id).expect("pooled");
        assert_eq!(
            pooled.raw_body_cbor.as_ref(),
            Some(&body),
            "the pool holds the body the peer sent"
        );
    }
    (served, in_block)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_conway_tx_with_a_credential_as_required_signer_is_neither_pooled_nor_forged() {
    // Control: the same transaction with the plain key hash is pooled and forged.
    let (served, forged) = offered_then_forged(&accepted_form()).await;
    served.expect("a plain key hash is taken");
    assert!(forged, "the transaction with a plain key hash is forged");

    let mut wrong = Vec::new();
    for (form, value) in refused_forms() {
        match offered_then_forged(&value).await {
            (Err(e), false) if e.contains("Required Signer Hashes") => {}
            (served, forged) => wrong.push(format!(
                "{form}: served {served:?}, in the forged block: {forged}"
            )),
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
async fn a_conway_block_with_a_credential_as_required_signer_is_never_applied() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let mut tip = h.bootstrap(Era::Conway, PV).await;
    let mut block_no = 1;
    let mut wrong = Vec::new();
    // The last round holds the plain key hash: that block applies.
    let rounds = refused_forms()
        .into_iter()
        .map(|(form, value)| (Some(form), value))
        .chain([(None, accepted_form())]);
    for (i, (form, value)) in rounds.enumerate() {
        let input = txin(i as u32, 0x5e);
        h.node
            .ledger_state
            .write()
            .await
            .utxo
            .utxo_set
            .insert(input.clone(), output_to(&spender(), COIN));
        let tx = spend_with_key_14(input, &value);
        let body = tx.raw_body_cbor.clone().expect("body bytes");
        let (slot, _) = h
            .honest_leader_block(Era::Conway, PV, tip.0 + 1, tip.0 + 200, block_no + 1, tip.1)
            .await;
        let cbor = forge_with(&mut h, slot, block_no + 1, tip.1, vec![tx]).await;
        assert!(
            cbor.windows(body.len()).any(|w| w == body),
            "the block holds the body as written"
        );
        let fetched =
            super::connection_lifecycle::decode_fetched_block(&cbor, h.node.byron_epoch_length);
        match (form, fetched) {
            (Some(_), Err(e)) if e.to_string().contains("Required Signer Hashes") => {}
            (Some(form), Err(e)) => {
                wrong.push(format!("{form}: refused for another reason: {e}"));
            }
            (None, Err(e)) => panic!("control: the block with a plain key hash: {e}"),
            (form, Ok(_)) => {
                let block = h.deliver(&cbor).await;
                let applied =
                    h.ledger_tip_point().await == Point::Specific(SlotNo(slot), *block.hash());
                match form {
                    None => assert!(applied, "control: the valid block applies"),
                    Some(form) => {
                        wrong.push(format!("{form}: decoded, applied to the ledger: {applied}"))
                    }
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
