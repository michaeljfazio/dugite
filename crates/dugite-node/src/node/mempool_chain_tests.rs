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
    let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
    tx.era = Era::Conway;
    tx.body.inputs = vec![input];
    tx.body.outputs = vec![out(sk, coin - FEE)];
    tx.body.fee = Lovelace(FEE);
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
