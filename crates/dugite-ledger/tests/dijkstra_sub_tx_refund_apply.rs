//! #1514: a Dijkstra sub-transaction that deregisters a stake credential declares a
//! refund, and `SUBDELEG` compares it with the deposit the account holds.
//!
//! cardano-ledger a88b60bdcf32, `eras/conway/impl/src/Cardano/Ledger/Conway/Rules/Deleg.hs`
//! (`conwayDelegTransition`, `ConwayUnRegCert` branch):
//!
//! ```haskell
//! let (mAccountState, newAccounts) = unregisterConwayAccount stakeCred accounts
//!     checkInvalidRefund = do
//!       SJust suppliedRefund <- Just sMayRefund
//!       accountState <- mAccountState
//!       let expectedRefund = fromCompact $ accountState ^. depositAccountStateL
//!       guard (suppliedRefund /= expectedRefund)
//! ```
//!
//! The deposit is a field of the account (`ConwayAccountState` carries it in every
//! constructor), so a registered account always has one. dugite keeps it in
//! `stake_key_deposits`; a registered credential with no entry there used to skip the
//! comparison and let any declared refund through. Applied through
//! `apply_block(ValidateAll)` as a one-transaction Dijkstra block.

use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    Certificate, NativeScript, OutputDatum, SubTransaction, Transaction, TransactionBody,
    TransactionInput, TransactionOutput, TransactionWitnessSet,
};
use dugite_primitives::value::{Lovelace, Value};
use dugite_serialization::{decode_transaction, encode_native_script, encode_transaction};

const DIJKSTRA_ERA_ID: u16 = 7;
const PV: u64 = 12;
const TOP_INPUT: [u8; 32] = [0x71; 32];
const SUB_INPUT: [u8; 32] = [0x72; 32];

fn txin(id: [u8; 32]) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes(id),
        index: 0,
    }
}

/// Always true; the parent's witness set supplies it, so it satisfies both the
/// parent's input lock and the sub-transaction's certificate credential.
fn script() -> NativeScript {
    NativeScript::ScriptAny(vec![NativeScript::ScriptAll(vec![])])
}

fn script_hash() -> Hash28 {
    let mut tagged = vec![0x00u8];
    tagged.extend_from_slice(&encode_native_script(&script()));
    blake2b_224(&tagged)
}

fn out_to(payment: Credential, lovelace: u64) -> TransactionOutput {
    TransactionOutput {
        address: Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Mainnet,
            payment,
        }),
        value: Value::lovelace(lovelace),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

fn recipient(lovelace: u64) -> TransactionOutput {
    out_to(
        Credential::VerificationKey(Hash28::from_bytes([0xBB; 28])),
        lovelace,
    )
}

/// A sub-transaction deregistering the script credential, declaring `refund`, and
/// paying out the 5 ADA input plus `declared_output_extra`.
fn tx_declaring(refund: u64, declared_output_extra: u64) -> Transaction {
    let sub = SubTransaction {
        tx_id: Hash32::ZERO,
        inputs: vec![txin(SUB_INPUT)],
        outputs: vec![recipient(5_000_000 + declared_output_extra)],
        certificates: vec![Certificate::ConwayStakeDeregistration {
            credential: Credential::Script(script_hash()),
            refund: Lovelace(refund),
        }],
        ..Default::default()
    };
    let tx = Transaction {
        hash: Hash32::ZERO,
        era: Era::Dijkstra,
        body: TransactionBody {
            inputs: vec![txin(TOP_INPUT)],
            outputs: vec![recipient(8_000_000)],
            fee: Lovelace(2_000_000),
            sub_transactions: vec![sub],
            ..Default::default()
        },
        witness_set: TransactionWitnessSet {
            native_scripts: vec![script()],
            ..Default::default()
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };
    let decoded =
        decode_transaction(DIJKSTRA_ERA_ID, &encode_transaction(&tx)).expect("the tx decodes");
    assert_eq!(decoded.era, Era::Dijkstra);
    decoded
}

fn block_of(tx: Transaction) -> Block {
    Block {
        header: BlockHeader {
            header_hash: Hash32::from_bytes([1u8; 32]),
            prev_hash: Hash32::ZERO,
            issuer_vkey: vec![],
            vrf_vkey: vec![],
            vrf_result: VrfOutput {
                output: vec![],
                proof: vec![],
            },
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: dugite_primitives::block::HeaderProtocol::Praos,
            leios: None,
            block_number: BlockNo(1),
            slot: SlotNo(1),
            epoch_nonce: Hash32::ZERO,
            body_size: 0,
            body_hash: Hash32::ZERO,
            operational_cert: OperationalCert {
                hot_vkey: vec![],
                sequence_number: 0,
                kes_period: 0,
                sigma: vec![],
            },
            protocol_version: ProtocolVersion {
                major: PV,
                minor: 0,
            },
            kes_signature: vec![],
        },
        transactions: vec![tx],
        era: Era::Dijkstra,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

/// Apply one block; `deposit` is the entry held for the (registered) credential.
fn apply(tx: Transaction, deposit: Option<u64>) -> (LedgerState, Result<(), String>) {
    let _drafts = dugite_ledger::eras::dijkstra_unjudged::drafts::JudgeWithDrafts::new();
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = PV;
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.dijkstra_genesis =
        Some(dugite_primitives::genesis::DijkstraGenesis::shipped_for_tests().into());
    ledger.epoch_length = 100;
    ledger.utxo.utxo_set.insert(
        txin(TOP_INPUT),
        out_to(Credential::Script(script_hash()), 10_000_000),
    );
    ledger.utxo.utxo_set.insert(
        txin(SUB_INPUT),
        out_to(Credential::Script(script_hash()), 5_000_000),
    );
    let key = Credential::Script(script_hash()).to_typed_hash32();
    ledger.certs.reward_accounts.insert(key, Lovelace(0));
    if let Some(d) = deposit {
        ledger.certs.stake_key_deposits.insert(key, d);
        ledger.certs.total_stake_key_deposits = d;
    }
    let r = ledger
        .apply_block(&block_of(tx), BlockValidationMode::ValidateAll)
        .map_err(|e| format!("{e:?}"));
    (ledger, r)
}

/// The control: with the deposit held, the honest refund applies, so the refusals
/// below are about the missing entry and nothing else in the transaction.
#[test]
fn sub_tx_dereg_declaring_the_held_deposit_applies() {
    let kd = ProtocolParameters::mainnet_defaults().key_deposit.0;
    let (ledger, r) = apply(tx_declaring(kd, kd), Some(kd));
    r.unwrap_or_else(|e| panic!("the honest dereg applies: {e}"));
    assert!(
        !ledger
            .certs
            .reward_accounts
            .contains_key(&Credential::Script(script_hash()).to_typed_hash32()),
        "the credential is deregistered"
    );
}

/// A registered credential with no deposit entry accepts no declared refund.
#[test]
fn sub_tx_dereg_of_a_registered_credential_with_no_deposit_entry_is_refused() {
    let kd = ProtocolParameters::mainnet_defaults().key_deposit.0;
    // 998 ADA: the amount the reviewer's probe minted.
    for declared in [0, kd, 998_000_000] {
        let (ledger, r) = apply(tx_declaring(declared, declared), None);
        let e = r.expect_err(&format!("declared {declared}: the block must be refused"));
        assert!(
            e.contains("RefundIncorrectDELEG"),
            "declared {declared}: refused for the refund, got: {e}"
        );
        assert!(
            ledger.utxo.utxo_set.contains(&txin(SUB_INPUT)),
            "declared {declared}: nothing consumed"
        );
    }
}
