//! Chains of unconfirmed transactions through the node's own admission path.

use crate::node::serve::{admit_n2c_tx, LedgerTxValidator};
use dugite_crypto::keys::PaymentSigningKey;
use dugite_ledger::LedgerState;
use dugite_mempool::Mempool;
use dugite_network::TxValidator;
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{
    OutputDatum, Transaction, TransactionInput, TransactionOutput, VKeyWitness,
};
use dugite_primitives::value::{Lovelace, Value};
use std::sync::Arc;
use tokio::sync::RwLock;

fn key() -> PaymentSigningKey {
    PaymentSigningKey::from_bytes(&[0x71; 32]).expect("key")
}

fn out(sk: &PaymentSigningKey, coin: u64) -> TransactionOutput {
    TransactionOutput {
        address: Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Testnet,
            payment: Credential::VerificationKey(sk.verification_key().hash()),
        }),
        value: Value {
            coin: Lovelace(coin),
            multi_asset: Default::default(),
        },
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

const FEE: u64 = 400_000;

/// A signed Conway tx spending `input` (worth `coin`) back to the same key.
fn spend(sk: &PaymentSigningKey, input: TransactionInput, coin: u64) -> Vec<u8> {
    signed(sk, |body| {
        body.inputs = vec![input];
        body.outputs = vec![out(sk, coin - FEE)];
    })
}

/// A signed Conway tx with the fee [`FEE`] and the body `fill` makes.
fn signed(
    sk: &PaymentSigningKey,
    fill: impl FnOnce(&mut dugite_primitives::transaction::TransactionBody),
) -> Vec<u8> {
    let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
    tx.era = Era::Conway;
    tx.body.fee = Lovelace(FEE);
    fill(&mut tx.body);
    let raw = dugite_serialization::encode_transaction_body(&tx.body);
    tx.hash = blake2b_256(&raw);
    tx.raw_body_cbor = Some(raw);
    tx.witness_set.vkey_witnesses.push(VKeyWitness {
        vkey: sk.verification_key().to_bytes().to_vec(),
        signature: sk.sign(tx.hash.as_bytes()),
    });
    dugite_serialization::encode_transaction(&tx)
}

fn conway_era_history() -> dugite_consensus::EraHistory {
    let byron = dugite_consensus::EraParams {
        epoch_size: 21600,
        slot_length_ms: 20000,
        safe_zone: 4320,
        genesis_window: 4320,
    };
    let shelley = dugite_consensus::EraParams {
        epoch_size: 432000,
        slot_length_ms: 1000,
        safe_zone: 129600,
        genesis_window: 129600,
    };
    let mut eh = dugite_consensus::EraHistory::from_genesis(byron, shelley, 0);
    eh.record_era_transition(Era::Conway, 1)
        .expect("valid transition");
    eh
}

/// A Conway ledger holding one 100-ada output of `sk`, its validator (with
/// the mempool overlay, as the node wires it) and the mempool.
fn setup(sk: &PaymentSigningKey) -> (LedgerTxValidator, Arc<Mempool>, TransactionInput, u64) {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 10;
    let mut ls = LedgerState::new(params.clone());
    ls.epochs.protocol_params = params;
    let funding = TransactionInput {
        transaction_id: Hash32::from_bytes([0x5a; 32]),
        index: 0,
    };
    let coin = 100_000_000;
    ls.utxo.utxo_set.insert(funding.clone(), out(sk, coin));
    let mempool = Arc::new(Mempool::new(dugite_mempool::MempoolConfig::default()));
    let validator = LedgerTxValidator {
        ledger: Arc::new(RwLock::new(ls)),
        slot_config: dugite_ledger::plutus::SlotConfig {
            zero_time: 0,
            zero_slot: 0,
            slot_length: 1000,
            safe_zone_horizon_slot: None,
        },
        metrics: Arc::new(crate::metrics::NodeMetrics::new()),
        mempool: Some(mempool.clone()),
        network: NetworkId::Testnet,
        era_history: Arc::new(RwLock::new(conway_era_history())),
    };
    (validator, mempool, funding, coin)
}

/// An 8-deep chain of unconfirmed txs is admitted through the node's N2C
/// path: each tx is validated against the ledger plus the earlier mempool
/// txs (`LedgerTxValidator::validate_tx`), then added (`admit_n2c_tx`).
///
/// Haskell validates every new tx against `isLedgerState`, the ledger with
/// all mempool txs applied (ouroboros-consensus 5.4.0.1
/// `Mempool/Impl/Common.hs` L137-143 and L383-399) and has no depth limit.
/// dugite refused the 6th (`VIRTUAL_CHAIN_MAX_DEPTH = 5`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_eight_tx_chain_is_admitted_through_the_n2c_path() {
    let sk = key();
    let (validator, mempool, mut input, mut coin) = setup(&sk);
    for n in 1..=8 {
        let bytes = spend(&sk, input, coin);
        let conway = Era::Conway.to_era_index() as u16;
        validator
            .validate_tx(conway, &bytes)
            .unwrap_or_else(|e| panic!("chained tx {n} must validate: {e:?}"));
        let hash = admit_n2c_tx(&validator, &mempool, conway, &bytes, Default::default())
            .unwrap_or_else(|e| panic!("chained tx {n} must be admitted: {e}"));
        input = TransactionInput {
            transaction_id: hash,
            index: 0,
        };
        coin -= FEE;
    }
    assert_eq!(mempool.len(), 8, "the whole chain is in the mempool");
}

fn conway() -> u16 {
    Era::Conway.to_era_index() as u16
}

/// The verdict on `bytes` over a COPY of the pool's outputs, the view admission had before it
/// read through the pool: the same checks and the same conversion of their errors. (No tx here
/// votes, so a refusal of the MEMPOOL rule's own is the whole answer.)
async fn verdict_over_a_copy(validator: &LedgerTxValidator, bytes: &[u8]) -> String {
    let (_, tx) = crate::node::serve::match_tx(conway(), conway(), bytes).expect("decodes");
    let pool = validator.mempool.as_ref().expect("a pool");
    let ledger = validator.ledger.read().await;
    let params = &ledger.epochs.protocol_params;
    let view = dugite_ledger::utxo::CompositeUtxoView::new(
        &ledger.utxo.utxo_set,
        pool.virtual_utxo_snapshot(),
    );
    let context = ledger
        .mempool_validation_context()
        .with_network(validator.network);
    if let Some(refusal) = dugite_tx_admission::mempool_only_refusal(
        &tx,
        &context,
        params.protocol_version_major,
        &view,
    ) {
        let refused: Result<(), dugite_network::TxValidationError> = Err(refusal.into());
        return format!("{refused:?}");
    }
    let verdict = dugite_ledger::validation::validate_transaction_with_context(
        &tx,
        &view,
        params,
        0,
        bytes.len() as u64,
        Some(&validator.slot_config),
        context,
    )
    .map_err(|errors| {
        dugite_tx_admission::rejection_from_validation_errors(
            errors,
            &tx,
            &view,
            params.protocol_version_major,
        )
    });
    format!("{verdict:?}")
}

/// Admission reads the pooled outputs one at a time where it used to copy them all. Over a
/// chain of pooled txs, every way a tx can name an output gets the verdict the copy gave: as
/// input, reference input and collateral; unspent, spent by a pooled tx, never made; also on
/// the chain, whose value wins; and after the tx that made it left the pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reading_through_the_pool_gives_the_verdicts_of_a_copy() {
    let sk = key();
    let (validator, mempool, funding, coin) = setup(&sk);
    let second = TransactionInput {
        transaction_id: Hash32::from_bytes([0x5b; 32]),
        index: 0,
    };
    let own = 10_000_000;
    validator
        .ledger
        .write()
        .await
        .utxo
        .utxo_set
        .insert(second.clone(), out(&sk, own));

    // A makes two outputs; B spends the first.
    let half = (coin - FEE) / 2;
    let a = signed(&sk, |body| {
        body.inputs = vec![funding];
        body.outputs = vec![out(&sk, half), out(&sk, half)];
    });
    let a = admit_n2c_tx(&validator, &mempool, conway(), &a, Default::default()).expect("A");
    let of = |transaction_id, index| TransactionInput {
        transaction_id,
        index,
    };
    let (spent, unspent) = (of(a, 0), of(a, 1));
    let b = spend(&sk, spent.clone(), half);
    let b = admit_n2c_tx(&validator, &mempool, conway(), &b, Default::default()).expect("B");
    let nowhere = of(a, 7);

    let reading = |input: &TransactionInput| {
        signed(&sk, |body| {
            body.inputs = vec![second.clone()];
            body.reference_inputs = vec![input.clone()];
            body.outputs = vec![out(&sk, own - FEE)];
        })
    };
    let pledging = |input: &TransactionInput| {
        signed(&sk, |body| {
            body.inputs = vec![second.clone()];
            body.collateral = vec![input.clone()];
            body.outputs = vec![out(&sk, own - FEE)];
        })
    };
    let cases = [
        (
            "spends an unspent output",
            spend(&sk, unspent.clone(), half),
        ),
        ("spends a spent output", spend(&sk, spent.clone(), half)),
        (
            "spends the end of the chain",
            spend(&sk, of(b, 0), half - FEE),
        ),
        ("reads an unspent output", reading(&unspent)),
        ("reads a spent output", reading(&spent)),
        ("reads the end of the chain", reading(&of(b, 0))),
        ("pledges an unspent output", pledging(&unspent)),
        ("pledges a spent output", pledging(&spent)),
        ("spends no output", spend(&sk, nowhere.clone(), half)),
        ("reads no output", reading(&nowhere)),
        ("pledges no output", pledging(&nowhere)),
        (
            "spends more than the output holds",
            spend(&sk, unspent.clone(), half + 1),
        ),
    ];
    let judge = async |names_refused: &[&str], stage: &str| {
        for (name, bytes) in &cases {
            let through = format!("{:?}", validator.validate_tx(conway(), bytes));
            assert_eq!(
                through,
                verdict_over_a_copy(&validator, bytes).await,
                "{stage}: {name}"
            );
            let refused = names_refused.iter().any(|part| name.contains(part));
            assert_eq!(through != "Ok(())", refused, "{stage}: {name}: {through}");
        }
    };
    judge(&[" no output", "more than"], "chained").await;

    // The unspent output is on the chain too, with another value: the chain's counts.
    validator
        .ledger
        .write()
        .await
        .utxo
        .utxo_set
        .insert(unspent.clone(), out(&sk, half + 1));
    judge(&[" no output", "spends an unspent"], "on the chain as well").await;

    // A leaves the pool, and B with it: only what the chain holds is left.
    mempool.remove_tx_with_reason(&a, dugite_mempool::MempoolRemoveReason::Evicted);
    assert_eq!(mempool.len(), 0);
    judge(
        &[
            " no output",
            "spends an unspent",
            "a spent output",
            "end of the chain",
        ],
        "after the pool lost them",
    )
    .await;
}

/// An input that a pooled tx makes is in the UTxO the MEMPOOL rule asks: next to an input that
/// does not exist the tx is refused for that one, and all its inputs are spent only once the
/// pooled tx has left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_output_of_a_pooled_tx_counts_as_an_unspent_input() {
    use dugite_network::TxValidationError as E;
    let sk = key();
    let (validator, mempool, funding, coin) = setup(&sk);
    let parent = spend(&sk, funding, coin);
    let parent = admit_n2c_tx(&validator, &mempool, conway(), &parent, Default::default())
        .expect("the parent");
    let of = |index| TransactionInput {
        transaction_id: parent,
        index,
    };
    let child = spend(&sk, of(0), coin - FEE);
    let half = signed(&sk, |body| {
        body.inputs = vec![of(0), of(7)];
        body.outputs = vec![out(&sk, coin - 2 * FEE)];
    });
    validator
        .validate_tx(conway(), &child)
        .expect("the pooled output is there to spend");
    let refused = validator
        .validate_tx(conway(), &half)
        .expect_err("one input does not exist");
    let failures = match refused {
        E::Multiple(failures) => failures,
        one => vec![one],
    };
    let names_the_missing_one =
        |e: &E| matches!(e, E::BadInputsUTxO { inputs } if inputs[..] == [of(7).to_string()]);
    assert!(failures.iter().any(names_the_missing_one), "{failures:?}");
    assert!(
        !failures
            .iter()
            .any(|e| matches!(e, E::ConwayMempoolFailure { .. })),
        "{failures:?}"
    );

    mempool.remove_tx_with_reason(&parent, dugite_mempool::MempoolRemoveReason::Evicted);
    for bytes in [&child, &half] {
        match validator.validate_tx(conway(), bytes) {
            Err(E::ConwayMempoolFailure { text }) => {
                assert_eq!(text, dugite_tx_admission::ALL_INPUTS_SPENT_TEXT)
            }
            other => panic!("expected all inputs spent, got {other:?}"),
        }
    }
}

/// A pooled tx that failed Phase-2 makes one output, its collateral return, at the index after
/// its regular outputs (`mkCollateralTxIn`). A child may use that one and none of the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_of_a_failed_pooled_tx_may_use_only_its_collateral_return() {
    let sk = key();
    let (validator, mempool, funding, coin) = setup(&sk);
    let second = TransactionInput {
        transaction_id: Hash32::from_bytes([0x5b; 32]),
        index: 0,
    };
    let own = 10_000_000;
    validator
        .ledger
        .write()
        .await
        .utxo
        .utxo_set
        .insert(second.clone(), out(&sk, own));
    let returned = coin - FEE;
    let mut failed = Transaction::empty_with_hash(Hash32::from_bytes([0xF1; 32]));
    failed.era = Era::Conway;
    failed.is_valid = false;
    failed.body.inputs = vec![second.clone()];
    failed.body.outputs = vec![out(&sk, own - FEE)];
    failed.body.collateral = vec![funding];
    failed.body.collateral_return = Some(out(&sk, returned));
    let id = failed.hash;
    mempool.add_tx(id, failed, 300).expect("pooled");

    for (index, coin, exists) in [(0, own - FEE, false), (1, returned, true)] {
        let made = TransactionInput {
            transaction_id: id,
            index,
        };
        let reads = signed(&sk, |body| {
            body.inputs = vec![second.clone()];
            body.reference_inputs = vec![made.clone()];
            body.outputs = vec![out(&sk, own - FEE)];
        });
        let pledges = signed(&sk, |body| {
            body.inputs = vec![second.clone()];
            body.collateral = vec![made.clone()];
            body.outputs = vec![out(&sk, own - FEE)];
        });
        for (how, bytes) in [
            ("spends", spend(&sk, made.clone(), coin)),
            ("reads", reads),
            ("pledges", pledges),
        ] {
            let verdict = format!("{:?}", validator.validate_tx(conway(), &bytes));
            assert_eq!(
                verdict,
                verdict_over_a_copy(&validator, &bytes).await,
                "{how} output {index}"
            );
            assert_eq!(
                verdict == "Ok(())",
                exists,
                "{how} output {index}: {verdict}"
            );
        }
    }
}

/// An output read through the pool is the one its tx carried, byte for byte, with its inline
/// datum and its reference script: a child spends a script-locked output with the script that
/// a pooled output holds, and cannot once that output is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pooled_output_keeps_its_datum_its_script_and_its_bytes() {
    use dugite_ledger::utxo::UtxoLookup;
    use dugite_primitives::transaction::{NativeScript, PlutusData, ScriptRef};

    let sk = key();
    let (validator, mempool, funding, coin) = setup(&sk);
    // `RequireAllOf []`, which always holds: `[1, []]`.
    let hash = dugite_primitives::hash::blake2b_224_tagged(0, &[0x82, 0x01, 0x80]);
    let half = (coin - FEE) / 2;
    let mut holds_the_script = out(&sk, half);
    holds_the_script.script_ref = Some(ScriptRef::native(NativeScript::ScriptAll(vec![])));
    // A list of indefinite length, which a fresh encoding would not give back.
    let datum = vec![0x9f, 0x01, 0xff];
    holds_the_script.datum = OutputDatum::InlineDatum {
        data: PlutusData::List(vec![PlutusData::Integer(1.into())]),
        raw_cbor: Some(datum.clone()),
    };
    let mut locked = out(&sk, half);
    locked.address = Address::Enterprise(EnterpriseAddress {
        network: NetworkId::Testnet,
        payment: Credential::Script(hash),
    });
    let parent = signed(&sk, |body| {
        body.inputs = vec![funding];
        body.outputs = vec![holds_the_script, locked];
    });
    let id =
        admit_n2c_tx(&validator, &mempool, conway(), &parent, Default::default()).expect("parent");
    let of = |index| TransactionInput {
        transaction_id: id,
        index,
    };

    let (_, sent) = crate::node::serve::match_tx(conway(), conway(), &parent).expect("decodes");
    let read = {
        let ledger = validator.ledger.read().await;
        let view = crate::node::forge_snapshot::LivePoolView {
            on_chain: &ledger.utxo.utxo_set,
            pool: &mempool,
        };
        view.lookup(&of(0)).expect("pooled")
    };
    assert_eq!(read, sent.body.outputs[0]);
    assert!(read.raw_cbor.is_some(), "the output's own bytes");
    assert!(read.script_ref.is_some());
    let OutputDatum::InlineDatum { raw_cbor, .. } = &read.datum else {
        panic!("an inline datum: {:?}", read.datum);
    };
    assert_eq!(raw_cbor.as_ref(), Some(&datum));

    let spends_locked = |reference_inputs: Vec<TransactionInput>| {
        signed(&sk, |body| {
            body.inputs = vec![of(1)];
            body.reference_inputs = reference_inputs;
            body.outputs = vec![out(&sk, half - FEE)];
        })
    };
    let with_the_script = spends_locked(vec![of(0)]);
    validator
        .validate_tx(conway(), &with_the_script)
        .expect("the script is in a pooled output");
    assert_eq!(
        verdict_over_a_copy(&validator, &with_the_script).await,
        "Ok(())"
    );
    validator
        .validate_tx(conway(), &spends_locked(vec![]))
        .expect_err("nothing holds the script");
}

/// With the pool one tx short of its limit, judging a tx copies the one pooled output it
/// spends, and none for a tx that spends from the chain. Admission used to copy them all.
/// The times are printed, not judged: they depend on the machine's load.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_submission_to_a_nearly_full_pool_copies_only_the_outputs_it_names() {
    let sk = key();
    let (mut validator, _, funding, coin) = setup(&sk);
    let limit = dugite_mempool::MempoolConfig::default().max_transactions;
    let mempool = Arc::new(Mempool::new(dugite_mempool::MempoolConfig {
        max_bytes: 1 << 30,
        ..Default::default()
    }));
    validator.mempool = Some(mempool.clone());
    let bytes = spend(&sk, funding, coin);
    // The fastest of many, so another process's load does not decide.
    let fastest = || {
        (0..50)
            .map(|_| {
                let start = std::time::Instant::now();
                validator.validate_tx(conway(), &bytes).expect("valid");
                start.elapsed()
            })
            .min()
            .expect("runs")
    };
    let empty = fastest();
    let id = |n: u32, kind: u8| {
        let mut hash = [kind; 32];
        hash[..4].copy_from_slice(&n.to_be_bytes());
        Hash32::from_bytes(hash)
    };
    for n in 1..limit as u32 {
        let mut tx = Transaction::empty_with_hash(id(n, 1));
        tx.body.inputs = vec![TransactionInput {
            transaction_id: id(n, 2),
            index: 0,
        }];
        tx.body.outputs = vec![out(&sk, coin)];
        mempool.add_tx(id(n, 1), tx, 300).expect("room");
    }
    assert_eq!(mempool.virtual_utxo_count(), limit - 1);
    let copied_by = |bytes: &[u8]| {
        let before = mempool.virtual_outputs_copied();
        validator.validate_tx(conway(), bytes).expect("valid");
        mempool.virtual_outputs_copied() - before
    };
    let pooled = TransactionInput {
        transaction_id: id(7, 1),
        index: 0,
    };
    let chained = copied_by(&spend(&sk, pooled, coin));
    let unchained = copied_by(&bytes);
    let full = fastest();
    println!(
        "one submission: empty pool {empty:?}, {} txs {full:?}",
        limit - 1
    );
    assert_eq!((chained, unchained), (1, 0), "outputs copied");
}
