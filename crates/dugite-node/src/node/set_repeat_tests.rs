//! A Conway transaction with one value twice in a set, written in two encodings, is refused
//! where it enters the node: by the N2N TxSubmission2 server, so that it is neither pooled nor
//! forged, and by the block decoder BlockFetch runs, so that a block holding one is never applied.
//!
//! Haskell (cardano-ledger 8af7a3a915, cardano-node 11.2.4): from decoder version 9 a set is
//! refused when it has fewer distinct decoded VALUES than elements
//! (`Binary/Decoding/Decoder.hs` L1028-1075).
//!
//! Every transaction here is signed over the body it carries and pays its way.

use dugite_ledger::LedgerState;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::TransactionInput;
use dugite_primitives::value::Lovelace;

use super::body_binding_tests::forge_with;
use super::empty_witness_field_tests::{offer_n2n, wire};
use super::era_tag_tests::Harness;
use super::forge_snapshot::tests::{forge_and_apply, with_tip_in_epoch_4};
use super::mempool_capacity_tests::{fixture, ledger_with_funds, params, txin};
use super::required_signer_form_tests::spend_with_field;
use super::startup_replay_tests::{output_to, spender};

const PV: u64 = 10;
const COIN: u64 = 10_000_000;
/// The tag of the referenced output's transaction id.
const REFERENCED: u8 = 0x33;

/// The spender's key hash as a byte string, with the shortest length head or a two-byte one.
fn key_hash(wide: bool) -> Vec<u8> {
    let head: &[u8] = if wide {
        &[0x59, 0x00, 0x1c]
    } else {
        &[0x58, 0x1c]
    };
    [head, spender().verification_key().hash().as_bytes()].concat()
}

/// The spender's reward account.
fn account() -> Vec<u8> {
    [&[0xe0][..], spender().verification_key().hash().as_bytes()].concat()
}

/// A registration of the spender's own pool; its margin is `margin`, a fraction equal to zero.
fn pool_registration(margin: [u8; 2]) -> Vec<u8> {
    let mut c = [&[0x8a, 0x03][..], &key_hash(false), &[0x58, 0x20]].concat();
    c.extend([0x7f; 32]); // VRF key hash
    c.extend([0x00, 0x1a, 0x3b, 0x9a, 0xca, 0x00]); // pledge 0, cost 1000 ada
    c.extend([0xd8, 0x1e, 0x82, margin[0], margin[1]]);
    c.extend([0x58, 0x1d]);
    c.extend(account());
    c.push(0x81);
    c.extend(key_hash(false)); // owners
    c.extend([0x80, 0xf6]); // relays, metadata
    c
}

/// An info action that returns its deposit to the spender's account.
fn proposal(wide: bool, deposit: u64) -> Vec<u8> {
    let mut p = vec![0x84, 0x1b];
    p.extend(deposit.to_be_bytes());
    p.extend(if wide {
        &[0x59, 0x00, 0x1d][..]
    } else {
        &[0x58, 0x1d]
    });
    p.extend(account());
    p.extend([0x81, 0x06, 0x82, 0x60, 0x58, 0x20]);
    p.extend([5; 32]);
    p
}

/// One kind of field: an element in two encodings, and what one and two of them cost in
/// deposits. The second registration of a pool pays none.
struct Field {
    name: &'static str,
    key: u8,
    element: [Vec<u8>; 2],
    deposits: [u64; 2],
}

fn fields(p: &ProtocolParameters) -> Vec<Field> {
    let (pool, action) = (p.pool_deposit.0, p.gov_action_deposit.0);
    let referenced = txin(0, REFERENCED).transaction_id;
    let reference = |index: &[u8]| [&[0x82, 0x58, 0x20][..], referenced.as_bytes(), index].concat();
    vec![
        Field {
            name: "required signers",
            key: 14,
            element: [key_hash(false), key_hash(true)],
            deposits: [0, 0],
        },
        Field {
            name: "reference inputs",
            key: 18,
            element: [reference(&[0x00]), reference(&[0x18, 0x00])],
            deposits: [0, 0],
        },
        Field {
            name: "certificates",
            key: 4,
            element: [pool_registration([0, 1]), pool_registration([0, 2])],
            deposits: [pool, pool],
        },
        Field {
            name: "proposals",
            key: 20,
            element: [proposal(false, action), proposal(true, action)],
            deposits: [action, 2 * action],
        },
    ]
}

impl Field {
    /// A tagged set of the element, once or in both encodings, and the deposits it takes.
    fn set(&self, repeated: bool) -> (Vec<u8>, u64) {
        let n = 1 + usize::from(repeated);
        let mut v = vec![0xd9, 0x01, 0x02, 0x80 | n as u8];
        v.extend(self.element[..n].concat());
        (v, self.deposits[n - 1])
    }
}

/// What the transactions need of the ledger: the input, which holds `deposits` on top of the
/// change, the referenced output and the spender's reward account.
fn fund(ls: &mut LedgerState, input: TransactionInput, deposits: u64) {
    ls.utxo
        .utxo_set
        .insert(input, output_to(&spender(), COIN + deposits));
    ls.utxo
        .utxo_set
        .insert(txin(0, REFERENCED), output_to(&spender(), COIN));
    let account = LedgerState::reward_account_to_hash(&account());
    ls.certs.reward_accounts.insert(account, Lovelace(0));
}

/// Offer the transaction to the node's N2N server, then let the node forge from its pool.
async fn offered_then_forged(field: &Field, repeated: bool) -> (Result<(), String>, bool) {
    let (value, deposits) = field.set(repeated);
    let mut ls = ledger_with_funds(1, 0, 0, &params());
    fund(&mut ls, txin(0, 0x12), deposits);
    let slot = with_tip_in_epoch_4(&mut ls);
    let f = fixture(ls);
    let tx = spend_with_field(txin(0, 0x12), COIN, field.key, &value);
    let wits = dugite_serialization::encode_witness_set(&tx.witness_set);
    let bytes = wire(tx.raw_body_cbor.as_ref().expect("body bytes"), &wits);
    let served = offer_n2n(&f, tx.hash, &bytes).await;
    let ls = f.validator.ledger.read().await;
    let (forged, verdict) = forge_and_apply(&f.mempool, &ls, slot);
    verdict.expect("the node's own ledger applies what it forged");
    (served, forged.contains(&tx.hash))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repeat_in_two_encodings_is_neither_pooled_nor_forged() {
    let mut wrong = Vec::new();
    for field in fields(&params()) {
        let (served, forged) = offered_then_forged(&field, false).await;
        assert!(forged, "control: one of the {}: {served:?}", field.name);
        match offered_then_forged(&field, true).await {
            (Err(e), false) if e.contains("duplicate element") => {}
            (served, forged) => wrong.push(format!(
                "{}: served {served:?}, in the forged block: {forged}",
                field.name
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
async fn a_block_with_a_repeat_in_two_encodings_is_never_applied() {
    let count = fields(&params()).len();
    let mut wrong = Vec::new();
    for i in 0..count {
        for repeated in [false, true] {
            let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
            let tip = h.bootstrap(Era::Conway, PV).await;
            let input = txin(0, 0x5e);
            let (field, value) = {
                let mut ls = h.node.ledger_state.write().await;
                let field = fields(&ls.epochs.protocol_params).swap_remove(i);
                let (value, deposits) = field.set(repeated);
                fund(&mut ls, input.clone(), deposits);
                (field, value)
            };
            let tx = spend_with_field(input, COIN, field.key, &value);
            let (slot, _) = h
                .honest_leader_block(Era::Conway, PV, tip.0 + 1, tip.0 + 200, 2, tip.1)
                .await;
            let cbor = forge_with(&mut h, slot, 2, tip.1, vec![tx]).await;
            assert!(
                cbor.windows(value.len()).any(|w| w == value),
                "the block holds the field as written"
            );
            let fetched =
                super::connection_lifecycle::decode_fetched_block(&cbor, h.node.byron_epoch_length);
            match fetched {
                Err(e) if repeated && e.to_string().contains("duplicate element") => continue,
                Err(e) => panic!("{}, repeated: {repeated}: {e}", field.name),
                Ok(_) => {}
            }
            let block = h.deliver(&cbor).await;
            let applied =
                h.ledger_tip_point().await == Point::Specific(SlotNo(slot), *block.hash());
            if repeated {
                wrong.push(format!(
                    "{}: decoded, applied to the ledger: {applied}",
                    field.name
                ));
            } else {
                assert!(applied, "control: one of the {} applies", field.name);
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
