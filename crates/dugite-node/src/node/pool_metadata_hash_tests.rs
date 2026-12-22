//! A Conway transaction that registers a pool with a metadata hash of more than 32 bytes is
//! refused by the N2N TxSubmission2 server, never forged, and a block holding one is never
//! applied. A shorter hash is taken.
//!
//! Haskell (cardano-ledger 8af7a3a915, cardano-node 11.2.4): `pmHash :: ByteArray` decodes at
//! any length (`State/StakePool.hs` L330-333), and the POOL rule refuses more than
//! `hashSize HASH` = 32 bytes with `PoolMedataHashTooBig` (`Shelley/Rules/Pool.hs` L245-250).

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::blake2b_256;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{Transaction, TransactionInput, VKeyWitness};

use super::body_binding_tests::forge_with;
use super::empty_witness_field_tests::{offer_n2n, wire, with_field};
use super::era_tag_tests::Harness;
use super::forge_snapshot::revalidate_pool_after_rollback;
use super::forge_snapshot::tests::{block_on, forge_and_apply, with_tip_in_epoch_4};
use super::mempool_capacity_tests::{fixture, ledger_with_funds, params, txin};
use super::startup_replay_tests::{output_to, signed_spend, spender};
use crate::node::n2c_query::encoding::{encode_query_result, strip_wrappers_for_test};

const PV: u64 = 10;
/// What the transaction gets back, fee included; the input holds the deposit on top.
const CHANGE: u64 = 10_000_000;

/// `[[3, ..pool params.., ["https://p.example", hash]]]`: the spender's key is the operator, the
/// owner and the reward account, so its one signature is all the certificate needs.
fn registration(hash_len: usize) -> Vec<u8> {
    let key = *spender().verification_key().hash().as_bytes();
    let mut c = vec![0x81, 0x8a, 0x03, 0x58, 0x1c];
    c.extend(key); // operator
    c.extend([0x58, 0x20]);
    c.extend([0x7f; 32]); // VRF key hash
    c.push(0x00); // pledge
    c.extend([0x1a, 0x3b, 0x9a, 0xca, 0x00]); // cost: 1000 ada
    c.extend([0xd8, 0x1e, 0x82, 0x00, 0x01]); // margin 0/1
    c.extend([0x58, 0x1d, 0xe0]);
    c.extend(key); // reward account
    c.extend([0x81, 0x58, 0x1c]);
    c.extend(key); // owners
    c.push(0x80); // relays
    let url = b"https://p.example";
    c.extend([0x82, 0x60 | url.len() as u8]);
    c.extend(url);
    c.extend([0x58, hash_len as u8]);
    c.extend(vec![0xab; hash_len]);
    c
}

/// The spender's spend of `input` with the registration under body key 4, signed over that body.
fn registering(input: TransactionInput, hash_len: usize) -> Transaction {
    let sk = spender();
    let mut tx = signed_spend(&sk, input, CHANGE);
    let body = tx.raw_body_cbor.take().expect("body bytes");
    let body = with_field(&body, 4, &registration(hash_len));
    tx.hash = blake2b_256(&body);
    tx.raw_body_cbor = Some(body);
    tx.witness_set.vkey_witnesses = vec![VKeyWitness {
        vkey: sk.verification_key().to_bytes().to_vec(),
        signature: sk.sign(tx.hash.as_bytes()),
    }];
    tx
}

/// Offer the registration to the node's N2N server, then let the node forge from its pool.
async fn offered_then_forged(hash_len: usize) -> (Result<(), String>, bool) {
    let p = params();
    let mut ls = ledger_with_funds(1, 0, 0, &p);
    ls.utxo.utxo_set.insert(
        txin(0, 0x12),
        output_to(&spender(), CHANGE + p.pool_deposit.0),
    );
    let slot = with_tip_in_epoch_4(&mut ls);
    let f = fixture(ls);
    let tx = registering(txin(0, 0x12), hash_len);
    let wits = dugite_serialization::encode_witness_set(&tx.witness_set);
    let bytes = wire(tx.raw_body_cbor.as_ref().expect("body bytes"), &wits);
    let served = offer_n2n(&f, tx.hash, &bytes).await;
    let ls = f.validator.ledger.read().await;
    let (forged, verdict) = forge_and_apply(&f.mempool, &ls, slot);
    verdict.expect("the node's own ledger applies what it forged");
    (served, forged.contains(&tx.hash))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pool_metadata_hash_over_32_bytes_is_neither_pooled_nor_forged() {
    let mut wrong = Vec::new();
    for (len, taken) in [(31, true), (32, true), (33, false), (64, false)] {
        let (served, forged) = offered_then_forged(len).await;
        // A refused transaction does not end the connection.
        if served.is_err() || forged != taken {
            wrong.push(format!(
                "{len} bytes: served {served:?}, in the forged block: {forged}"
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

/// A block a pool forged with such a registration, through the decoder BlockFetch runs and the
/// node's apply path. Returns the node and whether the block is its ledger tip.
async fn block_delivered(hash_len: usize) -> (Harness, bool) {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    let input = txin(0, 0x5e);
    {
        let mut ls = h.node.ledger_state.write().await;
        let deposit = ls.epochs.protocol_params.pool_deposit.0;
        ls.utxo
            .utxo_set
            .insert(input.clone(), output_to(&spender(), CHANGE + deposit));
    }
    let (slot, _) = h
        .honest_leader_block(Era::Conway, PV, tip.0 + 1, tip.0 + 200, 2, tip.1)
        .await;
    let cbor = forge_with(&mut h, slot, 2, tip.1, vec![registering(input, hash_len)]).await;
    super::connection_lifecycle::decode_fetched_block(&cbor, h.node.byron_epoch_length)
        .unwrap_or_else(|e| panic!("{hash_len} bytes: Haskell decodes the block: {e}"));
    let block = h.deliver(&cbor).await;
    let applied = h.ledger_tip_point().await == Point::Specific(SlotNo(slot), *block.hash());
    (h, applied)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_block_with_a_pool_metadata_hash_over_32_bytes_is_never_applied() {
    let mut wrong = Vec::new();
    for (len, valid) in [(33, false), (64, false), (32, true)] {
        let (_, applied) = block_delivered(len).await;
        if applied != valid {
            wrong.push(format!("{len} bytes: applied to the ledger: {applied}"));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// A hash shorter than 32 bytes is valid. `GetStakePoolParams` reports the bytes that were
/// registered, not 32 bytes padded with zeros.
#[tokio::test(flavor = "multi_thread")]
async fn a_short_pool_metadata_hash_is_queried_as_registered() {
    let pool = *spender().verification_key().hash().as_bytes();
    for len in [0usize, 20, 31, 32] {
        let (h, applied) = block_delivered(len).await;
        assert!(applied, "{len} bytes");
        h.node.update_query_state().await;
        // `[3, [0, [0, [6, [17, 258([pool])]]]]]`: Conway `GetStakePoolParams`.
        let mut query = vec![
            0x82, 0x03, 0x82, 0x00, 0x82, 0x00, 0x82, 0x06, 0x82, 0x11, 0xd9, 0x01, 0x02, 0x81,
            0x58, 0x1c,
        ];
        query.extend(pool);
        let result = h.node.query_handler.read().await.handle_query_cbor(&query);
        let reply = strip_wrappers_for_test(&encode_query_result(&result));
        let mut metadata = vec![0x82, 0x71];
        metadata.extend(b"https://p.example");
        metadata.extend(dugite_serialization::cbor::encode_bytes(&vec![0xab; len]));
        assert!(
            reply.ends_with(&metadata),
            "{len} bytes: {}",
            hex::encode(&reply)
        );
    }
}

/// A signed Mary transaction, `[body, witness set, null]`, that spends `input` and registers
/// the pool. Decoded as a Mary node decodes it.
fn mary_registration(input: &TransactionInput, hash_len: usize) -> Transaction {
    use dugite_serialization::cbor::encode_bytes;
    let sk = spender();
    let address = output_to(&sk, 0).address.to_bytes();
    let coin = |c: u64| [&[0x1b][..], &c.to_be_bytes()].concat();
    let body = [
        &[0xa5, 0x00, 0x81, 0x82][..],
        &encode_bytes(input.transaction_id.as_bytes()),
        &[input.index as u8, 0x01, 0x81, 0x82],
        &encode_bytes(&address),
        &coin(CHANGE - 400_000),
        &[0x02],
        &coin(400_000),
        &[0x03],
        &coin(u32::MAX as u64),
        &[0x04],
        &registration(hash_len),
    ]
    .concat();
    let id = blake2b_256(&body);
    let wire = [
        &[0x83][..],
        &body,
        &[0xa1, 0x00, 0x81, 0x82],
        &encode_bytes(&sk.verification_key().to_bytes()),
        &encode_bytes(&sk.sign(id.as_bytes())),
        &[0xf6],
    ]
    .concat();
    let tx = dugite_serialization::decode_transaction(3, &wire).expect("a Mary transaction");
    assert_eq!(tx.hash, id);
    tx
}

/// Protocol version 4.0 takes a hash of more than 32 bytes and 4.1 refuses it
/// (`restrictPoolMetadataHash pv = pv > ProtVer 4 0`): in a block that is applied, where the
/// ledger keeps all 33 bytes, and in a mempool that held the transaction at the change.
#[tokio::test(flavor = "multi_thread")]
async fn a_33_byte_pool_metadata_hash_is_valid_until_protocol_version_4_1() {
    let pool = spender().verification_key().hash();
    let input = txin(0, 0x12);
    for (minor, valid) in [(0, true), (1, false)] {
        let mut p = params();
        (p.protocol_version_major, p.protocol_version_minor) = (4, minor);
        let mut ls = ledger_with_funds(1, 0, 0, &p);
        ls.era = Era::Mary;
        ls.utxo.utxo_set.insert(
            input.clone(),
            output_to(&spender(), CHANGE + p.pool_deposit.0),
        );
        let slot = with_tip_in_epoch_4(&mut ls);
        let tx = mary_registration(&input, 33);

        let mut applied = ls.clone();
        let verdict = applied.apply_block(
            &block_on(&ls, slot, vec![tx.clone()]),
            dugite_ledger::state::BlockValidationMode::ValidateAll,
        );
        let kept = applied
            .certs
            .pool_params
            .get(&pool)
            .and_then(|reg| reg.metadata_hash.clone());
        if valid {
            verdict.expect("4.0 takes the block");
            assert_eq!(kept, Some(vec![0xab; 33]));
        } else {
            let refusal = format!("{:?}", verdict.expect_err("4.1 refuses the block"));
            assert!(refusal.contains("PoolMedataHashTooBig"), "{refusal}");
        }

        let f = fixture(ls);
        let ls = f.validator.ledger.read().await;
        f.mempool.add_tx(tx.hash, tx.clone(), 400).expect("pooled");
        let window = f.mempool.begin_sync().await;
        let removed = revalidate_pool_after_rollback(
            &f.mempool,
            &window,
            &ls,
            Era::Mary,
            slot,
            &f.validator.slot_config,
            false,
        );
        let expected = if valid { vec![] } else { vec![tx.hash] };
        assert_eq!(removed, expected, "revalidated at 4.{minor}");
    }
}

/// A registered pool that registers again is judged the same, and its new hash waits for the
/// epoch boundary as registered.
#[tokio::test(flavor = "multi_thread")]
async fn a_re_registration_keeps_a_short_hash_and_is_refused_a_long_one() {
    use dugite_ledger::state::BlockValidationMode::ValidateAll;
    let pool = spender().verification_key().hash();
    let p = params();
    let mut ls = ledger_with_funds(1, 0, 0, &p);
    ls.era = Era::Conway;
    for (tag, coin) in [(0x12, CHANGE + p.pool_deposit.0), (0x13, CHANGE)] {
        ls.utxo
            .utxo_set
            .insert(txin(0, tag), output_to(&spender(), coin));
    }
    let slot = with_tip_in_epoch_4(&mut ls);
    // Decoded from its bytes, as the node has it: `registering` sets the certificate there only.
    let received = |tag, len| {
        let tx = registering(txin(0, tag), len);
        let wits = dugite_serialization::encode_witness_set(&tx.witness_set);
        let bytes = wire(tx.raw_body_cbor.as_ref().expect("body bytes"), &wits);
        dugite_serialization::decode_transaction(6, &bytes).expect("a Conway transaction")
    };
    let first = block_on(&ls, slot, vec![received(0x12, 20)]);
    ls.apply_block(&first, ValidateAll).expect("registered");
    for (len, valid) in [(0usize, true), (21, true), (32, true), (33, false)] {
        let mut ls = ls.clone();
        let again = block_on(&ls, slot + 1, vec![received(0x13, len)]);
        let verdict = ls.apply_block(&again, ValidateAll);
        assert_eq!(verdict.is_ok(), valid, "{len} bytes: {verdict:?}");
        let hash = |pools: Option<&dugite_ledger::state::PoolRegistration>| {
            pools.and_then(|reg| reg.metadata_hash.clone())
        };
        assert_eq!(
            hash(ls.certs.pool_params.get(&pool)),
            Some(vec![0xab; 20]),
            "{len} bytes: the current registration"
        );
        assert_eq!(
            hash(ls.certs.future_pool_params.get(&pool)),
            valid.then(|| vec![0xab; len]),
            "{len} bytes: the next one"
        );
    }
}
