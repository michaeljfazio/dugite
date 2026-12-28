//! A proposal's `prev_action_id` must name a node of its OWN purpose's graph.
//!
//! cardano-ledger 95b369053fd32422695a81fb7d5289d6dd35eee2 (cardano-node
//! 11.2.1 - 11.2.3; identical at 54e24ba4858b), `eras/conway/impl/src/Cardano/
//! Ledger/Conway/Governance/Proposals.hs` L320-334 (`runProposalsAddAction`):
//!
//! ```haskell
//! update govRelationL parent newId
//!   | parent == ps ^. pRootsL . govRelationL . prRootL = Just ... -- the purpose's root
//!   | SJust parentId <- parent
//!   , Map.member parentId $ ps ^. pGraphL . govRelationL . pGraphNodesL = Just ...
//!   | otherwise = Nothing
//! ```
//!
//! `govRelationL` is the lens of the CHILD's purpose (ParameterChange,
//! HardFork, Committee = NoConfidence + UpdateCommittee, Constitution), so a
//! parent that sits in another purpose's graph gives `Nothing`, which Gov.hs
//! L564-566 turns into `InvalidPrevGovActionId`. Parents are the proposals in
//! the ledger state and the earlier proposals of the same transaction.
//!
//! Each case runs through the mempool validator AND `apply_block(ValidateAll)`.

use std::sync::Arc;

use dugite_ledger::state::{BlockValidationMode, LedgerState, ProposalState};
use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::validation::{validate_transaction_with_context, ValidationError};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, EpochNo, SlotNo};
use dugite_primitives::transaction::{
    Anchor, Constitution, GovAction, GovActionId, OutputDatum, ProposalProcedure,
    ProtocolParamUpdate, Rational, Transaction, TransactionBody, TransactionInput,
    TransactionOutput, TransactionWitnessSet,
};
use dugite_primitives::value::{Lovelace, Value};

#[path = "common/byron_fixture.rs"]
mod byron_fixture;

const GOV_DEPOSIT: u64 = 1_000_000;
const KEY_DEPOSIT: u64 = 2_000_000;
const FEE: u64 = 200_000;
const INPUT_AMOUNT: u64 = 100_000_000;

fn byron_out(lovelace: u64) -> TransactionOutput {
    TransactionOutput {
        address: byron_fixture::address(),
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

fn anchor() -> Anchor {
    Anchor {
        url: String::new(),
        data_hash: Hash32::ZERO,
    }
}

fn parent(tag: u8, index: u32) -> Option<GovActionId> {
    Some(GovActionId {
        transaction_id: Hash32::from_bytes([tag; 32]),
        action_index: index,
    })
}

fn param_change(prev: Option<GovActionId>) -> GovAction {
    GovAction::ParameterChange {
        prev_action_id: prev,
        protocol_param_update: Box::new(ProtocolParamUpdate {
            n_opt: Some(500),
            ..Default::default()
        }),
        policy_hash: None,
    }
}

fn constitution(prev: Option<GovActionId>) -> GovAction {
    GovAction::NewConstitution {
        prev_action_id: prev,
        constitution: Constitution {
            anchor: anchor(),
            script_hash: None,
        },
    }
}

fn hard_fork(prev: Option<GovActionId>) -> GovAction {
    GovAction::HardForkInitiation {
        prev_action_id: prev,
        protocol_version: (11, 0),
    }
}

fn no_confidence(prev: Option<GovActionId>) -> GovAction {
    GovAction::NoConfidence {
        prev_action_id: prev,
    }
}

fn update_committee(prev: Option<GovActionId>) -> GovAction {
    GovAction::UpdateCommittee {
        prev_action_id: prev,
        members_to_remove: vec![],
        members_to_add: Default::default(),
        threshold: Rational {
            numerator: 2,
            denominator: 3,
        },
    }
}

fn proposal(action: GovAction) -> ProposalProcedure {
    ProposalProcedure {
        deposit: Lovelace(GOV_DEPOSIT),
        return_addr: return_account().0,
        gov_action: action,
        anchor: anchor(),
    }
}

/// An in-flight proposal in the ledger state, id `(tag; 32)#0`.
fn in_flight(ledger: &mut LedgerState, tag: u8, action: GovAction) {
    Arc::make_mut(&mut ledger.gov.governance).proposals.insert(
        GovActionId {
            transaction_id: Hash32::from_bytes([tag; 32]),
            action_index: 0,
        },
        ProposalState {
            procedure: proposal(action),
            proposed_epoch: EpochNo(0),
            expires_epoch: EpochNo(100),
            yes_votes: 0,
            no_votes: 0,
            abstain_votes: 0,
            submission_index: 0,
        },
    );
}

fn tx_with_proposals(tag: u8, actions: Vec<GovAction>) -> Transaction {
    let hash = Hash32::from_bytes([tag; 32]);
    let paid = actions.len() as u64 * GOV_DEPOSIT;
    Transaction {
        era: Era::Conway,
        hash,
        body: TransactionBody {
            inputs: vec![seed_input()],
            outputs: vec![byron_out(INPUT_AMOUNT - FEE - paid)],
            fee: Lovelace(FEE),
            proposal_procedures: actions.into_iter().map(proposal).collect(),
            ..Default::default()
        },
        witness_set: TransactionWitnessSet {
            // The spent input is at the fixture Byron address: it needs its witness.
            vkey_witnesses: vec![byron_fixture::witness(&hash)],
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

fn is_bad_prev(e: &ValidationError) -> bool {
    matches!(e, ValidationError::InvalidPrevGovActionId { .. })
}

/// `tx` through both paths. `accepted`: no error at all on either path.
/// Otherwise exactly the `InvalidPrevGovActionId` failures at `bad_indices`.
fn check(mut ledger: LedgerState, utxo: &UtxoSet, tx: Transaction, bad_indices: &[u32]) {
    let errors = mempool_errors(&ledger, utxo, &tx);
    let got: Vec<u32> = errors
        .iter()
        .filter_map(|e| match e {
            ValidationError::InvalidPrevGovActionId { action_index, .. } => Some(*action_index),
            _ => None,
        })
        .collect();
    assert_eq!(got, bad_indices, "mempool; all errors: {errors:?}");
    assert_eq!(
        errors.iter().filter(|e| !is_bad_prev(e)).count(),
        0,
        "no other failure expected; got {errors:?}"
    );
    let result = ledger.apply_block(&block_of(tx), BlockValidationMode::ValidateAll);
    if bad_indices.is_empty() {
        assert!(result.is_ok(), "apply_block must accept: {result:?}");
    } else {
        let err = result.expect_err("apply_block(ValidateAll) must refuse the block");
        assert!(err.to_string().contains("InvalidPrevGovActionId"), "{err}");
    }
}

fn setup() -> (LedgerState, UtxoSet) {
    ledger_at(10)
}

// ---- parents already in the ledger state --------------------------------

#[test]
fn parameter_change_chaining_to_an_in_flight_constitution_is_rejected() {
    let (mut ledger, utxo) = setup();
    in_flight(&mut ledger, 0xC1, constitution(None));
    let tx = tx_with_proposals(0x71, vec![param_change(parent(0xC1, 0))]);
    check(ledger, &utxo, tx, &[0]);
}

#[test]
fn hard_fork_chaining_to_an_in_flight_parameter_change_is_rejected() {
    let (mut ledger, utxo) = setup();
    in_flight(&mut ledger, 0xC2, param_change(None));
    let tx = tx_with_proposals(0x72, vec![hard_fork(parent(0xC2, 0))]);
    check(ledger, &utxo, tx, &[0]);
}

#[test]
fn constitution_chaining_to_an_in_flight_no_confidence_is_rejected() {
    let (mut ledger, utxo) = setup();
    in_flight(&mut ledger, 0xC3, no_confidence(None));
    let tx = tx_with_proposals(0x73, vec![constitution(parent(0xC3, 0))]);
    check(ledger, &utxo, tx, &[0]);
}

#[test]
fn a_treasury_withdrawal_is_never_a_parent() {
    let (mut ledger, utxo) = setup();
    in_flight(
        &mut ledger,
        0xC4,
        GovAction::TreasuryWithdrawals {
            withdrawals: Default::default(),
            policy_hash: None,
        },
    );
    let tx = tx_with_proposals(0x74, vec![param_change(parent(0xC4, 0))]);
    check(ledger, &utxo, tx, &[0]);
}

#[test]
fn parameter_change_chaining_to_an_in_flight_parameter_change_is_accepted() {
    let (mut ledger, utxo) = setup();
    in_flight(&mut ledger, 0xC5, param_change(None));
    let tx = tx_with_proposals(0x75, vec![param_change(parent(0xC5, 0))]);
    check(ledger, &utxo, tx, &[]);
}

/// NoConfidence and UpdateCommittee share ONE purpose (`grCommittee`).
#[test]
fn update_committee_chaining_to_an_in_flight_no_confidence_is_accepted() {
    let (mut ledger, utxo) = setup();
    in_flight(&mut ledger, 0xC6, no_confidence(None));
    let tx = tx_with_proposals(0x76, vec![update_committee(parent(0xC6, 0))]);
    check(ledger, &utxo, tx, &[]);
}

// ---- parents earlier in the same transaction ----------------------------

#[test]
fn parameter_change_chaining_to_a_constitution_earlier_in_the_tx_is_rejected() {
    let (ledger, utxo) = setup();
    let tag = 0x77;
    let tx = tx_with_proposals(tag, vec![constitution(None), param_change(parent(tag, 0))]);
    check(ledger, &utxo, tx, &[1]);
}

#[test]
fn parameter_change_chaining_to_a_parameter_change_earlier_in_the_tx_is_accepted() {
    let (ledger, utxo) = setup();
    let tag = 0x78;
    let tx = tx_with_proposals(tag, vec![param_change(None), param_change(parent(tag, 0))]);
    check(ledger, &utxo, tx, &[]);
}

#[test]
fn update_committee_chaining_to_a_no_confidence_earlier_in_the_tx_is_accepted() {
    let (ledger, utxo) = setup();
    let tag = 0x79;
    let tx = tx_with_proposals(
        tag,
        vec![no_confidence(None), update_committee(parent(tag, 0))],
    );
    check(ledger, &utxo, tx, &[]);
}

// ---- the ApplyOnly (replay) copy of the check ----------------------------
//
// `ApplyOnly` skips the validator, so the GOV apply path in `eras/conway.rs` is
// the only place a bad parent can be refused there. Reverting that copy keeps
// every `ValidateAll` test above green, which is why it has its own tests.

fn apply_only(mut ledger: LedgerState, tx: Transaction) -> Result<(), String> {
    ledger
        .apply_block(&block_of(tx), BlockValidationMode::ApplyOnly)
        .map_err(|e| e.to_string())
}

#[test]
fn apply_only_refuses_a_parent_of_another_purpose() {
    let (mut ledger, _) = setup();
    in_flight(&mut ledger, 0xC7, constitution(None));
    let tx = tx_with_proposals(0x7A, vec![param_change(parent(0xC7, 0))]);
    let err = apply_only(ledger, tx).expect_err("ApplyOnly must refuse a cross-purpose parent");
    assert!(err.contains("InvalidPrevGovActionId"), "{err}");
}

#[test]
fn apply_only_accepts_a_parent_of_the_same_purpose() {
    let (mut ledger, _) = setup();
    in_flight(&mut ledger, 0xC8, param_change(None));
    let tx = tx_with_proposals(0x7B, vec![param_change(parent(0xC8, 0))]);
    let result = apply_only(ledger, tx);
    assert!(result.is_ok(), "{result:?}");
}
