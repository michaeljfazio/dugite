//! LocalStateQuery replies written in the ledger's own era.
//!
//! Every `BlockQuery` result is encoded by the era that answers it
//! (ouroboros-consensus release-5.4.0.1 `Shelley/Ledger/Query.hs` L898-935,
//! `encodeShelleyResult`: `GetCurrentPParams -> toCBOR`, `GetUTxOByAddress{} -> toCBOR`,
//! `GetUTxOByTxIn{} -> toCBOR`, `GetUTxOWhole -> toCBOR`; `toCBOR = toEraCBOR @era`). The
//! node used to write Conway's shapes whatever the ledger's era, so a client talking to a
//! node whose ledger was still pre-Conway (a genesis sync, a devnet that starts in an
//! earlier era) could not decode the reply.
//!
//! Each test builds a real node (`era_tag_tests::Harness`), puts its ledger in the era
//! under test, refreshes the query snapshot with `update_query_state`, and asks through
//! `handle_query_cbor` with the `QueryIfCurrent` for that era. The expected bytes are
//! written here field by field from the cardano-ledger rev 95b369053fd3 definitions
//! quoted on each test, not through the encoder under test.

use super::era_tag_tests::Harness;
use crate::node::n2c_query::encoding::{encode_query_result, strip_wrappers_for_test};
use crate::node::n2c_query::QueryResult;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{
    OutputDatum, PlutusData, Rational, TransactionInput, TransactionOutput,
};
use dugite_primitives::value::{AssetName, Lovelace, Value};
use minicbor::data::Tag;
use minicbor::Encoder;

/// The ledger's `ppExtraEntropy` in these tests: `Nonce 5e5e..`.
const EXTRA_ENTROPY: [u8; 32] = [0x5E; 32];

/// The protocol version a ledger of `era` runs at.
fn pv_major(era: Era) -> u64 {
    match era {
        Era::Shelley => 2,
        Era::Allegra => 3,
        Era::Mary => 4,
        Era::Alonzo => 6,
        Era::Babbage => 8,
        Era::Conway => 10,
        other => panic!("no Shelley-based ledger in {other}"),
    }
}

/// A node whose ledger is in `era`, with every pre-Babbage parameter set to a value
/// distinct from its default so a field read from the wrong place shows.
async fn node_in(era: Era) -> Harness {
    let h = Harness::new(pv_major(era)).await;
    {
        let mut ls = h.node.ledger_state.write().await;
        ls.era = era;
        let pp = &mut ls.epochs.protocol_params;
        pp.d = Rational {
            numerator: 3,
            denominator: 10,
        };
        pp.min_utxo_value = Lovelace(1_234_567);
        pp.coins_per_utxo_word = Lovelace(4_321);
        pp.ada_per_utxo_byte = Lovelace(4_310);
        pp.cost_models.plutus_v1 = Some(vec![7, -8, 9]);
        ls.consensus.extra_entropy =
            dugite_primitives::nonce::Nonce::Hash(Hash32::from_bytes(EXTRA_ENTROPY));
    }
    h.node.update_query_state().await;
    h
}

/// `[3, [0, [0, [era, query]]]]`: `MsgQuery (BlockQuery (QueryIfCurrent query))` for `era`.
fn query_if_current(era: Era, query: &[u8]) -> Vec<u8> {
    let mut q = vec![
        0x82,
        0x03,
        0x82,
        0x00,
        0x82,
        0x00,
        0x82,
        era.to_era_index() as u8,
    ];
    q.extend_from_slice(query);
    q
}

/// The reply payload to `query` against `h`'s ledger, `MsgResult` and the HFC success
/// wrapper stripped.
async fn ask(h: &Harness, era: Era, query: &[u8]) -> Vec<u8> {
    let result = h
        .node
        .query_handler
        .read()
        .await
        .handle_query_cbor(&query_if_current(era, query));
    assert!(
        !matches!(result, QueryResult::Error(_)),
        "{era}: query refused: {result:?}"
    );
    strip_wrappers_for_test(&encode_query_result(&result))
}

fn ratio(e: &mut Encoder<Vec<u8>>, r: &Rational) {
    // `toCBOR (BoundedRatio u) = Plain.encodeRatioWithTag toCBOR u` (`BaseTypes.hs` L381-385).
    e.tag(Tag::new(30)).unwrap();
    e.array(2).unwrap();
    e.u64(r.numerator).unwrap();
    e.u64(r.denominator).unwrap();
}

/// `PParams era` as `EncCBOR (PParams era)` writes it (`Core/PParams.hs` L204-209): one
/// field per entry of the era's `eraPParams`.
///
/// * Shelley, Allegra, Mary, `shelleyPParams` (`Shelley/PParams.hs` L533-551): txFeePerByte,
///   txFeeFixed, maxBBSize, maxTxSize, maxBHSize, keyDeposit, poolDeposit, eMax, nOpt, a0,
///   rho, tau, d, extraEntropy, protocolVersion, minUTxOValue, minPoolCost (17).
/// * Alonzo (`Alonzo/PParams.hs` L343-368): the first 14, protocolVersion, minPoolCost,
///   coinsPerUTxOWord, costModels, prices, maxTxExUnits, maxBlockExUnits, maxValSize,
///   collateralPercentage, maxCollateralInputs (24).
/// * Babbage (`Babbage/PParams.hs` L204-227): the first 12, protocolVersion, minPoolCost,
///   coinsPerUTxOByte, then Alonzo's seven Plutus fields (22).
fn expected_pparams(era: Era, pp: &ProtocolParameters) -> Vec<u8> {
    let mut e = Encoder::new(Vec::new());
    let arity = match era {
        Era::Shelley | Era::Allegra | Era::Mary => 17,
        Era::Alonzo => 24,
        Era::Babbage => 22,
        other => panic!("not a pre-Conway Shelley-based era: {other}"),
    };
    e.array(arity).unwrap();
    for word in [
        pp.min_fee_a,
        pp.min_fee_b,
        pp.max_block_body_size,
        pp.max_tx_size,
        pp.max_block_header_size,
        pp.key_deposit.0,
        pp.pool_deposit.0,
        pp.e_max,
        pp.n_opt,
    ] {
        e.u64(word).unwrap();
    }
    ratio(&mut e, &pp.a0);
    ratio(&mut e, &pp.rho);
    ratio(&mut e, &pp.tau);
    if era != Era::Babbage {
        ratio(&mut e, &pp.d);
        // `EncCBOR Nonce` (`BaseTypes.hs` L575-577): `Nonce h` is `[1, h]`.
        e.array(2)
            .unwrap()
            .u8(1)
            .unwrap()
            .bytes(&EXTRA_ENTROPY)
            .unwrap();
    }
    // `ProtVer` via `CBORGroup` (`BaseTypes.hs` L212-214): `[major, minor]`.
    e.array(2).unwrap();
    e.u64(pp.protocol_version_major).unwrap();
    e.u64(pp.protocol_version_minor).unwrap();
    match era {
        Era::Shelley | Era::Allegra | Era::Mary => {
            e.u64(pp.min_utxo_value.0).unwrap();
            e.u64(pp.min_pool_cost.0).unwrap();
            return e.into_writer();
        }
        Era::Alonzo => {
            e.u64(pp.min_pool_cost.0).unwrap();
            e.u64(pp.coins_per_utxo_word.0).unwrap();
        }
        _ => {
            e.u64(pp.min_pool_cost.0).unwrap();
            e.u64(pp.ada_per_utxo_byte.0).unwrap();
        }
    }
    // costModels: `encCBOR . flattenCostModels` (`CostModels.hs` L548-549), `{0: [v1]}`.
    let v1 = pp.cost_models.plutus_v1.as_ref().expect("v1 set");
    e.map(1)
        .unwrap()
        .u8(0)
        .unwrap()
        .array(v1.len() as u64)
        .unwrap();
    for c in v1 {
        e.i64(*c).unwrap();
    }
    // prices (`ExUnits.hs` L232-233), maxTxExUnits and maxBlockExUnits (L205-206).
    e.array(2).unwrap();
    ratio(&mut e, &pp.execution_costs.mem_price);
    ratio(&mut e, &pp.execution_costs.step_price);
    e.array(2).unwrap();
    e.u64(pp.max_tx_ex_units.mem).unwrap();
    e.u64(pp.max_tx_ex_units.steps).unwrap();
    e.array(2).unwrap();
    e.u64(pp.max_block_ex_units.mem).unwrap();
    e.u64(pp.max_block_ex_units.steps).unwrap();
    e.u64(pp.max_val_size).unwrap();
    e.u64(pp.collateral_percentage).unwrap();
    e.u64(pp.max_collateral_inputs).unwrap();
    e.into_writer()
}

/// `GetCurrentPParams` against a ledger in each era before Conway answers with that era's
/// `PParams`, byte for byte.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn current_pparams_are_written_in_the_ledgers_era() {
    for era in [
        Era::Shelley,
        Era::Allegra,
        Era::Mary,
        Era::Alonzo,
        Era::Babbage,
    ] {
        let h = node_in(era).await;
        let pp = h
            .node
            .ledger_state
            .read()
            .await
            .epochs
            .protocol_params
            .clone();
        let reply = ask(&h, era, &[0x81, 0x03]).await;
        let expected = expected_pparams(era, &pp);
        assert_eq!(
            hex::encode(&reply),
            hex::encode(&expected),
            "{era}: GetCurrentPParams must be the era's own PParams"
        );
    }
}

/// An all-zero `ppExtraEntropy` is the hash `[1, 00..]`, not the neutral nonce `[0]`:
/// the same reply as with any other hash, but for its bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_all_zero_extra_entropy_is_reported_as_a_hash() {
    for era in [Era::Shelley, Era::Alonzo] {
        let h = node_in(era).await;
        let other = hex::encode(ask(&h, era, &[0x81, 0x03]).await);
        h.node.ledger_state.write().await.consensus.extra_entropy =
            dugite_primitives::nonce::Nonce::Hash(Hash32::ZERO);
        h.node.update_query_state().await;
        let reply = hex::encode(ask(&h, era, &[0x81, 0x03]).await);
        let nonce = |byte: &str| format!("82015820{}", byte.repeat(32));
        assert!(other.contains(&nonce("5e")), "{era}: control");
        assert_eq!(reply, other.replace(&nonce("5e"), &nonce("00")), "{era}");
    }
}

/// Conway is unchanged: `array(31)` (`Conway/PParams.hs` L863-895).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn current_pparams_in_conway_are_still_31_fields() {
    let h = node_in(Era::Conway).await;
    let reply = ask(&h, Era::Conway, &[0x81, 0x03]).await;
    let mut d = minicbor::Decoder::new(&reply);
    assert_eq!(d.array().unwrap(), Some(31));
}

fn enterprise_address() -> dugite_primitives::address::Address {
    dugite_primitives::address::Address::from_bytes(&[0x61u8; 29]).expect("enterprise address")
}

fn output(value: Value, datum: OutputDatum) -> TransactionOutput {
    TransactionOutput {
        address: enterprise_address(),
        value,
        datum,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

/// `UTxO era` with the one entry `(txid, 0) -> txout`, `txout` already encoded.
fn expected_utxo(txid: &Hash32, txout: &[u8]) -> Vec<u8> {
    let mut e = Encoder::new(Vec::new());
    e.map(1).unwrap();
    e.array(2)
        .unwrap()
        .bytes(txid.as_ref())
        .unwrap()
        .u8(0)
        .unwrap();
    let mut out = e.into_writer();
    out.extend_from_slice(txout);
    out
}

/// `GetUTxOByTxIn` for `(txid, 0)`: `[15, #6.258([[txid, 0]])]`.
fn utxo_by_txin_query(txid: &Hash32) -> Vec<u8> {
    let mut e = Encoder::new(Vec::new());
    e.array(2).unwrap().u8(15).unwrap();
    e.tag(Tag::new(258)).unwrap();
    e.array(1).unwrap();
    e.array(2)
        .unwrap()
        .bytes(txid.as_ref())
        .unwrap()
        .u8(0)
        .unwrap();
    e.into_writer()
}

/// `GetUTxOByAddress` for the enterprise address: `[6, #6.258([addr])]`.
fn utxo_by_address_query() -> Vec<u8> {
    let mut e = Encoder::new(Vec::new());
    e.array(2).unwrap().u8(6).unwrap();
    e.tag(Tag::new(258)).unwrap();
    e.array(1)
        .unwrap()
        .bytes(&enterprise_address().to_bytes())
        .unwrap();
    e.into_writer()
}

/// The UTxO queries write each output as the ledger era's `TxOut`.
///
/// * Shelley/Allegra, `EncCBOR (ShelleyTxOut era)` (`Shelley/TxOut.hs` L153-157):
///   `[addr, coin]` (upstream golden `"txout"`, `Shelley/Serialisation/Golden/Encoding.hs`
///   L402-410: `T (TkListLen 2) <> S a <> S (Coin 2)`).
/// * Mary: the same `[addr, value]`, the value a `MaryValue`, `[coin, multiasset]` when it
///   holds assets (`Mary/Value.hs` L354-362).
/// * Alonzo, `EncCBOR (AlonzoTxOut era)` (`Alonzo/TxOut.hs` L378-388):
///   `[addr, value, datum_hash]`.
/// * Babbage, `EncCBOR (BabbageTxOut era)` (`Babbage/TxOut.hs` L514-519, L602-608): an inline
///   datum takes the map `{0: addr, 1: value, 2: [1, #6.24(datum)]}`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn utxo_outputs_are_written_as_the_ledgers_era_txout() {
    let addr = enterprise_address().to_bytes();
    let policy = Hash28::from_bytes([0x9A; 28]);
    let datum_hash = Hash32::from_bytes([0xDD; 32]);
    let cases: Vec<(Era, TransactionOutput, Vec<u8>)> = vec![
        (
            Era::Shelley,
            output(Value::lovelace(2), OutputDatum::None),
            {
                let mut e = Encoder::new(Vec::new());
                e.array(2).unwrap().bytes(&addr).unwrap().u64(2).unwrap();
                e.into_writer()
            },
        ),
        (
            Era::Allegra,
            output(Value::lovelace(3_000_000), OutputDatum::None),
            {
                let mut e = Encoder::new(Vec::new());
                e.array(2)
                    .unwrap()
                    .bytes(&addr)
                    .unwrap()
                    .u64(3_000_000)
                    .unwrap();
                e.into_writer()
            },
        ),
        (
            Era::Mary,
            output(
                {
                    let mut v = Value::lovelace(4_000_000);
                    v.multi_asset
                        .entry(policy)
                        .or_default()
                        .insert(AssetName(b"tok".to_vec()), 5);
                    v
                },
                OutputDatum::None,
            ),
            {
                let mut e = Encoder::new(Vec::new());
                e.array(2).unwrap().bytes(&addr).unwrap();
                e.array(2).unwrap().u64(4_000_000).unwrap();
                e.map(1).unwrap().bytes(policy.as_ref()).unwrap();
                e.map(1).unwrap().bytes(b"tok").unwrap().u64(5).unwrap();
                e.into_writer()
            },
        ),
        (
            Era::Alonzo,
            output(
                Value::lovelace(6_000_000),
                OutputDatum::DatumHash(datum_hash),
            ),
            {
                let mut e = Encoder::new(Vec::new());
                e.array(3)
                    .unwrap()
                    .bytes(&addr)
                    .unwrap()
                    .u64(6_000_000)
                    .unwrap();
                e.bytes(datum_hash.as_ref()).unwrap();
                e.into_writer()
            },
        ),
        (
            Era::Babbage,
            output(
                Value::lovelace(7_000_000),
                OutputDatum::InlineDatum {
                    data: PlutusData::Integer(0.into()),
                    raw_cbor: Some(vec![0x00]),
                },
            ),
            {
                let mut e = Encoder::new(Vec::new());
                e.map(3).unwrap();
                e.u8(0).unwrap().bytes(&addr).unwrap();
                e.u8(1).unwrap().u64(7_000_000).unwrap();
                e.u8(2).unwrap().array(2).unwrap().u8(1).unwrap();
                e.tag(Tag::new(24)).unwrap().bytes(&[0x00]).unwrap();
                e.into_writer()
            },
        ),
    ];
    for (era, out, txout) in cases {
        let h = node_in(era).await;
        let txid = Hash32::from_bytes([0x31; 32]);
        h.node.ledger_state.write().await.utxo.utxo_set.insert(
            TransactionInput {
                transaction_id: txid,
                index: 0,
            },
            out,
        );
        h.node.update_query_state().await;
        let expected = hex::encode(expected_utxo(&txid, &txout));
        let by_txin = ask(&h, era, &utxo_by_txin_query(&txid)).await;
        assert_eq!(hex::encode(&by_txin), expected, "{era}: GetUTxOByTxIn");
        let by_address = ask(&h, era, &utxo_by_address_query()).await;
        assert_eq!(
            hex::encode(&by_address),
            expected,
            "{era}: GetUTxOByAddress"
        );
        let whole = ask(&h, era, &[0x81, 0x07]).await;
        assert!(
            hex::encode(&whole).contains(&hex::encode(&txout)),
            "{era}: GetUTxOWhole carries the output as the era's TxOut"
        );
    }
}

/// An output its ledger era's `TxOut` cannot hold (here a multi-asset value in a Shelley
/// ledger, whose `Value` is `Coin`) is refused, not written in a later era's shape.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn utxo_reply_refuses_an_output_its_era_cannot_hold() {
    let h = node_in(Era::Shelley).await;
    let txid = Hash32::from_bytes([0x32; 32]);
    let mut value = Value::lovelace(2_000_000);
    value
        .multi_asset
        .entry(Hash28::from_bytes([0x9B; 28]))
        .or_default()
        .insert(AssetName(b"x".to_vec()), 1);
    h.node.ledger_state.write().await.utxo.utxo_set.insert(
        TransactionInput {
            transaction_id: txid,
            index: 0,
        },
        output(value, OutputDatum::None),
    );
    h.node.update_query_state().await;
    let result = h
        .node
        .query_handler
        .read()
        .await
        .handle_query_cbor(&query_if_current(Era::Shelley, &utxo_by_txin_query(&txid)));
    match result {
        QueryResult::Error(reason) => assert!(
            reason.contains("multi-asset") && reason.contains("Shelley"),
            "{reason}"
        ),
        other => panic!("a Shelley UTxO reply must refuse a multi-asset output: {other:?}"),
    }
}

/// `GetCBOR q` (`[9, q]`) decodes `q` with `decodeShelleyQuery` itself
/// (ouroboros-consensus release-5.4.0.1 `Shelley/Ledger/Query.hs` L846), which begins
/// `decodeListLen` then `decodeWord8` (L816-817). An inner query that is not an array, or
/// whose tag is not a `Word8`, fails to decode.
///
/// The `QueryIfCurrent` route already refused these in `validate_era_query`; the
/// `dugite_network::QueryHandler::handle_block_query` route (the Shelley tag and its
/// argument bytes, no era envelope) skips that check and reached `handle_get_cbor`, which
/// read such an inner query as query 999 and answered with a successful `GetCBOR` reply
/// wrapping the failure. Both routes are driven here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn get_cbor_refuses_an_inner_query_haskell_cannot_decode() {
    use dugite_network::protocol::local_state_query::AcquireTarget;
    use dugite_network::QueryHandler as _;

    let h = node_in(Era::Shelley).await;
    // The bytes after `[9, ` : the inner query.
    let cases: [(&str, &[u8]); 4] = [
        ("inner query is a uint, not an array", &[0x03]),
        ("inner query is an empty array", &[0x80]),
        ("inner tag 256 is not a Word8", &[0x81, 0x19, 0x01, 0x00]),
        ("inner tag 99 is no query", &[0x81, 0x18, 0x63]),
    ];
    let handler = h.node.query_handler.read().await;
    let acquired = handler
        .acquire(&AcquireTarget::VolatileTip)
        .expect("acquire the tip");
    for (what, inner) in cases {
        match handler.handle_block_query(&acquired, 9, inner) {
            Err(reason) => assert!(reason.starts_with("GetCBOR"), "{what}: {reason}"),
            Ok(bytes) => panic!(
                "{what}: handle_block_query answered GetCBOR with {}",
                hex::encode(bytes)
            ),
        }
        let mut query = vec![0x82, 0x09];
        query.extend_from_slice(inner);
        let result = handler.handle_query_cbor(&query_if_current(Era::Shelley, &query));
        assert!(
            matches!(result, QueryResult::Error(_)),
            "{what}: QueryIfCurrent must refuse it, got {result:?}"
        );
    }
}

/// `GetCBOR GetCurrentPParams` against a Shelley ledger wraps the Shelley `PParams`
/// (`tag(24) bstr(array(17) ..)`): the inner result is encoded by the same era.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn get_cbor_wraps_the_ledgers_era_pparams() {
    let h = node_in(Era::Shelley).await;
    let pp = h
        .node
        .ledger_state
        .read()
        .await
        .epochs
        .protocol_params
        .clone();
    let reply = ask(&h, Era::Shelley, &[0x82, 0x09, 0x81, 0x03]).await;
    let mut d = minicbor::Decoder::new(&reply);
    assert_eq!(d.tag().unwrap(), Tag::new(24));
    assert_eq!(
        hex::encode(d.bytes().unwrap()),
        hex::encode(expected_pparams(Era::Shelley, &pp))
    );
}
