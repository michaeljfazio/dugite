//! `CommitteeHotAuth` (cert 14) and `CommitteeColdResign` (cert 15) run the
//! SAME GOVCERT check, and dugite ran it for cert 14 only.
//!
//! cardano-ledger 95b369053fd32422695a81fb7d5289d6dd35eee2 (the revision
//! cardano-node 11.2.1 - 11.2.3 pin through `cardano-ledger-conway 1.24.0.1`;
//! the files quoted here are byte-identical at 54e24ba4858b, the 11.2.0 pin):
//!
//! * `eras/conway/impl/src/Cardano/Ledger/Conway/Rules/GovCert.hs` L190-208
//!   `checkAndOverwriteCommitteeMemberState`: `failOnJust coldCredResigned
//!   ConwayCommitteeHasPreviouslyResigned`, then `isCurrentMember ||
//!   isPotentialFutureMember ?! ConwayCommitteeIsUnknown`, then
//!   `Map.insert coldCred newMemberState`.
//! * the same file L273-276: `ConwayAuthCommitteeHotKey` and
//!   `ConwayResignCommitteeColdKey` both call it, with `CommitteeHotCredential`
//!   and `CommitteeMemberResigned` as the state they write.
//! * `.../Rules/Certs.hs` L221-225: the certificates of one transaction run
//!   left to right, each against the state the previous one produced.
//!
//! So a resignation by a member that already resigned, or by a credential that
//! is neither a member nor named by a pending `UpdateCommittee`, is rejected;
//! so is a certificate that follows a resignation of the same credential in the
//! same transaction or in an earlier transaction of the same block.
//!
//! Every case is driven through the mempool validator AND through
//! `apply_block(ValidateAll)`.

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
    Anchor, Certificate, GovAction, GovActionId, OutputDatum, ProposalProcedure, Rational,
    Transaction, TransactionBody, TransactionInput, TransactionOutput, TransactionWitnessSet,
    VKeyWitness,
};
use dugite_primitives::value::{Lovelace, Value};

#[path = "common/byron_fixture.rs"]
mod byron_fixture;

const FEE: u64 = 200_000;
const INPUT_AMOUNT: u64 = 10_000_000;

struct Signer {
    sk: dugite_crypto::keys::PaymentSigningKey,
}

impl Signer {
    fn new(seed: u8) -> Self {
        Self {
            sk: dugite_crypto::keys::PaymentSigningKey::from_bytes(&[seed; 32]).unwrap(),
        }
    }
    fn cred(&self) -> Credential {
        Credential::VerificationKey(self.sk.verification_key().hash())
    }
    fn key(&self) -> Hash32 {
        self.cred().to_typed_hash32()
    }
    fn witness(&self, tx_hash: &Hash32) -> VKeyWitness {
        VKeyWitness {
            vkey: self.sk.verification_key().to_bytes().to_vec(),
            signature: self.sk.sign(tx_hash.as_bytes()),
        }
    }
}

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

fn seed_input(n: u8) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([0xA0 + n; 32]),
        index: 0,
    }
}

/// A Conway ledger at protocol 10 whose UTxO holds two seed inputs (so one
/// block can carry two independent transactions), plus the same UTxO for the
/// mempool path.
fn ledger() -> (LedgerState, UtxoSet) {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 10;
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.epoch_length = 100;
    let mut utxo_set = UtxoSet::new();
    for n in 0..2 {
        ledger
            .utxo
            .utxo_set
            .insert(seed_input(n), byron_out(INPUT_AMOUNT));
        utxo_set.insert(seed_input(n), byron_out(INPUT_AMOUNT));
    }
    (ledger, utxo_set)
}

/// `cold` is an elected committee member.
fn elect(ledger: &mut LedgerState, cold: &Signer) {
    Arc::make_mut(&mut ledger.gov.governance)
        .committee_expiration
        .insert(cold.key(), EpochNo(500));
}

/// `cold` holds `CommitteeMemberResigned`.
fn mark_resigned(ledger: &mut LedgerState, cold: &Signer) {
    Arc::make_mut(&mut ledger.gov.governance)
        .committee_resigned
        .insert(cold.key(), None);
}

/// A live `UpdateCommittee` proposal that names `cold` as an incoming member.
fn propose_member(ledger: &mut LedgerState, cold: &Signer) {
    let procedure = ProposalProcedure {
        deposit: Lovelace(0),
        return_addr: vec![0xe0; 29],
        gov_action: GovAction::UpdateCommittee {
            prev_action_id: None,
            members_to_remove: vec![],
            members_to_add: std::iter::once((cold.cred(), 500)).collect(),
            threshold: Rational {
                numerator: 2,
                denominator: 3,
            },
        },
        anchor: Anchor {
            url: String::new(),
            data_hash: Hash32::ZERO,
        },
    };
    Arc::make_mut(&mut ledger.gov.governance).proposals.insert(
        GovActionId {
            transaction_id: Hash32::from_bytes([0xCC; 32]),
            action_index: 0,
        },
        ProposalState {
            procedure,
            proposed_epoch: EpochNo(0),
            expires_epoch: EpochNo(100),
            yes_votes: 0,
            no_votes: 0,
            abstain_votes: 0,
            submission_index: 0,
        },
    );
}

fn resign(cold: &Signer) -> Certificate {
    Certificate::CommitteeColdResign {
        cold_credential: cold.cred(),
        anchor: None,
    }
}

fn auth(cold: &Signer, hot: &Signer) -> Certificate {
    Certificate::CommitteeHotAuth {
        cold_credential: cold.cred(),
        hot_credential: hot.cred(),
    }
}

/// A transaction spending seed input `n`, carrying `certs` (no deposits),
/// witnessed by every signer.
fn tx_with(tag: u8, n: u8, certs: Vec<Certificate>, signers: &[&Signer]) -> Transaction {
    let hash = Hash32::from_bytes([tag; 32]);
    Transaction {
        era: Era::Conway,
        hash,
        body: TransactionBody {
            inputs: vec![seed_input(n)],
            outputs: vec![byron_out(INPUT_AMOUNT - FEE)],
            fee: Lovelace(FEE),
            certificates: certs,
            ..Default::default()
        },
        witness_set: TransactionWitnessSet {
            // The spent input is at the fixture Byron address: its witness too.
            vkey_witnesses: signers
                .iter()
                .map(|s| s.witness(&hash))
                .chain(std::iter::once(byron_fixture::witness(&hash)))
                .collect(),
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

fn block_of(txs: Vec<Transaction>) -> Block {
    block_at(txs, 1, 1)
}

fn block_at(txs: Vec<Transaction>, block_no: u64, slot: u64) -> Block {
    Block {
        header: BlockHeader {
            header_hash: Hash32::from_bytes([block_no as u8; 32]),
            prev_hash: if block_no == 1 {
                Hash32::ZERO
            } else {
                Hash32::from_bytes([(block_no - 1) as u8; 32])
            },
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
            block_number: BlockNo(block_no),
            slot: SlotNo(slot),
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
        transactions: txs,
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
        Some(&ledger.slot_config),
        ledger.mempool_validation_context(),
    )
    .err()
    .unwrap_or_default()
}

fn apply(ledger: &mut LedgerState, txs: Vec<Transaction>) -> Result<(), String> {
    ledger
        .apply_block(&block_of(txs), BlockValidationMode::ValidateAll)
        .map_err(|e| e.to_string())
}

fn is_resigned(e: &ValidationError) -> bool {
    matches!(e, ValidationError::CommitteeHasPreviouslyResigned { .. })
}

fn is_unknown(e: &ValidationError) -> bool {
    matches!(e, ValidationError::UnelectedCommitteeMember { .. })
}

/// The mempool validator raises `want` AND `apply_block(ValidateAll)` refuses
/// the block, naming the Haskell predicate.
fn assert_rejected(
    mut ledger: LedgerState,
    utxo: &UtxoSet,
    tx: Transaction,
    want: &[fn(&ValidationError) -> bool],
    wire_name: &str,
) {
    let errors = mempool_errors(&ledger, utxo, &tx);
    for (i, w) in want.iter().enumerate() {
        assert!(
            errors.iter().any(w),
            "mempool: expected predicate #{i} ({wire_name}); got {errors:?}"
        );
    }
    let result = apply(&mut ledger, vec![tx]);
    let err = result.expect_err("apply_block(ValidateAll) must refuse the block");
    assert!(
        err.contains(wire_name),
        "apply_block must name {wire_name}; got: {err}"
    );
}

fn assert_accepted(mut ledger: LedgerState, utxo: &UtxoSet, tx: Transaction) {
    let errors = mempool_errors(&ledger, utxo, &tx);
    assert!(errors.is_empty(), "mempool must accept; got {errors:?}");
    let result = apply(&mut ledger, vec![tx]);
    assert!(result.is_ok(), "apply_block must accept; got {result:?}");
}

// ---------------------------------------------------------------------------
// A resignation by a member that has already resigned (NDC 00207)
// ---------------------------------------------------------------------------

#[test]
fn resignation_by_a_member_that_already_resigned_is_rejected() {
    let cold = Signer::new(0x31);
    let (mut ledger, utxo) = ledger();
    elect(&mut ledger, &cold);
    mark_resigned(&mut ledger, &cold);
    let tx = tx_with(0x01, 0, vec![resign(&cold)], &[&cold]);
    assert_rejected(
        ledger,
        &utxo,
        tx,
        &[is_resigned],
        "ConwayCommitteeHasPreviouslyResigned",
    );
}

// ---------------------------------------------------------------------------
// A resignation by a resigned credential that holds no term (NDC 00217): both
// GOVCERT predicates fire, in Haskell's order.
// ---------------------------------------------------------------------------

#[test]
fn resignation_by_an_unelected_resigned_credential_raises_both_predicates() {
    let cold = Signer::new(0x32);
    let (mut ledger, utxo) = ledger();
    mark_resigned(&mut ledger, &cold);
    let tx = tx_with(0x02, 0, vec![resign(&cold)], &[&cold]);
    let errors = mempool_errors(&ledger, &utxo, &tx);
    let resigned_at = errors.iter().position(is_resigned);
    let unknown_at = errors.iter().position(is_unknown);
    assert!(
        resigned_at.is_some() && unknown_at.is_some() && resigned_at < unknown_at,
        "failOnJust (resigned) precedes `?!` (unknown) in GovCert.hs L196 / L205; got {errors:?}"
    );
    let err = apply(&mut ledger, vec![tx]).expect_err("block must be refused");
    assert!(
        err.contains("ConwayCommitteeHasPreviouslyResigned"),
        "{err}"
    );
}

// ---------------------------------------------------------------------------
// A resignation by a credential that is not on the committee (NDC 00220, 00343)
// ---------------------------------------------------------------------------

#[test]
fn resignation_by_a_credential_absent_from_the_committee_is_rejected() {
    let cold = Signer::new(0x33);
    let (ledger, utxo) = ledger();
    let tx = tx_with(0x03, 0, vec![resign(&cold)], &[&cold]);
    assert_rejected(ledger, &utxo, tx, &[is_unknown], "not a current CC member");
}

// ---------------------------------------------------------------------------
// Positive controls: what Haskell accepts stays accepted
// ---------------------------------------------------------------------------

#[test]
fn resignation_by_a_current_member_is_accepted() {
    let cold = Signer::new(0x34);
    let (mut ledger, utxo) = ledger();
    elect(&mut ledger, &cold);
    assert_accepted(
        ledger,
        &utxo,
        tx_with(0x04, 0, vec![resign(&cold)], &[&cold]),
    );
}

/// `isPotentialFutureMember`: a cold credential named by a live
/// `UpdateCommittee` may resign, exactly as it may authorise a hot key.
#[test]
fn resignation_by_a_potential_future_member_is_accepted() {
    let cold = Signer::new(0x35);
    let (mut ledger, utxo) = ledger();
    propose_member(&mut ledger, &cold);
    assert_accepted(
        ledger,
        &utxo,
        tx_with(0x05, 0, vec![resign(&cold)], &[&cold]),
    );
}

#[test]
fn authorisation_then_resignation_in_one_tx_is_accepted() {
    let cold = Signer::new(0x36);
    let hot = Signer::new(0x37);
    let (mut ledger, utxo) = ledger();
    elect(&mut ledger, &cold);
    let tx = tx_with(
        0x06,
        0,
        vec![auth(&cold, &hot), resign(&cold)],
        &[&cold, &hot],
    );
    assert_accepted(ledger, &utxo, tx);
}

// ---------------------------------------------------------------------------
// The certificates of one transaction see each other (Certs.hs L221-225)
// ---------------------------------------------------------------------------

#[test]
fn a_second_resignation_in_the_same_tx_is_rejected() {
    let cold = Signer::new(0x38);
    let (mut ledger, utxo) = ledger();
    elect(&mut ledger, &cold);
    let tx = tx_with(0x07, 0, vec![resign(&cold), resign(&cold)], &[&cold]);
    assert_rejected(
        ledger,
        &utxo,
        tx,
        &[is_resigned],
        "ConwayCommitteeHasPreviouslyResigned",
    );
}

#[test]
fn authorisation_after_a_resignation_in_the_same_tx_is_rejected() {
    let cold = Signer::new(0x39);
    let hot = Signer::new(0x3A);
    let (mut ledger, utxo) = ledger();
    elect(&mut ledger, &cold);
    let tx = tx_with(
        0x08,
        0,
        vec![resign(&cold), auth(&cold, &hot)],
        &[&cold, &hot],
    );
    assert_rejected(
        ledger,
        &utxo,
        tx,
        &[is_resigned],
        "ConwayCommitteeHasPreviouslyResigned",
    );
}

/// A failing certificate still writes its state (`failOnJust` and `?!` do not
/// abort the rule): `[Resign, Auth, Resign]` on a member that had resigned
/// reports the first two and NOT the third, because the `Auth` overwrote the
/// `CommitteeMemberResigned` entry.
#[test]
fn a_failed_authorisation_still_overwrites_the_resigned_entry() {
    let cold = Signer::new(0x3B);
    let hot = Signer::new(0x3C);
    let (mut ledger, utxo) = ledger();
    elect(&mut ledger, &cold);
    mark_resigned(&mut ledger, &cold);
    let tx = tx_with(
        0x09,
        0,
        vec![resign(&cold), auth(&cold, &hot), resign(&cold)],
        &[&cold, &hot],
    );
    let errors = mempool_errors(&ledger, &utxo, &tx);
    let n = errors.iter().filter(|e| is_resigned(e)).count();
    assert_eq!(
        n, 2,
        "the third certificate sees an Auth-written entry, not a resigned one; got {errors:?}"
    );
}

// ---------------------------------------------------------------------------
// Two transactions of one block: LEDGERS applies them in sequence
// ---------------------------------------------------------------------------

/// tx 2 resigns a member tx 1 of the same block already resigned. The block
/// registry that the validator reads must have been refreshed after tx 1.
#[test]
fn a_resignation_after_a_resignation_in_an_earlier_tx_of_the_block_is_rejected() {
    let cold = Signer::new(0x3D);
    let (mut ledger, _) = ledger();
    elect(&mut ledger, &cold);
    let tx1 = tx_with(0x0A, 0, vec![resign(&cold)], &[&cold]);
    let tx2 = tx_with(0x0B, 1, vec![resign(&cold)], &[&cold]);
    let err = apply(&mut ledger, vec![tx1, tx2]).expect_err("tx 2 must be refused");
    assert!(
        err.contains("ConwayCommitteeHasPreviouslyResigned"),
        "{err}"
    );
}

/// The control: tx 2 resigns a DIFFERENT member, so the block is accepted.
#[test]
fn resignations_by_different_members_in_one_block_are_accepted() {
    let a = Signer::new(0x3E);
    let b = Signer::new(0x3F);
    let (mut ledger, _) = ledger();
    elect(&mut ledger, &a);
    elect(&mut ledger, &b);
    let tx1 = tx_with(0x0C, 0, vec![resign(&a)], &[&a]);
    let tx2 = tx_with(0x0D, 1, vec![resign(&b)], &[&b]);
    let result = apply(&mut ledger, vec![tx1, tx2]);
    assert!(result.is_ok(), "{result:?}");
}

// ---------------------------------------------------------------------------
// Controls on the real apply path: what Haskell accepts, or rejects for another
// reason, stays that way.
// ---------------------------------------------------------------------------

/// An expired member is still a member: `isCurrentMember` is
/// `Map.member coldCred . committeeMembers` and ignores the term (GovCert.hs
/// L197-198), so a resignation after the term ended is accepted.
#[test]
fn resignation_by_a_member_whose_term_has_expired_is_accepted() {
    let cold = Signer::new(0x41);
    let (mut ledger, utxo) = ledger();
    Arc::make_mut(&mut ledger.gov.governance)
        .committee_expiration
        .insert(cold.key(), EpochNo(0));
    ledger.epoch = EpochNo(5);
    assert_accepted(
        ledger,
        &utxo,
        tx_with(0x14, 0, vec![resign(&cold)], &[&cold]),
    );
}

/// After an enacted `NoConfidence` the committee is empty: a resignation is
/// `ConwayCommitteeIsUnknown` unless a pending `UpdateCommittee` names the
/// member.
#[test]
fn resignation_after_no_confidence_is_unknown_unless_a_proposal_names_the_member() {
    let cold = Signer::new(0x42);
    let (mut ledger, utxo) = ledger();
    {
        let gov = Arc::make_mut(&mut ledger.gov.governance);
        gov.committee_expiration.clear();
        gov.committee_hot_keys.clear();
        gov.committee_resigned.clear();
        gov.no_confidence = true;
    }
    assert_rejected(
        ledger.clone(),
        &utxo,
        tx_with(0x15, 0, vec![resign(&cold)], &[&cold]),
        &[is_unknown],
        "not a current CC member",
    );
    propose_member(&mut ledger, &cold);
    assert_accepted(
        ledger,
        &utxo,
        tx_with(0x16, 0, vec![resign(&cold)], &[&cold]),
    );
}

/// A potential member resigns; an epoch boundary passes without the
/// `UpdateCommittee` being enacted. `updateCommitteeState` (Epoch.hs L423-425,
/// `Map.intersection creds members`) drops the resignation of a credential that
/// is not on the enacted committee, so the member, still named by the pending
/// proposal, may resign again.
#[test]
fn a_potential_members_resignation_is_pruned_at_a_boundary_without_enactment() {
    let cold = Signer::new(0x43);
    let (mut ledger, _) = ledger();
    // epoch = slot / epoch_length: no Byron prefix.
    ledger.shelley_transition_epoch = 0;
    ledger.byron_epoch_length = 0;
    propose_member(&mut ledger, &cold);
    let tx1 = tx_with(0x17, 0, vec![resign(&cold)], &[&cold]);
    ledger
        .apply_block(&block_at(vec![tx1], 1, 1), BlockValidationMode::ValidateAll)
        .expect("first resignation");
    assert!(ledger
        .gov
        .governance
        .committee_resigned
        .contains_key(&cold.key()));
    // An empty block in the next epoch (epoch_length is 100).
    ledger
        .apply_block(&block_at(vec![], 2, 150), BlockValidationMode::ValidateAll)
        .expect("boundary block");
    assert!(
        ledger.epoch.0 >= 1,
        "boundary must have crossed: epoch {}",
        ledger.epoch.0
    );
    assert!(
        !ledger
            .gov
            .governance
            .committee_resigned
            .contains_key(&cold.key()),
        "the resignation of a non-member is pruned at the boundary"
    );
    let tx2 = tx_with(0x18, 1, vec![resign(&cold)], &[&cold]);
    let result = ledger.apply_block(
        &block_at(vec![tx2], 3, 151),
        BlockValidationMode::ValidateAll,
    );
    assert!(
        result.is_ok(),
        "second resignation must be accepted: {result:?}"
    );
}

// ---------------------------------------------------------------------------
// An `is_valid = false` transaction skips CERTS (`Ledger.hs`: the CERTS and GOV
// sub-rules run only `when (tx ^. isValidTxL == IsValid True)`)
// ---------------------------------------------------------------------------

const PLUTUS_FEE: u64 = 2_000_000;
const SCRIPT_VALUE: u64 = 50_000_000;
const COLLATERAL_VALUE: u64 = 10_000_000;

/// A PlutusV3 script: `\_ -> ()` succeeds, `error` fails.
fn v3_script(fails: bool) -> Vec<u8> {
    use dugite_uplc::term::{Constant, Term};
    use std::rc::Rc;
    let term = if fails {
        Term::Error
    } else {
        Term::Lam(Rc::new(Term::Const(Constant::Unit)))
    };
    dugite_uplc::Program {
        version: dugite_uplc::Program::version_triple(1, 1, 0),
        term,
    }
    .to_cbor()
    .expect("encode script")
}

fn shelley_out(payment: Credential, lovelace: u64) -> TransactionOutput {
    use dugite_primitives::address::{Address, EnterpriseAddress};
    use dugite_primitives::network::NetworkId;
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

fn script_input() -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([0xB1; 32]),
        index: 0,
    }
}

fn collateral_input() -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([0xB2; 32]),
        index: 0,
    }
}

/// A well-formed Plutus transaction carrying `certs`: it spends a PlutusV3
/// script-locked input (the script, its Spend redeemer and a `script_data_hash`
/// in the witness set), posts a key-locked collateral input worth more than
/// 150% of the fee, and balances: script input = output + fee. `fails` selects
/// an always-failing script; `is_valid` is the producer's tag. Returns the
/// ledger (Conway, protocol 10, with PlutusV3 cost model) holding both inputs,
/// the mempool's UTxO, and the transaction.
fn plutus_tx(
    tag: u8,
    is_valid: bool,
    fails: bool,
    certs: Vec<Certificate>,
    signers: &[&Signer],
) -> (LedgerState, UtxoSet, Transaction) {
    use dugite_primitives::hash::blake2b_224_tagged;
    use dugite_primitives::transaction::{CostModels, ExUnits, PlutusData, Redeemer, RedeemerTag};

    let payer = Signer::new(0x77);
    let script = v3_script(fails);
    let script_hash = blake2b_224_tagged(3, &script);

    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 10;
    params.cost_models = CostModels {
        plutus_v3: Some(vec![100; 251]),
        ..Default::default()
    };

    let mut locked = shelley_out(Credential::Script(script_hash), SCRIPT_VALUE);
    locked.datum = OutputDatum::InlineDatum {
        data: PlutusData::Integer(0.into()),
        raw_cbor: None,
    };
    let utxos = [
        (script_input(), locked),
        (
            collateral_input(),
            shelley_out(payer.cred(), COLLATERAL_VALUE),
        ),
    ];

    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params.clone();
    ledger.epoch_length = 100;
    let mut utxo_set = UtxoSet::new();
    for (i, o) in &utxos {
        ledger.utxo.utxo_set.insert(i.clone(), o.clone());
        utxo_set.insert(i.clone(), o.clone());
    }

    let redeemers = vec![Redeemer {
        tag: RedeemerTag::Spend,
        index: 0,
        data: PlutusData::Integer(0.into()),
        ex_units: ExUnits {
            mem: 1_000_000,
            steps: 500_000_000,
        },
    }];
    let script_data_hash = dugite_serialization::compute_script_data_hash(
        &redeemers,
        &[],
        &params.cost_models,
        false,
        false,
        true,
        None,
        None,
        true,
    );

    let hash = Hash32::from_bytes([tag; 32]);
    let tx = Transaction {
        era: Era::Conway,
        hash,
        body: TransactionBody {
            inputs: vec![script_input()],
            outputs: vec![shelley_out(payer.cred(), SCRIPT_VALUE - PLUTUS_FEE)],
            fee: Lovelace(PLUTUS_FEE),
            certificates: certs,
            collateral: vec![collateral_input()],
            script_data_hash: Some(script_data_hash),
            ..Default::default()
        },
        witness_set: TransactionWitnessSet {
            // The payer owns the collateral; every certificate signer signs too.
            vkey_witnesses: std::iter::once(&payer)
                .chain(signers.iter().copied())
                .map(|s| s.witness(&hash))
                .collect(),
            native_scripts: Vec::new(),
            bootstrap_witnesses: Vec::new(),
            plutus_v1_scripts: Vec::new(),
            plutus_v2_scripts: Vec::new(),
            plutus_v3_scripts: vec![script],
            plutus_v4_scripts: Vec::new(),
            plutus_data: Vec::new(),
            redeemers,
            raw_redeemers_cbor: None,
            raw_plutus_data_cbor: None,
            original_script_data_hash: None,
        },
        is_valid,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };
    (ledger, utxo_set, tx)
}

/// A transaction the producer marks `is_valid = false` skips CERTS and GOV in
/// Haskell's LEDGER rule, so an unknown-member resignation in it is not a
/// failure: the block is accepted, the collateral is consumed and the
/// certificate has no effect.
///
/// The transaction is a GENUINE `is_valid = false` transaction: balanced, with
/// a PlutusV3 script that really fails, its redeemer and witnessed collateral.
/// Haskell's UTXO rules (value conservation, collateral) and the Phase-2 tag
/// check all pass for it, so the only thing under test is the CERTS skip.
#[test]
fn an_invalid_tx_carrying_an_unknown_member_resignation_is_accepted() {
    let cold = Signer::new(0x44);
    let (mut ledger, _, tx) = plutus_tx(0x19, false, true, vec![resign(&cold)], &[&cold]);
    let result = ledger.apply_block(&block_of(vec![tx]), BlockValidationMode::ValidateAll);
    assert!(result.is_ok(), "{result:?}");
    assert!(
        !ledger
            .gov
            .governance
            .committee_resigned
            .contains_key(&cold.key()),
        "an invalid tx must not apply its certificates"
    );
    // The collateral is consumed and the script input is not: the block
    // applied the transaction as `is_valid = false`.
    assert!(
        !ledger.utxo.utxo_set.contains(&collateral_input()),
        "the collateral is consumed"
    );
    assert!(
        ledger.utxo.utxo_set.contains(&script_input()),
        "the script input is not spent"
    );
}

/// Controls for the test above. The same fixture tagged `is_valid = true` with
/// a script that succeeds and NO certificate is accepted (the fixture is a
/// valid transaction); add the unknown-member resignation and it is REJECTED,
/// by the mempool and by `apply_block(ValidateAll)`. So the acceptance above is
/// the `is_valid = false` tag's doing.
#[test]
fn a_valid_tx_carrying_an_unknown_member_resignation_is_rejected() {
    let cold = Signer::new(0x44);

    let (ledger, utxo, tx) = plutus_tx(0x1A, true, false, vec![], &[]);
    assert_accepted(ledger, &utxo, tx);

    let (ledger, utxo, tx) = plutus_tx(0x1B, true, false, vec![resign(&cold)], &[&cold]);
    assert_rejected(ledger, &utxo, tx, &[is_unknown], "not a current CC member");
}
