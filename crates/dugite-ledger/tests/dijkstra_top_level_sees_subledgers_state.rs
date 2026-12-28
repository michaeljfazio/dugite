//! #1523: a Dijkstra top-level transaction is validated against the ledger state AFTER
//! its sub-transactions, not before them.
//!
//! cardano-ledger 95b369053fd32422695a81fb7d5289d6dd35eee2 (the revision cardano-node
//! 11.2.1 to 11.2.3 pin through cardano-ledger-dijkstra 0.5.0.0),
//! `eras/dijkstra/impl/src/Cardano/Ledger/Dijkstra/Rules/Ledger.hs`,
//! `dijkstraLedgerTransition`:
//!
//! ```haskell
//! LedgerState utxoStateAfterSubLedgers certStateAfterSubLedgers <-
//!   trans @(EraRule "SUBLEDGERS" era) $ TRC (SubLedgerEnv ..., ledgerState, subStAnnTxs)
//! certStateAfterENTITIES <- trans @(EraRule "ENTITIES" era) $
//!   TRC (EntitiesEnv ..., certStateAfterSubLedgers, stAnnTx)
//! proposalsState <- trans @(EraRule "GOV" era) $
//!   TRC (Conway.GovEnv ... certStateAfterENTITIES ..., proposals, govSignal)
//! ```
//!
//! The batch value check counts every level's DECLARED refund
//! (`dijkstraTotalRefundsTxCerts`, `TxCert.hs`: "no longer need to lookup refunds from
//! the ledger state"), so the only thing that stops two levels from each refunding the
//! same deposit is the top level's CERTS failing on the state the sub-transactions left:
//! `StakeKeyNotRegisteredDELEG`, `ConwayDRepNotRegistered`,
//! `ConwayCommitteeHasPreviouslyResigned`.
//!
//! Every transaction is built in memory, encoded with the production encoder and decoded
//! with the production decoder, then validated through `validate_transaction_with_context`
//! (Phase 1, the mempool entry point) or applied through `apply_block(ValidateAll)`.

use dugite_ledger::state::{BlockValidationMode, DRepRegistration, LedgerState};
use dugite_ledger::validation::{validate_transaction_with_context, ValidationContext};
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, EpochNo, SlotNo};
use dugite_primitives::transaction::{
    AccountBalanceInterval, Anchor, Certificate, GovAction, GovActionId, NativeScript, OutputDatum,
    ProposalProcedure, SubTransaction, Transaction, TransactionBody, TransactionInput,
    TransactionOutput, TransactionWitnessSet, Vote, Voter, VotingProcedure,
};
use dugite_primitives::value::{Lovelace, Value};
use dugite_serialization::{decode_transaction, encode_native_script, encode_transaction};
use std::collections::{BTreeMap, HashMap, HashSet};

const DIJKSTRA_ERA_ID: u16 = 7;
const TOP_INPUT: [u8; 32] = [0x91; 32];
const A_INPUT: [u8; 32] = [0x92; 32];
const B_INPUT: [u8; 32] = [0x93; 32];
const FEE: u64 = 2_000_000;
const KEY_DEPOSIT: u64 = 2_000_000;
const DREP_DEPOSIT: u64 = 3_000_000;
const ADA: u64 = 1_000_000;

fn txin(id: [u8; 32]) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes(id),
        index: 0,
    }
}

/// Always true: the stake, DRep and committee credential, and every input's lock.
fn lock() -> NativeScript {
    NativeScript::ScriptAll(vec![])
}

fn lock_hash() -> Hash28 {
    let mut tagged = vec![0x00u8];
    tagged.extend_from_slice(&encode_native_script(&lock()));
    blake2b_224(&tagged)
}

fn script_cred() -> Credential {
    Credential::Script(lock_hash())
}

fn cred_key() -> Hash32 {
    script_cred().to_typed_hash32()
}

/// Mainnet script reward address of `script_cred()`.
fn reward_addr() -> Vec<u8> {
    let mut a = vec![0xf1];
    a.extend_from_slice(lock_hash().as_bytes());
    a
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

fn locked(lovelace: u64) -> TransactionOutput {
    out_to(script_cred(), lovelace)
}

fn recipient(lovelace: u64) -> TransactionOutput {
    out_to(
        Credential::VerificationKey(Hash28::from_bytes([0xBB; 28])),
        lovelace,
    )
}

fn original_utxo() -> Vec<(TransactionInput, TransactionOutput)> {
    vec![
        (txin(TOP_INPUT), locked(10 * ADA)),
        (txin(A_INPUT), locked(5 * ADA)),
        (txin(B_INPUT), locked(4 * ADA)),
    ]
}

fn sub(
    input: [u8; 32],
    outputs: Vec<TransactionOutput>,
    certificates: Vec<Certificate>,
) -> SubTransaction {
    SubTransaction {
        tx_id: Hash32::ZERO,
        inputs: vec![txin(input)],
        outputs,
        certificates,
        ..Default::default()
    }
}

fn build(body: TransactionBody) -> Transaction {
    let n = body.sub_transactions.len();
    let tx = Transaction {
        hash: Hash32::ZERO,
        era: Era::Dijkstra,
        body,
        witness_set: TransactionWitnessSet {
            native_scripts: vec![lock()],
            ..Default::default()
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };
    let bytes = encode_transaction(&tx);
    let decoded = decode_transaction(DIJKSTRA_ERA_ID, &bytes).expect("the transaction decodes");
    assert_eq!(decoded.era, Era::Dijkstra);
    assert_eq!(decoded.body.sub_transactions.len(), n);
    decoded
}

/// A Dijkstra transaction: the top level spends `input` into `outputs`, pays FEE,
/// carries `certificates`, and has `subs` as sub-transactions.
fn batch(
    input: [u8; 32],
    outputs: Vec<TransactionOutput>,
    certificates: Vec<Certificate>,
    subs: Vec<SubTransaction>,
) -> Transaction {
    build(TransactionBody {
        inputs: vec![txin(input)],
        outputs,
        fee: Lovelace(FEE),
        certificates,
        sub_transactions: subs,
        ..Default::default()
    })
}

fn dereg(refund: u64) -> Certificate {
    Certificate::ConwayStakeDeregistration {
        credential: script_cred(),
        refund: Lovelace(refund),
    }
}

fn reg(deposit: u64) -> Certificate {
    Certificate::ConwayStakeRegistration {
        credential: script_cred(),
        deposit: Lovelace(deposit),
    }
}

fn unreg_drep(refund: u64) -> Certificate {
    Certificate::UnregDRep {
        credential: script_cred(),
        refund: Lovelace(refund),
    }
}

fn resign() -> Certificate {
    Certificate::CommitteeColdResign {
        cold_credential: script_cred(),
        anchor: None,
    }
}

fn params() -> ProtocolParameters {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 12;
    params.key_deposit = Lovelace(KEY_DEPOSIT);
    params.drep_deposit = Lovelace(DREP_DEPOSIT);
    params
}

/// What the ledger holds before the batch.
#[derive(Clone, Copy)]
struct Before {
    /// `script_cred()` is a registered stake credential with a zero balance.
    account: bool,
    /// `script_cred()` is a registered DRep holding DREP_DEPOSIT.
    drep: bool,
    /// `script_cred()` is a current committee member that has not resigned.
    committee: bool,
}

const ACCOUNT: Before = Before {
    account: true,
    drep: false,
    committee: false,
};
const DREP: Before = Before {
    account: false,
    drep: true,
    committee: false,
};
const COMMITTEE: Before = Before {
    account: false,
    drep: false,
    committee: true,
};
const NOTHING: Before = Before {
    account: false,
    drep: false,
    committee: false,
};

fn block_of(txs: Vec<Transaction>) -> Block {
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
                major: 12,
                minor: 0,
            },
            kes_signature: vec![],
        },
        transactions: txs,
        era: Era::Dijkstra,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

fn ledger(before: Before) -> LedgerState {
    let params = params();
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.dijkstra_genesis =
        Some(dugite_primitives::genesis::DijkstraGenesis::shipped_for_tests().into());
    ledger.epoch_length = 100;
    for (input, output) in original_utxo() {
        ledger.utxo.utxo_set.insert(input, output);
    }
    if before.account {
        ledger.certs.reward_accounts.insert(cred_key(), Lovelace(0));
        ledger
            .certs
            .stake_key_deposits
            .insert(cred_key(), KEY_DEPOSIT);
    }
    if before.drep {
        std::sync::Arc::make_mut(&mut ledger.gov.governance)
            .dreps
            .insert(
                cred_key(),
                DRepRegistration {
                    credential: script_cred(),
                    deposit: Lovelace(DREP_DEPOSIT),
                    anchor: None,
                    registered_epoch: EpochNo(0),
                    drep_expiry: EpochNo(100),
                    active: true,
                    delegs: Default::default(),
                },
            );
    }
    if before.committee {
        std::sync::Arc::make_mut(&mut ledger.gov.governance)
            .committee_expiration
            .insert(cred_key(), EpochNo(100));
    }
    ledger
}

/// Apply the transactions as one block through `apply_block(ValidateAll)`. A refused
/// block must leave every original input unspent.
fn apply_all(before: Before, txs: Vec<Transaction>) -> Result<LedgerState, String> {
    let _drafts = dugite_ledger::eras::dijkstra_unjudged::drafts::JudgeWithDrafts::new();
    let mut ledger = ledger(before);
    match ledger.apply_block(&block_of(txs), BlockValidationMode::ValidateAll) {
        Ok(_) => Ok(ledger),
        Err(e) => {
            for (input, _) in original_utxo() {
                assert!(
                    ledger.utxo.utxo_set.contains(&input),
                    "a refused block must leave {input} unspent"
                );
            }
            Err(format!("{e:?}"))
        }
    }
}

fn apply(before: Before, tx: Transaction) -> Result<LedgerState, String> {
    apply_all(before, vec![tx])
}

fn total_lovelace(ledger: &LedgerState) -> u128 {
    ledger
        .utxo
        .utxo_set
        .iter()
        .into_iter()
        .map(|(_, o)| o.value.coin.0 as u128)
        .sum()
}

/// The mempool entry point: Phase 1 over the ledger state `before`, with the registries
/// the production contexts supply.
fn phase1(before: Before, tx: &Transaction) -> Result<(), String> {
    let params = params();
    let mut utxo = dugite_ledger::utxo::UtxoSet::new();
    for (input, output) in original_utxo() {
        utxo.insert(input, output);
    }
    let mut ctx = ValidationContext::new()
        .with_network(NetworkId::Mainnet)
        .with_epoch(1)
        .with_reward_accounts(if before.account {
            HashMap::from([(cred_key(), Lovelace(0))])
        } else {
            HashMap::new()
        })
        .with_stake_key_deposits(if before.account {
            HashMap::from([(cred_key(), KEY_DEPOSIT)])
        } else {
            HashMap::new()
        })
        .with_dreps(if before.drep {
            HashSet::from([cred_key()])
        } else {
            HashSet::new()
        })
        .with_drep_deposits(if before.drep {
            HashMap::from([(cred_key(), DREP_DEPOSIT)])
        } else {
            HashMap::new()
        })
        .with_committee_members(if before.committee {
            HashSet::from([cred_key()])
        } else {
            HashSet::new()
        })
        .with_committee_resigned(HashSet::new());
    ctx.registered_pools = Some(Default::default());
    ctx.vote_delegations = Some(Default::default());
    validate_transaction_with_context(tx, &utxo, &params, 1, 600, None, ctx)
        .map_err(|errors| format!("{errors:?}"))
}

fn refused_by_apply(before: Before, tx: Transaction, why: &str) -> String {
    match apply(before, tx) {
        Ok(_) => panic!("{why}, but the block applied"),
        Err(e) => e,
    }
}

// ---------------------------------------------------------------------------
// Stake credentials
// ---------------------------------------------------------------------------

/// The sub-transaction deregisters the credential and takes its 2 ADA deposit back; so
/// does the top level. The batch balances (consumed 10 + 5 + 2 + 2, produced 7 + 10 + 2),
/// so it is only the top level's own deregistration check that can refuse it: the
/// credential is gone by the time CERTS runs.
fn double_stake_dereg() -> Transaction {
    let a = sub(
        A_INPUT,
        vec![recipient(5 * ADA + KEY_DEPOSIT)],
        vec![dereg(KEY_DEPOSIT)],
    );
    batch(
        TOP_INPUT,
        vec![recipient(10 * ADA)],
        vec![dereg(KEY_DEPOSIT)],
        vec![a],
    )
}

#[test]
fn a_stake_credential_deregistered_at_two_batch_levels_is_refused_by_apply() {
    let err = refused_by_apply(
        ACCOUNT,
        double_stake_dereg(),
        "the same credential deregistered twice must be refused",
    );
    eprintln!("double stake dereg refused with: {err}");
    // apply_block renders the failure as text, ending in the Haskell constructor.
    assert!(err.contains("StakeKeyNotRegisteredDELEG"), "got: {err}");
}

#[test]
fn phase1_refuses_a_stake_credential_deregistered_at_two_batch_levels() {
    let err = phase1(ACCOUNT, &double_stake_dereg()).expect_err("Phase 1 must refuse");
    eprintln!("double stake dereg in Phase 1: {err}");
    assert!(
        err.contains("StakeKeyNotRegisteredForDeregistration"),
        "got: {err}"
    );
}

/// Control: ONE deregistration, at the top level, with an unrelated sub-transaction.
/// Consumed 10 + 5 + 2, produced 5 + 10 + 2.
#[test]
fn a_single_stake_deregistration_with_a_sub_tx_applies() {
    let a = sub(A_INPUT, vec![recipient(5 * ADA)], vec![]);
    let tx = batch(
        TOP_INPUT,
        vec![recipient(10 * ADA)],
        vec![dereg(KEY_DEPOSIT)],
        vec![a],
    );
    phase1(ACCOUNT, &tx).unwrap_or_else(|e| panic!("Phase 1 must accept, got: {e}"));
    let ledger = apply(ACCOUNT, tx).unwrap_or_else(|e| panic!("must apply, got: {e}"));
    assert!(!ledger.certs.reward_accounts.contains_key(&cred_key()));
    // B_INPUT (4) is untouched; the batch created 5 + 10.
    assert_eq!(total_lovelace(&ledger), (4 * ADA + 15 * ADA) as u128);
}

/// Two SUB-transactions deregister the credential: refused by the sub-level fold
/// (SUBCERTS), as before. A control that this fix leaves that path alone.
#[test]
fn a_stake_credential_deregistered_by_two_sub_txs_is_refused_by_apply() {
    let a = sub(
        A_INPUT,
        vec![recipient(5 * ADA + KEY_DEPOSIT)],
        vec![dereg(KEY_DEPOSIT)],
    );
    let b = sub(
        B_INPUT,
        vec![recipient(4 * ADA + KEY_DEPOSIT)],
        vec![dereg(KEY_DEPOSIT)],
    );
    let tx = batch(TOP_INPUT, vec![recipient(8 * ADA)], vec![], vec![a, b]);
    refused_by_apply(ACCOUNT, tx, "two sub-txs cannot both deregister");
}

/// The sub-transaction registers the credential (2 ADA deposit); the top level
/// deregisters it and takes the deposit back. Valid in Haskell: CERTS runs on the state
/// SUBLEDGERS left, where the credential IS registered. Before the fix the top level was
/// checked against the pre-batch state, where it is not, and refused.
/// Consumed 10 + 5 + 2 (refund), produced 3 + 10 + 2 (fee) + 2 (deposit).
#[test]
fn a_top_level_may_deregister_a_credential_a_sub_tx_registered() {
    let a = sub(
        A_INPUT,
        vec![recipient(5 * ADA - KEY_DEPOSIT)],
        vec![reg(KEY_DEPOSIT)],
    );
    let tx = batch(
        TOP_INPUT,
        vec![recipient(10 * ADA)],
        vec![dereg(KEY_DEPOSIT)],
        vec![a],
    );
    phase1(NOTHING, &tx).unwrap_or_else(|e| panic!("Phase 1 must accept, got: {e}"));
    let ledger = apply(NOTHING, tx).unwrap_or_else(|e| panic!("must apply, got: {e}"));
    assert!(!ledger.certs.reward_accounts.contains_key(&cred_key()));
}

/// The sub-transaction registers the credential; so does the top level
/// (`DelegAccountAlreadyRegistered`, the old `StakeKeyRegisteredDELEG`).
/// Consumed 10 + 5, produced 3 + 8 + 2 (fee) + 2 + 2 (deposits).
#[test]
fn a_stake_credential_registered_at_two_batch_levels_is_refused() {
    let build_tx = || {
        let a = sub(
            A_INPUT,
            vec![recipient(5 * ADA - KEY_DEPOSIT)],
            vec![reg(KEY_DEPOSIT)],
        );
        batch(
            TOP_INPUT,
            vec![recipient(10 * ADA - 2 * KEY_DEPOSIT)],
            vec![reg(KEY_DEPOSIT)],
            vec![a],
        )
    };
    let err = phase1(NOTHING, &build_tx()).expect_err("Phase 1 must refuse");
    eprintln!("double stake registration in Phase 1: {err}");
    assert!(err.contains("StakeKeyAlreadyRegistered"), "got: {err}");
    refused_by_apply(NOTHING, build_tx(), "a double registration must be refused");
}

// ---------------------------------------------------------------------------
// DReps (the comment on #1523)
// ---------------------------------------------------------------------------

/// A sub-transaction and the top level each unregister the DRep, each declaring the 3 ADA
/// deposit. Consumed 10 + 5 + 3 + 3, produced 8 + 11 + 2.
fn double_drep_unreg() -> Transaction {
    let a = sub(
        A_INPUT,
        vec![recipient(5 * ADA + DREP_DEPOSIT)],
        vec![unreg_drep(DREP_DEPOSIT)],
    );
    batch(
        TOP_INPUT,
        vec![recipient(10 * ADA + DREP_DEPOSIT - FEE)],
        vec![unreg_drep(DREP_DEPOSIT)],
        vec![a],
    )
}

#[test]
fn a_drep_unregistered_at_two_batch_levels_is_refused_by_apply() {
    let tx = double_drep_unreg();
    let err = refused_by_apply(DREP, tx, "the same DRep unregistered twice must be refused");
    eprintln!("double DRep unreg refused with: {err}");
    assert!(err.contains("DRepNotRegistered"), "got: {err}");
}

#[test]
fn phase1_refuses_a_drep_unregistered_at_two_batch_levels() {
    let err = phase1(DREP, &double_drep_unreg()).expect_err("Phase 1 must refuse");
    eprintln!("double DRep unreg in Phase 1: {err}");
    assert!(err.contains("DRepNotRegistered"), "got: {err}");
}

/// Control: one unregistration at the top level, an unrelated sub-transaction.
#[test]
fn a_single_drep_unregistration_with_a_sub_tx_applies() {
    let a = sub(A_INPUT, vec![recipient(5 * ADA)], vec![]);
    let tx = batch(
        TOP_INPUT,
        vec![recipient(10 * ADA + DREP_DEPOSIT - FEE)],
        vec![unreg_drep(DREP_DEPOSIT)],
        vec![a],
    );
    phase1(DREP, &tx).unwrap_or_else(|e| panic!("Phase 1 must accept, got: {e}"));
    let ledger = apply(DREP, tx).unwrap_or_else(|e| panic!("must apply, got: {e}"));
    assert!(!ledger.gov.governance.dreps.contains_key(&cred_key()));
}

/// A sub-transaction registers the DRep, the top level unregisters it with the deposit
/// the sub-transaction paid. Valid: the top level's GOVCERT sees the DRep.
/// Consumed 10 + 5 + 3 (refund), produced 2 + 9 + 2 (fee) + 3 (deposit) + 2 ... see below.
#[test]
fn a_top_level_may_unregister_a_drep_a_sub_tx_registered() {
    // sub: spends 5, pays the 3 deposit, outputs 2. top: spends 10, takes 3 back, pays 2
    // fee, outputs 11. consumed 10 + 5 + 3 = 18; produced 2 + 11 + 2 + 3 = 18.
    let a = sub(
        A_INPUT,
        vec![recipient(5 * ADA - DREP_DEPOSIT)],
        vec![Certificate::RegDRep {
            credential: script_cred(),
            deposit: Lovelace(DREP_DEPOSIT),
            anchor: None,
        }],
    );
    let tx = batch(
        TOP_INPUT,
        vec![recipient(11 * ADA)],
        vec![unreg_drep(DREP_DEPOSIT)],
        vec![a],
    );
    phase1(NOTHING, &tx).unwrap_or_else(|e| panic!("Phase 1 must accept, got: {e}"));
    let ledger = apply(NOTHING, tx).unwrap_or_else(|e| panic!("must apply, got: {e}"));
    assert!(!ledger.gov.governance.dreps.contains_key(&cred_key()));
}

/// Two transactions of one block: the first unregisters the DRep in a SUB-transaction,
/// the second (a plain transaction) unregisters it again. The block-level registries are
/// refreshed after a transaction that carries certificates; a sub-transaction's
/// certificates count (Haskell's LEDGERS folds LEDGER over the block, and LEDGER's
/// SUBLEDGERS runs inside each).
#[test]
fn a_later_tx_of_the_block_sees_a_sub_txs_drep_unregistration() {
    // tx1: top spends 10, outputs 8 + fee 2; sub spends 5, refund 3, outputs 8.
    let a = sub(
        A_INPUT,
        vec![recipient(5 * ADA + DREP_DEPOSIT)],
        vec![unreg_drep(DREP_DEPOSIT)],
    );
    let tx1 = batch(TOP_INPUT, vec![recipient(8 * ADA)], vec![], vec![a]);
    // tx2: spends 4, refund 3, outputs 5 + fee 2.
    let tx2 = batch(
        B_INPUT,
        vec![recipient(5 * ADA)],
        vec![unreg_drep(DREP_DEPOSIT)],
        vec![],
    );
    let err = apply_all(DREP, vec![tx1, tx2])
        .map(|_| ())
        .expect_err("the second unregistration must be refused");
    eprintln!("second-tx DRep unreg refused with: {err}");
    assert!(err.contains("DRepNotRegistered"), "got: {err}");
}

// ---------------------------------------------------------------------------
// Committee members
// ---------------------------------------------------------------------------

/// A sub-transaction resigns the cold credential; so does the top level
/// (`ConwayCommitteeHasPreviouslyResigned`). Neither moves value beyond the fee.
fn double_resign() -> Transaction {
    let a = sub(A_INPUT, vec![recipient(5 * ADA)], vec![resign()]);
    batch(TOP_INPUT, vec![recipient(8 * ADA)], vec![resign()], vec![a])
}

#[test]
fn a_committee_member_resigned_at_two_batch_levels_is_refused_by_apply() {
    let err = refused_by_apply(
        COMMITTEE,
        double_resign(),
        "a resigned member cannot resign again",
    );
    eprintln!("double resign refused with: {err}");
    assert!(err.contains("CommitteeHasPreviouslyResigned"), "got: {err}");
}

#[test]
fn phase1_refuses_a_committee_member_resigned_at_two_batch_levels() {
    let err = phase1(COMMITTEE, &double_resign()).expect_err("Phase 1 must refuse");
    eprintln!("double resign in Phase 1: {err}");
    assert!(err.contains("CommitteeHasPreviouslyResigned"), "got: {err}");
}

/// Control: one resignation at the top level.
#[test]
fn a_single_committee_resignation_with_a_sub_tx_applies() {
    let a = sub(A_INPUT, vec![recipient(5 * ADA)], vec![]);
    let tx = batch(TOP_INPUT, vec![recipient(8 * ADA)], vec![resign()], vec![a]);
    phase1(COMMITTEE, &tx).unwrap_or_else(|e| panic!("Phase 1 must accept, got: {e}"));
    apply(COMMITTEE, tx).unwrap_or_else(|e| panic!("must apply, got: {e}"));
}

// ---------------------------------------------------------------------------
// Withdrawals
// ---------------------------------------------------------------------------

/// A sub-transaction deregisters the credential; the top level withdraws zero from its
/// account. `WithdrawalAccountsMissing` (Rules/Entities.hs): the top level's withdrawal
/// accounts must exist in the CURRENT accounts, the ones SUBLEDGERS left.
#[test]
fn phase1_refuses_a_top_level_withdrawal_from_an_account_a_sub_tx_removed() {
    let a = sub(
        A_INPUT,
        vec![recipient(5 * ADA + KEY_DEPOSIT)],
        vec![dereg(KEY_DEPOSIT)],
    );
    let tx = build(TransactionBody {
        inputs: vec![txin(TOP_INPUT)],
        outputs: vec![recipient(8 * ADA)],
        fee: Lovelace(FEE),
        withdrawals: BTreeMap::from([(reward_addr(), Lovelace(0))]),
        sub_transactions: vec![a],
        ..Default::default()
    });
    let err = phase1(ACCOUNT, &tx).expect_err("Phase 1 must refuse");
    eprintln!("withdrawal from a removed account in Phase 1: {err}");
    assert!(
        err.contains("ConwayWithdrawalsMissingAccounts"),
        "got: {err}"
    );
}

// ---------------------------------------------------------------------------
// GOV: votes and proposals read the CERTS result
// ---------------------------------------------------------------------------

fn an_action() -> GovActionId {
    GovActionId {
        transaction_id: Hash32::from_bytes([0x77; 32]),
        action_index: 0,
    }
}

/// A sub-transaction unregisters the DRep; the top level's vote names it. `GOV` reads
/// `certStateAfterENTITIES`, which is the state after SUBLEDGERS: `VotersDoNotExist`.
#[test]
fn phase1_refuses_a_top_level_vote_by_a_drep_a_sub_tx_unregistered() {
    let vote_tx = |subs: Vec<SubTransaction>| {
        build(TransactionBody {
            inputs: vec![txin(TOP_INPUT)],
            outputs: vec![recipient(8 * ADA)],
            fee: Lovelace(FEE),
            voting_procedures: BTreeMap::from([(
                Voter::DRep(script_cred()),
                BTreeMap::from([(
                    an_action(),
                    VotingProcedure {
                        vote: Vote::Yes,
                        anchor: None,
                    },
                )]),
            )]),
            sub_transactions: subs,
            ..Default::default()
        })
    };
    let unreg = sub(
        A_INPUT,
        vec![recipient(5 * ADA + DREP_DEPOSIT)],
        vec![unreg_drep(DREP_DEPOSIT)],
    );
    let err = phase1(DREP, &vote_tx(vec![unreg])).expect_err("Phase 1 must refuse");
    eprintln!("vote by a removed DRep in Phase 1: {err}");
    assert!(err.contains("VotersDoNotExist"), "got: {err}");
    // Control: no sub-transaction removed the DRep, so it is a known voter.
    let plain = sub(A_INPUT, vec![recipient(5 * ADA)], vec![]);
    if let Err(control) = phase1(DREP, &vote_tx(vec![plain])) {
        assert!(!control.contains("VotersDoNotExist"), "got: {control}");
    }
}

/// A sub-transaction deregisters the credential; the top level's proposal returns its
/// deposit to that account. `ProposalReturnAccountDoesNotExist`, judged on the accounts
/// after SUBLEDGERS.
#[test]
fn phase1_refuses_a_top_level_proposal_returning_to_an_account_a_sub_tx_removed() {
    let proposal_tx = |subs: Vec<SubTransaction>| {
        build(TransactionBody {
            inputs: vec![txin(TOP_INPUT)],
            outputs: vec![recipient(8 * ADA)],
            fee: Lovelace(FEE),
            proposal_procedures: vec![ProposalProcedure {
                deposit: params().gov_action_deposit,
                return_addr: reward_addr(),
                gov_action: GovAction::InfoAction,
                anchor: Anchor {
                    url: "https://example.invalid/a".to_string(),
                    data_hash: Hash32::ZERO,
                },
            }],
            sub_transactions: subs,
            ..Default::default()
        })
    };
    let remove = sub(
        A_INPUT,
        vec![recipient(5 * ADA + KEY_DEPOSIT)],
        vec![dereg(KEY_DEPOSIT)],
    );
    let err = phase1(ACCOUNT, &proposal_tx(vec![remove])).expect_err("Phase 1 must refuse");
    eprintln!("proposal returning to a removed account in Phase 1: {err}");
    assert!(
        err.contains("ProposalReturnAccountDoesNotExist"),
        "got: {err}"
    );
    // Control: the account is still there.
    let plain = sub(A_INPUT, vec![recipient(5 * ADA)], vec![]);
    let control = phase1(ACCOUNT, &proposal_tx(vec![plain]))
        .expect_err("the deposit does not balance in this fixture");
    assert!(
        !control.contains("ProposalReturnAccountDoesNotExist"),
        "got: {control}"
    );
}

// ---------------------------------------------------------------------------
// Withdrawals are checked against the ORIGINAL accounts too (review of #1529)
// ---------------------------------------------------------------------------

/// A sub-transaction registers the credential; the top level withdraws ZERO from it.
/// `validateWithdrawalsAgainstOriginalAccounts` (`Rules/Entities.hs:291`, normal mode
/// `checkNonLegacy` L364-374) refuses any top-level withdrawal whose account is absent
/// from the ORIGINAL accounts, a zero one included, before the current-accounts check.
/// Consumed 10 + 5, produced 3 + 8 + 2 (fee) + 2 (deposit).
fn withdraw_from_sub_registered() -> Transaction {
    let a = sub(
        A_INPUT,
        vec![recipient(5 * ADA - KEY_DEPOSIT)],
        vec![reg(KEY_DEPOSIT)],
    );
    build(TransactionBody {
        inputs: vec![txin(TOP_INPUT)],
        outputs: vec![recipient(8 * ADA)],
        fee: Lovelace(FEE),
        withdrawals: BTreeMap::from([(reward_addr(), Lovelace(0))]),
        sub_transactions: vec![a],
        ..Default::default()
    })
}

#[test]
fn phase1_refuses_a_top_level_withdrawal_from_an_account_a_sub_tx_registered() {
    let err = phase1(NOTHING, &withdraw_from_sub_registered()).expect_err("Phase 1 must refuse");
    eprintln!("withdrawal from a sub-registered account in Phase 1: {err}");
    assert!(
        err.contains("ConwayWithdrawalsMissingAccounts"),
        "got: {err}"
    );
}

#[test]
fn a_top_level_withdrawal_from_an_account_a_sub_tx_registered_is_refused_by_apply() {
    let err = refused_by_apply(
        NOTHING,
        withdraw_from_sub_registered(),
        "the account is not in the original accounts",
    );
    eprintln!("withdrawal from a sub-registered account refused with: {err}");
    assert!(
        err.contains("ConwayWithdrawalsMissingAccounts"),
        "got: {err}"
    );
}

// ---------------------------------------------------------------------------
// SUBENTITIES order: withdrawals, SUBCERTS, THEN direct deposits (`SubEntities.hs:264-278`)
// ---------------------------------------------------------------------------

fn with_direct_deposit(mut s: SubTransaction, lovelace: u64) -> SubTransaction {
    s.direct_deposits = BTreeMap::from([(reward_addr(), Lovelace(lovelace))]);
    s
}

/// A sub-transaction registers the credential and direct-deposits to it in the same
/// body: valid, the deposit lands on the post-certs accounts. Before the reorder
/// `apply_sub_transactions` checked the deposit before the registration and refused it.
#[test]
fn a_sub_tx_may_direct_deposit_to_an_account_its_own_certs_registered() {
    let a = with_direct_deposit(
        sub(
            A_INPUT,
            vec![recipient(5 * ADA - KEY_DEPOSIT)],
            vec![reg(KEY_DEPOSIT)],
        ),
        0,
    );
    let tx = batch(TOP_INPUT, vec![recipient(8 * ADA)], vec![], vec![a]);
    let ledger = apply(NOTHING, tx).unwrap_or_else(|e| panic!("must apply, got: {e}"));
    assert!(ledger.certs.reward_accounts.contains_key(&cred_key()));
}

/// A sub-transaction registers the credential and direct-deposits 1 ADA to it; the top
/// level deregisters it. The account holds the deposit by the time CERTS runs:
/// `StakeKeyHasNonZeroAccountBalanceDELEG`.
fn deposit_then_dereg() -> Transaction {
    // Haskell-balanced: the sub-tx spends 5, pays the 2 deposit and funds the 1 ADA
    // direct deposit, so its output is 2.
    let a = with_direct_deposit(
        sub(
            A_INPUT,
            vec![recipient(5 * ADA - KEY_DEPOSIT - ADA)],
            vec![reg(KEY_DEPOSIT)],
        ),
        ADA,
    );
    batch(
        TOP_INPUT,
        vec![recipient(10 * ADA)],
        vec![dereg(KEY_DEPOSIT)],
        vec![a],
    )
}

#[test]
fn phase1_refuses_deregistering_an_account_a_sub_tx_direct_deposited_to() {
    let err = phase1(NOTHING, &deposit_then_dereg()).expect_err("Phase 1 must refuse");
    eprintln!("dereg of a funded account in Phase 1: {err}");
    assert!(err.contains("StakeKeyHasNonZeroBalance"), "got: {err}");
}

#[test]
fn deregistering_an_account_a_sub_tx_direct_deposited_to_is_refused_by_apply() {
    let err = refused_by_apply(
        NOTHING,
        deposit_then_dereg(),
        "the account holds the direct deposit",
    );
    eprintln!("dereg of a funded account refused with: {err}");
    assert!(
        err.contains("has non-zero balance (1000000 lovelace)"),
        "got: {err}"
    );
}

// ---------------------------------------------------------------------------
// Direct deposits are produced value (`Dijkstra/UTxO.hs:115-117, 140-145`)
// ---------------------------------------------------------------------------

/// The sub-tx registers the credential and direct-deposits `deposit` to it, spending 5
/// and outputting `out`. Funded when out + 2 (key deposit) + deposit = 5.
fn deposit_batch(out: u64, deposit: u64) -> Transaction {
    let a = with_direct_deposit(
        sub(A_INPUT, vec![recipient(out)], vec![reg(KEY_DEPOSIT)]),
        deposit,
    );
    batch(TOP_INPUT, vec![recipient(8 * ADA)], vec![], vec![a])
}

/// Creates 1 ADA from nothing: the account gains 1 ADA, the batch gives nothing up.
#[test]
fn an_unfunded_direct_deposit_is_refused() {
    let tx = deposit_batch(5 * ADA - KEY_DEPOSIT, ADA);
    let err = phase1(NOTHING, &tx).expect_err("Phase 1 must refuse");
    eprintln!("unfunded direct deposit in Phase 1: {err}");
    assert!(err.contains("ValueNotConserved"), "got: {err}");
    let err = refused_by_apply(NOTHING, tx, "an unfunded direct deposit creates ADA");
    assert!(err.contains("Value not conserved"), "got: {err}");
}

#[test]
fn a_funded_direct_deposit_is_accepted() {
    let tx = deposit_batch(5 * ADA - KEY_DEPOSIT - ADA, ADA);
    phase1(NOTHING, &tx).unwrap_or_else(|e| panic!("Phase 1 must accept, got: {e}"));
    let ledger = apply(NOTHING, tx).unwrap_or_else(|e| panic!("must apply, got: {e}"));
    assert_eq!(
        ledger.certs.reward_accounts.get(&cred_key()),
        Some(&Lovelace(ADA))
    );
}

// ---------------------------------------------------------------------------
// A phase-2-invalid top level runs no ENTITIES (`Rules/Ledger.hs:423, 466`)
// ---------------------------------------------------------------------------

/// A zero withdrawal from an account that is not registered anywhere, `is_valid = false`:
/// Haskell runs only UTXOW for it, so the withdrawal is never examined.
#[test]
fn phase1_accepts_a_zero_withdrawal_of_a_phase2_invalid_tx() {
    let mut tx = build(TransactionBody {
        inputs: vec![txin(TOP_INPUT)],
        outputs: vec![recipient(8 * ADA)],
        fee: Lovelace(FEE),
        withdrawals: BTreeMap::from([(reward_addr(), Lovelace(0))]),
        sub_transactions: vec![sub(A_INPUT, vec![recipient(5 * ADA)], vec![])],
        ..Default::default()
    });
    tx.is_valid = false;
    if let Err(err) = phase1(NOTHING, &tx) {
        assert!(
            !err.contains("WithdrawalsMissingAccounts")
                && !err.contains("WithdrawalsExceedAccountBalance"),
            "ENTITIES does not run for an is_valid = false tx: {err}"
        );
    }
}

// ---------------------------------------------------------------------------
// The balance intervals of the top level (`Rules/Ledger.hs` L402-442, `Rules/Entities.hs`
// L280-288, cardano-ledger 8af7a3a915)
// ---------------------------------------------------------------------------

const BALANCE: u64 = 150;

/// The sub-transaction withdraws the whole BALANCE of the account, and the top level holds
/// the account to `current` (body key 26) and `starting` (body key 27), exactly.
fn drained_by_a_sub_tx(current: Option<u64>, starting: Option<u64>) -> Transaction {
    let mut a = sub(A_INPUT, vec![recipient(5 * ADA + BALANCE)], vec![]);
    a.withdrawals = BTreeMap::from([(reward_addr(), Lovelace(BALANCE))]);
    let exactly = |balance: Option<u64>| {
        balance
            .map(|b| (reward_addr(), AccountBalanceInterval::exactly(Lovelace(b))))
            .into_iter()
            .collect::<Vec<_>>()
    };
    build(TransactionBody {
        inputs: vec![txin(TOP_INPUT)],
        outputs: vec![recipient(8 * ADA)],
        fee: Lovelace(FEE),
        account_balance_intervals: exactly(current),
        starting_account_balance_intervals: exactly(starting),
        sub_transactions: vec![a],
        ..Default::default()
    })
}

fn ledger_with_balance() -> LedgerState {
    let mut ledger = ledger(ACCOUNT);
    ledger
        .certs
        .reward_accounts
        .insert(cred_key(), Lovelace(BALANCE));
    ledger
}

fn balance(ledger: &LedgerState) -> Option<u64> {
    ledger.certs.reward_accounts.get(&cred_key()).map(|b| b.0)
}

/// Phase 1 as the mempool runs it, in the context of `ledger`.
fn admit(ledger: &LedgerState, tx: &Transaction) -> Result<(), String> {
    let (utxo, params) = (&ledger.utxo.utxo_set, &ledger.epochs.protocol_params);
    let ctx = ledger.mempool_validation_context();
    validate_transaction_with_context(tx, utxo, params, 1, 600, None, ctx)
        .map_err(|errors| errors.iter().map(|e| format!("{e}; ")).collect())
}

/// The account holds 150 and a sub-transaction withdraws it all. Key 26 is held against the
/// 0 that is left, key 27 against the 150 of before. The mempool gives the verdict of the
/// block, in both modes of applying it. A refused block leaves the account and the UTxO as
/// they were, before any caller restores the ledger.
#[test]
fn top_level_balance_intervals_see_the_sub_transactions_as_the_reference_does() {
    let _drafts = dugite_ledger::eras::dijkstra_unjudged::drafts::JudgeWithDrafts::new();
    for (current, starting, refusal) in [
        (Some(0), None, None),
        (
            Some(BALANCE),
            None,
            Some("BalancesOutsideAccountBalanceIntervals"),
        ),
        (None, Some(BALANCE), None),
        (
            None,
            Some(0),
            Some("BalancesOutsideStartingAccountBalanceIntervals"),
        ),
    ] {
        let case = format!("key 26 {current:?}, key 27 {starting:?}");
        let tx = drained_by_a_sub_tx(current, starting);
        let admitted = admit(&ledger_with_balance(), &tx);
        match refusal {
            None => assert_eq!(admitted, Ok(()), "{case}"),
            Some(name) => {
                let err = admitted.expect_err(&case);
                assert!(err.contains(name), "{case}: {err}");
            }
        }
        for mode in [
            BlockValidationMode::ValidateAll,
            BlockValidationMode::ApplyOnly,
        ] {
            let mut ledger = ledger_with_balance();
            let result = ledger.apply_block(&block_of(vec![tx.clone()]), mode);
            match refusal {
                None => {
                    result.unwrap_or_else(|e| panic!("{case}: must apply, got: {e}"));
                    assert_eq!(balance(&ledger), Some(0), "{case}");
                }
                Some(name) => {
                    let err = result.expect_err(&case).to_string();
                    assert!(err.contains(name), "{case}: {err}");
                    assert_eq!(balance(&ledger), Some(BALANCE), "{case}");
                    assert_eq!(ledger.utxo.utxo_set.len(), 3, "{case}");
                    for (input, _) in original_utxo() {
                        assert!(ledger.utxo.utxo_set.contains(&input), "{case}: {input}");
                    }
                }
            }
        }
    }
}

/// An interval of a sub-transaction is held against the accounts the ones before it left: the
/// first withdraws the 150, the second, which has nothing but its interval, sees 0. The
/// mempool and the block agree.
#[test]
fn a_sub_tx_balance_interval_sees_the_sub_transactions_before_it() {
    let _drafts = dugite_ledger::eras::dijkstra_unjudged::drafts::JudgeWithDrafts::new();
    for (declared, holds) in [(0, true), (BALANCE, false)] {
        let mut first = sub(A_INPUT, vec![recipient(5 * ADA + BALANCE)], vec![]);
        first.withdrawals = BTreeMap::from([(reward_addr(), Lovelace(BALANCE))]);
        let mut second = sub(B_INPUT, vec![recipient(4 * ADA)], vec![]);
        second.account_balance_intervals = vec![(
            reward_addr(),
            AccountBalanceInterval::exactly(Lovelace(declared)),
        )];
        let subs = vec![first, second];
        let tx = batch(TOP_INPUT, vec![recipient(8 * ADA)], vec![], subs);
        let mut ledger = ledger_with_balance();
        let admitted = admit(&ledger, &tx);
        let applied = ledger
            .apply_block(&block_of(vec![tx]), BlockValidationMode::ApplyOnly)
            .map_err(|e| e.to_string());
        for verdict in [admitted, applied] {
            match verdict {
                Ok(()) => assert!(holds, "exactly {declared} was accepted"),
                Err(e) => assert!(
                    !holds && e.contains("SubBalancesOutsideAccountBalanceIntervals"),
                    "exactly {declared}: {e}"
                ),
            }
        }
    }
}

/// Neither interval holds, whichever accounts it is held against. ENTITIES does not run for a
/// phase-2-invalid transaction (`Rules/Ledger.hs` L423), so the block applies and takes the
/// collateral only. The same transaction is refused when it is phase-2 valid.
///
/// `ApplyOnly`: the transaction has no Plutus script that could fail. The branch on the tag is
/// the same in both modes.
///
/// The mempool's validation refuses this one for other reasons (no script to evaluate), so
/// there the test is that no interval is among them.
#[test]
fn a_phase2_invalid_tx_is_not_held_to_its_balance_intervals() {
    let _drafts = dugite_ledger::eras::dijkstra_unjudged::drafts::JudgeWithDrafts::new();
    let apply = |is_valid: bool| {
        let mut tx = drained_by_a_sub_tx(Some(7), Some(7));
        tx.is_valid = is_valid;
        tx.body.collateral = vec![txin(B_INPUT)];
        let mut ledger = ledger_with_balance();
        let admitted = admit(&ledger, &tx);
        let result = ledger.apply_block(&block_of(vec![tx]), BlockValidationMode::ApplyOnly);
        (admitted, result, ledger)
    };

    let (admitted, result, _) = apply(true);
    let err = result.expect_err("neither interval holds").to_string();
    let refused = admitted.expect_err("neither interval holds");
    for name in [
        "BalancesOutsideAccountBalanceIntervals",
        "BalancesOutsideStartingAccountBalanceIntervals",
    ] {
        assert!(err.contains(name), "want {name}: {err}");
        assert!(refused.contains(name), "mempool, want {name}: {refused}");
    }

    let (admitted, result, ledger) = apply(false);
    let refused = admitted.err().unwrap_or_default();
    assert!(!refused.contains("AccountBalanceIntervals"), "{refused}");
    result.expect("a phase-2-invalid tx is not held to its intervals");
    assert_eq!(balance(&ledger), Some(BALANCE), "no sub-tx withdrawal");
    let unspent = |id| ledger.utxo.utxo_set.contains(&txin(id));
    assert!(unspent(TOP_INPUT) && unspent(A_INPUT), "no input is spent");
    assert!(!unspent(B_INPUT), "the collateral is taken");
}
