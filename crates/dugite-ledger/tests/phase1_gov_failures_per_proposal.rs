//! The GOV failures of a transaction with several proposals come per proposal.
//!
//! cardano-ledger 95b369053fd32422695a81fb7d5289d6dd35eee2 (cardano-node
//! 11.2.1 - 11.2.3; identical at 54e24ba4858b and 8af7a3a915),
//! `eras/conway/impl/src/Cardano/Ledger/Conway/Rules/Gov.hs`:
//!
//! * L568-570: `proposals <- foldlM' processProposal st $ indexedGovProps ...`
//!   runs every check of one proposal before it moves to the next;
//! * L507-508 and L509-520: inside `processProposal`, `ProposalReturnAccount
//!   DoesNotExist refundAddress` and `TreasuryWithdrawalReturnAccountsDoNotExist
//!   (Map.keys nonRegisteredAccounts)` are raised once PER PROPOSAL;
//! * L604-608: the vote failures come after all the proposal failures.
//!
//! dugite gathered the accounts of all proposals into one failure and grouped
//! the failures by check. The verdict was the same; the failure list (what an
//! N2C submit reply carries) was not.

use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::validation::{validate_transaction_with_context, ValidationError};
use dugite_primitives::address::{Address, ByronAddress};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    Anchor, GovAction, OutputDatum, ProposalProcedure, Transaction, TransactionBody,
    TransactionInput, TransactionOutput, TransactionWitnessSet,
};
use dugite_primitives::value::{Lovelace, Value};

const GOV_DEPOSIT: u64 = 1_000_000;
const KEY_DEPOSIT: u64 = 2_000_000;
const FEE: u64 = 200_000;
const INPUT_AMOUNT: u64 = 100_000_000;

fn byron_out(lovelace: u64) -> TransactionOutput {
    TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0x82, 0x00, 0x01],
        }),
        value: Value::lovelace(lovelace),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

fn seed_input() -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([0xAA; 32]),
        index: 0,
    }
}

/// The return account: a registered key credential.
fn return_account() -> (Vec<u8>, Hash32) {
    let cred = Credential::VerificationKey(dugite_primitives::hash::Hash28::from_bytes([0x42; 28]));
    let mut addr = vec![0xe0];
    addr.extend_from_slice(&[0x42; 28]);
    (addr, cred.to_typed_hash32())
}

fn ledger_at(pv: u64) -> (LedgerState, UtxoSet) {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = pv;
    params.gov_action_deposit = Lovelace(GOV_DEPOSIT);
    params.key_deposit = Lovelace(KEY_DEPOSIT);
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.epoch_length = 100;
    ledger
        .utxo
        .utxo_set
        .insert(seed_input(), byron_out(INPUT_AMOUNT));
    ledger
        .certs
        .reward_accounts
        .insert(return_account().1, Lovelace(0));
    let mut utxo = UtxoSet::new();
    utxo.insert(seed_input(), byron_out(INPUT_AMOUNT));
    (ledger, utxo)
}

/// A reward address of a key credential that is NOT registered.
fn unregistered(n: u8) -> Vec<u8> {
    let mut a = vec![0xe0];
    a.extend_from_slice(&[n; 28]);
    a
}

/// A treasury withdrawal of 1 lovelace to `dest`, returned to `ret`.
fn withdrawal(ret: Vec<u8>, dest: Vec<u8>) -> ProposalProcedure {
    ProposalProcedure {
        deposit: Lovelace(GOV_DEPOSIT),
        return_addr: ret,
        gov_action: GovAction::TreasuryWithdrawals {
            withdrawals: std::iter::once((dest, Lovelace(1))).collect(),
            policy_hash: None,
        },
        anchor: Anchor {
            url: String::new(),
            data_hash: Hash32::ZERO,
        },
    }
}

fn tx_with(tag: u8, proposals: Vec<ProposalProcedure>) -> Transaction {
    let hash = Hash32::from_bytes([tag; 32]);
    let paid = proposals.len() as u64 * GOV_DEPOSIT;
    Transaction {
        era: Era::Conway,
        hash,
        body: TransactionBody {
            inputs: vec![seed_input()],
            outputs: vec![byron_out(INPUT_AMOUNT - FEE - paid)],
            fee: Lovelace(FEE),
            proposal_procedures: proposals,
            ..Default::default()
        },
        witness_set: TransactionWitnessSet {
            vkey_witnesses: Vec::new(),
            native_scripts: Vec::new(),
            bootstrap_witnesses: Vec::new(),
            plutus_v1_scripts: Vec::new(),
            plutus_v2_scripts: Vec::new(),
            plutus_v3_scripts: Vec::new(),
            plutus_v4_scripts: Vec::new(),
            plutus_data: Vec::new(),
            redeemers: Vec::new(),
            raw_redeemers_cbor: None,
            raw_plutus_data_cbor: None,
            original_script_data_hash: None,
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    }
}

fn block_of(tx: Transaction) -> Block {
    Block {
        header: BlockHeader {
            header_hash: Hash32::from_bytes([1; 32]),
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
                major: 10,
                minor: 0,
            },
            kes_signature: vec![],
        },
        transactions: vec![tx],
        era: Era::Conway,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

fn mempool_errors(ledger: &LedgerState, utxo: &UtxoSet, tx: &Transaction) -> Vec<ValidationError> {
    validate_transaction_with_context(
        tx,
        utxo,
        &ledger.epochs.protocol_params,
        100,
        300,
        None,
        ledger.mempool_validation_context(),
    )
    .err()
    .unwrap_or_default()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A compact name for each GOV failure the test cares about.
fn label(e: &ValidationError) -> Option<String> {
    match e {
        ValidationError::ProposalReturnAccountDoesNotExist { bad_addrs } => {
            Some(format!("ReturnAccount{bad_addrs:?}"))
        }
        ValidationError::TreasuryWithdrawalReturnAccountsDoNotExist { bad_addrs } => {
            Some(format!("TreasuryAccounts{bad_addrs:?}"))
        }
        _ => None,
    }
}

fn gov_labels(errors: &[ValidationError]) -> Vec<String> {
    errors.iter().filter_map(label).collect()
}

/// Two TreasuryWithdrawals proposals, each with an unregistered destination
/// (the return account is the registered one): Haskell raises
/// `TreasuryWithdrawalReturnAccountsDoNotExist` twice, once per proposal.
#[test]
fn one_treasury_accounts_failure_per_proposal() {
    let (ledger, utxo) = ledger_at(10);
    let (ret, _) = return_account();
    let tx = tx_with(
        0x80,
        vec![
            withdrawal(ret.clone(), unregistered(0x51)),
            withdrawal(ret, unregistered(0x52)),
        ],
    );
    let errors = mempool_errors(&ledger, &utxo, &tx);
    assert_eq!(
        gov_labels(&errors),
        vec![
            format!("TreasuryAccounts{:?}", [hex(&unregistered(0x51))]),
            format!("TreasuryAccounts{:?}", [hex(&unregistered(0x52))]),
        ],
        "all errors: {errors:?}"
    );
}

/// Both proposals have an unregistered return account AND an unregistered
/// destination: the list runs proposal 0 (return, accounts), then proposal 1
/// (return, accounts), not "all returns, then all accounts".
#[test]
fn failures_are_grouped_by_proposal_not_by_check() {
    let (ledger, utxo) = ledger_at(10);
    let tx = tx_with(
        0x81,
        vec![
            withdrawal(unregistered(0x61), unregistered(0x51)),
            withdrawal(unregistered(0x62), unregistered(0x52)),
        ],
    );
    let errors = mempool_errors(&ledger, &utxo, &tx);
    let want: Vec<String> = vec![
        format!("ReturnAccount{:?}", [hex(&unregistered(0x61))]),
        format!("TreasuryAccounts{:?}", [hex(&unregistered(0x51))]),
        format!("ReturnAccount{:?}", [hex(&unregistered(0x62))]),
        format!("TreasuryAccounts{:?}", [hex(&unregistered(0x52))]),
    ];
    assert_eq!(gov_labels(&errors), want, "all errors: {errors:?}");
    // The verdict is unchanged on the block path.
    let mut ledger = ledger;
    let err = ledger
        .apply_block(&block_of(tx), BlockValidationMode::ValidateAll)
        .expect_err("block must be refused");
    assert!(err
        .to_string()
        .contains("TreasuryWithdrawalReturnAccountsDoNotExist"));
}

/// A proposal with nothing wrong is not reported, and a bad one in the middle
/// is reported alone.
#[test]
fn only_the_bad_proposal_is_reported() {
    let (ledger, utxo) = ledger_at(10);
    let (ret, _) = return_account();
    let good = withdrawal(ret.clone(), ret.clone());
    let bad = withdrawal(ret, unregistered(0x53));
    let tx = tx_with(0x82, vec![good.clone(), bad, good]);
    let errors = mempool_errors(&ledger, &utxo, &tx);
    assert_eq!(
        gov_labels(&errors),
        vec![format!("TreasuryAccounts{:?}", [hex(&unregistered(0x53))])],
        "all errors: {errors:?}"
    );
}
