//! A Conway transaction with one value twice in a set, written in two encodings, is refused
//! where it enters the node: by the N2N TxSubmission2 server, so that it is neither pooled nor
//! forged, and by the block decoder BlockFetch runs, so that a block holding one is never applied.
//!
//! Haskell (cardano-ledger 8af7a3a915, cardano-node 11.2.4): from decoder version 9 a set is
//! refused when it has fewer distinct decoded VALUES than elements
//! (`Binary/Decoding/Decoder.hs` L1028-1075).
//!
//! A repeated datum or native script is no such refusal in Conway: the last test covers it.
//!
//! Every transaction here is signed over the body it carries and pays its way.

use dugite_ledger::LedgerState;
use dugite_network::protocol::local_tx_submission::server::LocalTxSubmissionServer;
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{ExUnits, OutputDatum, TransactionInput};
use dugite_primitives::value::Lovelace;
use tokio_util::bytes::Bytes;

use super::body_binding_tests::forge_with;
use super::empty_witness_field_tests::{offer_n2n, script_locked, wire};
use super::era_tag_tests::Harness;
use super::forge_snapshot::tests::{forge_and_apply, with_tip_in_epoch_4};
use super::mempool_backpressure_tests::{channel, reply_tag, submit_msg, TAG_ACCEPT_TX};
use super::mempool_capacity_tests::{
    fixture, ledger_with_funds, params, sk, tx_bytes, txin, Fixture, Shape, CONWAY,
};
use super::required_signer_form_tests::spend_with_field;
use super::startup_replay_tests::{output_to, spender};

const PV: u64 = 10;
const COIN: u64 = 10_000_000;
/// The refusal of a wrong script integrity hash.
const HASH_MISMATCH: &str = "ScriptDataHashMismatch";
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

/// The transaction with the element once or twice, as its id and bytes, the node it is offered to
/// and the slot to forge in.
fn offer(field: &Field, repeated: bool) -> (Fixture, u64, Hash32, Vec<u8>) {
    let (value, deposits) = field.set(repeated);
    let mut ls = ledger_with_funds(1, 0, 0, &params());
    fund(&mut ls, txin(0, 0x12), deposits);
    let slot = with_tip_in_epoch_4(&mut ls);
    let f = fixture(ls);
    let tx = spend_with_field(txin(0, 0x12), COIN, field.key, &value);
    let wits = dugite_serialization::encode_witness_set(&tx.witness_set);
    let bytes = wire(tx.raw_body_cbor.as_ref().expect("body bytes"), &wits);
    (f, slot, tx.hash, bytes)
}

/// Offer the transaction to the node's N2N server, then let the node forge from its pool.
async fn offered_then_forged(field: &Field, repeated: bool) -> (Result<(), String>, bool) {
    let (f, slot, id, bytes) = offer(field, repeated);
    let served = offer_n2n(&f, id, &bytes).await;
    let ls = f.validator.ledger.read().await;
    let (forged, verdict) = forge_and_apply(&f.mempool, &ls, slot);
    verdict.expect("the node's own ledger applies what it forged");
    (served, forged.contains(&id))
}

/// Submit `bytes` to the node's N2C LocalTxSubmission server. Returns the tag of its reply, if
/// it sent one, and how the session ended.
async fn submit_locally(f: &Fixture, bytes: &[u8]) -> (Option<u64>, Result<(), String>) {
    let (mut ch, mut egress, ingress) = channel(6);
    ingress
        .send(Bytes::from(submit_msg(CONWAY, bytes)))
        .await
        .expect("open");
    drop(ingress);
    let on_accepted = super::serve::n2c_on_accepted(&f.validator, &f.mempool, &f.metrics);
    let ended = LocalTxSubmissionServer::run(&mut ch, &f.validator, on_accepted).await;
    let reply = egress.try_recv().ok().map(|(_, _, r)| reply_tag(&r));
    (reply, ended.map(drop).map_err(|e| e.to_string()))
}

/// A local client's transaction that does not decode ends the session, with no `MsgRejectTx`.
///
/// Haskell (ouroboros-consensus 5.5.0.0): the transaction is decoded inside the protocol's codec
/// (`cTxSubmissionCodec`, `Network/NodeToClient.hs` L272-277; `FromCBOR (GenTx ..)`,
/// `Shelley/Ledger/Mempool.hs` L285-290), so the server that would reply (L461-465) never sees
/// it: `runPeer` throws `DecoderFailure` (ouroboros-network `Network/Driver/Simple.hs` L170-171).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repeat_in_two_encodings_ends_a_local_submission() {
    let mut wrong = Vec::new();
    for field in fields(&params()) {
        let (f, _, id, bytes) = offer(&field, false);
        assert_eq!(
            submit_locally(&f, &bytes).await,
            (Some(TAG_ACCEPT_TX), Ok(())),
            "control: one of the {}",
            field.name
        );
        assert!(f.mempool.contains(&id));
        let (f, _, _, bytes) = offer(&field, true);
        let (reply, ended) = submit_locally(&f, &bytes).await;
        let refused = matches!(&ended, Err(e) if e.contains("duplicate element"));
        if reply.is_some() || !refused || !f.mempool.is_empty() {
            wrong.push(format!("{}: reply {reply:?}, ended {ended:?}", field.name));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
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

/// Conway takes a witness set that holds one datum or native script twice (`Alonzo/TxWits.hs`
/// L344-357, L703-716). The script integrity hash is over the datum field as written, copy
/// included (`TxDats` keeps its original bytes, L365-370; `Alonzo/Tx.hs` L444-448), and over no
/// native script. So the hash without the datum's copy is refused, and the reverse.
///
/// The transaction mints under a PlutusV3 script, spends an output a native script locks, and
/// sends an output with the datum's hash.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repeated_datum_counts_in_the_script_integrity_hash() {
    const NATIVE: [u8; 3] = [0x82, 0x01, 0x80];
    const DATUM: [u8; 3] = [0x42, 0xd7, 0xd7];
    /// Instead of a number of datums: `open` below.
    const OPEN: usize = usize::MAX;
    let p = params();
    let units = ExUnits {
        mem: 1_000_000,
        steps: 1_000_000_000,
    };
    let shape = Shape {
        fee: 3_000_000,
        ex_units: Some(units),
        reference_inputs: 0,
        datum_len: 0,
    };
    let base = dugite_serialization::decode_transaction(CONWAY, &tx_bytes(0, shape, &p)).unwrap();
    let field = |key: u8, element: &[u8], copies: usize| {
        [
            &[key, 0xd9, 0x01, 0x02, 0x80 | copies as u8],
            &element.repeat(copies)[..],
        ]
        .concat()
    };
    let redeemers = base
        .witness_set
        .raw_redeemers_cbor
        .clone()
        .expect("redeemer bytes");
    let script = base.witness_set.plutus_v3_scripts[0].clone();
    // `{2: cost model}`, the language view of PlutusV3 (`encodeLangViews`, `getLanguageView`).
    let mut views = minicbor::Encoder::new(vec![0xa1, 0x02]);
    let model = p.cost_models.plutus_v3.as_ref().expect("a V3 cost model");
    views.array(model.len() as u64).unwrap();
    for cost in model {
        views.i64(*cost).unwrap();
    }
    let views = views.into_writer();
    assert_eq!(
        base.body.script_data_hash,
        Some(blake2b_256(&[&redeemers[..], &views].concat())),
        "the hash by hand is the one of a transaction with no datum"
    );

    // Two datums in an array of open length and no set tag: other bytes than ours.
    let open = [&[0x04, 0x9f][..], &DATUM, &DATUM, &[0xff]].concat();
    let written = |copies: usize| match copies {
        OPEN => open.clone(),
        _ => field(4, &DATUM, copies),
    };

    let mut wrong = Vec::new();
    for (datums, natives, hashed, valid) in [
        (1, 1, 1, true),
        (1, 2, 1, true),
        (2, 1, 2, true),
        (2, 2, 2, true),
        (2, 1, 1, false),
        (1, 1, 2, false),
        (OPEN, 1, OPEN, true),
        (OPEN, 1, 2, false),
        (2, 1, OPEN, false),
    ] {
        let mut tx = base.clone();
        tx.raw_cbor = None;
        tx.raw_body_cbor = None;
        tx.raw_witness_cbor = None;
        tx.body.inputs.push(txin(0, 0x12));
        tx.body.fee = Lovelace(shape.fee + COIN);
        tx.body.outputs[0].raw_cbor = None;
        tx.body.outputs[0].datum = OutputDatum::DatumHash(blake2b_256(&DATUM));
        let hashed_datums = &written(hashed)[1..];
        tx.body.script_data_hash = Some(blake2b_256(
            &[&redeemers[..], hashed_datums, &views].concat(),
        ));
        let encoded = dugite_serialization::encode_transaction(&tx);
        let tx = dugite_serialization::decode_transaction(CONWAY, &encoded).expect("decodes");
        let (id, body) = (tx.hash, tx.raw_body_cbor.expect("body bytes"));

        let mut vkey = minicbor::Encoder::new(vec![0x00, 0xd9, 0x01, 0x02, 0x81, 0x82]);
        vkey.bytes(&sk().verification_key().to_bytes()).unwrap();
        vkey.bytes(&sk().sign(id.as_bytes())).unwrap();
        let mut plutus = minicbor::Encoder::new(vec![0x07, 0xd9, 0x01, 0x02, 0x81]);
        plutus.bytes(&script).unwrap();
        let wits = [
            &[0xa5][..],
            &vkey.into_writer(),
            &field(1, &NATIVE, natives),
            &written(datums),
            &[0x05],
            &redeemers,
            &plutus.into_writer(),
        ]
        .concat();

        let mut ls = ledger_with_funds(1, 0, 0, &p);
        ls.utxo.utxo_set.insert(txin(0, 0x12), script_locked(COIN));
        let slot = with_tip_in_epoch_4(&mut ls);
        let f = fixture(ls);
        let submitted = f
            .submit_n2c(&wire(&body, &wits))
            .map_err(|e| format!("{e:?}"));
        let ls = f.validator.ledger.read().await;
        let (forged, verdict) = forge_and_apply(&f.mempool, &ls, slot);
        verdict.expect("the node's own ledger applies what it forged");
        let as_expected = match &submitted {
            Ok(_) => valid && forged.contains(&id),
            Err(e) => !valid && forged.is_empty() && e.contains(HASH_MISMATCH),
        };
        if !as_expected {
            wrong.push(format!(
                "{datums} datums, {natives} native scripts, hash over {hashed}: {submitted:?}"
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}
