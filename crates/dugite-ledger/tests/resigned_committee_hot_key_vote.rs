//! A resigned committee member's hot key is not an authorised voter.
//!
//! cardano-ledger 95b369053fd32422695a81fb7d5289d6dd35eee2 (the revision
//! cardano-node 11.2.1 - 11.2.3 pin through `cardano-ledger-conway 1.24.0.1`):
//!
//! * `eras/conway/impl/src/Cardano/Ledger/Conway/Rules/Gov.hs` L474:
//!   `knownCommitteeMembers = authorizedHotCommitteeCredentials committeeState`;
//!   L594: `CommitteeVoter hotCred -> CommitteeVoter <$> internSet hotCred
//!   knownCommitteeMembers`; L604: `failOnNonEmpty unknownVoters
//!   (injectFailure . VotersDoNotExist)`.
//! * `libs/cardano-ledger-core/src/Cardano/Ledger/State/CertState.hs`
//!   L344-349: `authorizedHotCommitteeCredentials` folds `csCommitteeCreds` and
//!   keeps a hot credential only for `CommitteeHotCredential`;
//!   `CommitteeMemberResigned {} -> acc`.
//! * `.../Rules/GovCert.hs` L273-276: `ResignCommitteeColdKey` overwrites the
//!   cold credential's entry with `CommitteeMemberResigned`, so the hot
//!   credential is gone; L190-208 (`checkAndOverwriteCommitteeMemberState`)
//!   rejects a later `AuthCommitteeHotKey` for that cold credential with
//!   `ConwayCommitteeHasPreviouslyResigned`, so resignation is final.
//! * `.../Governance.hs` L585-595: `authorizedElectedHotCommitteeCredentials`
//!   is built on `authorizedHotCommitteeCredentials`, so the PV >= 11
//!   `UnelectedCommitteeVoters` set skips resigned members too.
//! * `.../Rules/Ratify.hs` L158: `committeeAcceptedRatio` treats
//!   `CommitteeMemberResigned` as abstain, so a resigned member's vote does not
//!   count in ratification either.
//!
//! dugite's block-apply resignation handler records the cold credential in
//! `committee_resigned` but leaves its hot credential in `committee_hot_keys`;
//! the GOV voter check read `committee_hot_keys` alone.
//!
//! Every case is driven through `apply_block(ValidateAll)` and, where it
//! matters, through the mempool validator.

use std::sync::{Arc, Mutex, OnceLock};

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
    Anchor, Certificate, GovAction, GovActionId, OutputDatum, ProposalProcedure, Transaction,
    TransactionBody, TransactionInput, TransactionOutput, TransactionWitnessSet, VKeyWitness, Vote,
    Voter, VotingProcedure,
};
use dugite_primitives::value::{Lovelace, Value};

#[path = "common/byron_fixture.rs"]
mod byron_fixture;

const FEE: u64 = 200_000;
const INPUT_AMOUNT: u64 = 10_000_000;
const SEEDS: u8 = 6;

// ---------------------------------------------------------------------------
// WARN capture: the accept checks require that block apply logged no Phase-1
// warning for the transaction.
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
    type Writer = Sink;
    fn make_writer(&'a self) -> Sink {
        self.clone()
    }
}

fn captured() -> &'static Arc<Mutex<Vec<u8>>> {
    static BUF: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    BUF.get_or_init(|| {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sub = tracing_subscriber::fmt()
            .with_writer(Sink(buf.clone()))
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        let _ = tracing::subscriber::set_global_default(sub);
        buf
    })
}

fn log_lines_for(tx_hash: &Hash32) -> Vec<String> {
    let text = String::from_utf8_lossy(&captured().lock().unwrap()).into_owned();
    let needle = tx_hash.to_hex();
    text.lines()
        .filter(|l| l.contains(&needle))
        .map(str::to_owned)
        .collect()
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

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

fn proposal_id() -> GovActionId {
    GovActionId {
        transaction_id: Hash32::from_bytes([0xCD; 32]),
        action_index: 0,
    }
}

/// A Conway ledger at protocol `pv`, with `SEEDS` spendable inputs, a live
/// `InfoAction` to vote on, and each `(cold, expiry)` on the enacted committee.
/// Also returns the same UTxO for the mempool path.
fn ledger_at(pv: u64, members: &[&Signer]) -> (LedgerState, UtxoSet) {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = pv;
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.epoch_length = 100;
    let mut utxo_set = UtxoSet::new();
    for n in 0..SEEDS {
        ledger
            .utxo
            .utxo_set
            .insert(seed_input(n), byron_out(INPUT_AMOUNT));
        utxo_set.insert(seed_input(n), byron_out(INPUT_AMOUNT));
    }
    let gov = Arc::make_mut(&mut ledger.gov.governance);
    for cold in members {
        gov.committee_expiration.insert(cold.key(), EpochNo(500));
    }
    gov.proposals.insert(
        proposal_id(),
        ProposalState {
            procedure: ProposalProcedure {
                deposit: Lovelace(0),
                return_addr: vec![0xe0; 29],
                gov_action: GovAction::InfoAction,
                anchor: Anchor {
                    url: String::new(),
                    data_hash: Hash32::ZERO,
                },
            },
            proposed_epoch: EpochNo(0),
            expires_epoch: EpochNo(100),
            yes_votes: 0,
            no_votes: 0,
            abstain_votes: 0,
            submission_index: 0,
        },
    );
    (ledger, utxo_set)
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

/// A transaction spending seed input `n`, carrying `certs`, optionally a CC
/// vote by `voter`, witnessed by every signer.
fn tx_with(
    tag: u8,
    n: u8,
    certs: Vec<Certificate>,
    voter: Option<&Signer>,
    signers: &[&Signer],
) -> Transaction {
    // The WARN capture is process-global and tests run in parallel, so every
    // transaction hash must be unique across the whole test binary.
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let mut hash_bytes = [tag; 32];
    hash_bytes[..4].copy_from_slice(
        &NEXT
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .to_be_bytes(),
    );
    let hash = Hash32::from_bytes(hash_bytes);
    let mut body = TransactionBody {
        inputs: vec![seed_input(n)],
        outputs: vec![byron_out(INPUT_AMOUNT - FEE)],
        fee: Lovelace(FEE),
        certificates: certs,
        ..Default::default()
    };
    if let Some(hot) = voter {
        body.voting_procedures = std::iter::once((
            Voter::ConstitutionalCommittee(hot.cred()),
            std::iter::once((
                proposal_id(),
                VotingProcedure {
                    vote: Vote::Yes,
                    anchor: None,
                },
            ))
            .collect(),
        ))
        .collect();
    }
    Transaction {
        era: Era::Conway,
        hash,
        body,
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

fn vote_tx(tag: u8, n: u8, hot: &Signer) -> Transaction {
    tx_with(tag, n, vec![], Some(hot), &[hot])
}

fn block_at(txs: Vec<Transaction>, block_no: u64) -> Block {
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
            slot: SlotNo(block_no),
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

/// `apply_block(ValidateAll)` outcome: the result and every WARN naming one of
/// the block's transactions.
fn apply(
    ledger: &mut LedgerState,
    block_no: u64,
    txs: Vec<Transaction>,
) -> (Result<(), String>, Vec<String>) {
    let _ = captured();
    let hashes: Vec<Hash32> = txs.iter().map(|t| t.hash).collect();
    let result = ledger
        .apply_block(&block_at(txs, block_no), BlockValidationMode::ValidateAll)
        .map_err(|e| e.to_string());
    let warns = hashes.iter().flat_map(log_lines_for).collect();
    (result, warns)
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

fn is_voters_missing(e: &ValidationError) -> bool {
    matches!(e, ValidationError::VotersDoNotExist { .. })
}

fn is_unelected(e: &ValidationError) -> bool {
    matches!(e, ValidationError::UnelectedCommitteeVoters { .. })
}

fn is_previously_resigned(e: &ValidationError) -> bool {
    matches!(e, ValidationError::CommitteeHasPreviouslyResigned { .. })
}

/// Every Phase-1 failure on a confirmed block rejects the whole block
/// (`reject_or_tolerate_confirmed_tx_errors`), so the outcome must be an `Err`
/// that names the predicate.
fn assert_apply_rejects(outcome: &(Result<(), String>, Vec<String>), name: &str) {
    let (result, warns) = outcome;
    assert!(
        result.as_ref().is_err_and(|e| e.contains(name)),
        "apply_block(ValidateAll) must refuse the block with {name}; result {result:?}, warnings {warns:?}"
    );
}

fn assert_apply_accepts(outcome: &(Result<(), String>, Vec<String>)) {
    let (result, warns) = outcome;
    assert!(
        result.is_ok() && warns.is_empty(),
        "apply_block(ValidateAll) must accept it with no Phase-1 warning; result {result:?}, warnings {warns:?}"
    );
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Control: BEFORE the resignation the authorised hot key votes, on both
/// paths. Without this the rejection below could be a fixture fault.
#[test]
fn control_vote_by_an_authorised_hot_key_is_accepted() {
    for pv in [10, 11] {
        let cold = Signer::new(0x51);
        let hot = Signer::new(0x52);
        let (mut ledger, utxo) = ledger_at(pv, &[&cold]);
        let t1 = tx_with(0x31, 0, vec![auth(&cold, &hot)], None, &[&cold, &hot]);
        assert_apply_accepts(&apply(&mut ledger, 1, vec![t1]));

        let vote = vote_tx(0x32, 1, &hot);
        let errors = mempool_errors(&ledger, &utxo, &vote);
        assert!(errors.is_empty(), "pv {pv}: mempool raised {errors:?}");
        assert_apply_accepts(&apply(&mut ledger, 2, vec![vote]));
    }
}

/// The reported bug: authorise (block 1), resign (block 2), vote with the old
/// hot key (block 3). Haskell: `VotersDoNotExist`.
#[test]
fn vote_by_the_hot_key_of_a_resigned_member_is_rejected_on_apply_block() {
    let cold = Signer::new(0x51);
    let hot = Signer::new(0x52);
    let (mut ledger, _) = ledger_at(10, &[&cold]);
    assert_apply_accepts(&apply(
        &mut ledger,
        1,
        vec![tx_with(
            0x31,
            0,
            vec![auth(&cold, &hot)],
            None,
            &[&cold, &hot],
        )],
    ));
    assert_apply_accepts(&apply(
        &mut ledger,
        2,
        vec![tx_with(0x33, 1, vec![resign(&cold)], None, &[&cold])],
    ));
    let outcome = apply(&mut ledger, 3, vec![vote_tx(0x34, 2, &hot)]);
    assert_apply_rejects(&outcome, "VotersDoNotExist");
}

/// The same vote through the mempool validator, and the pre-resignation
/// control on the same ledger.
#[test]
fn mempool_refuses_the_vote_of_a_resigned_members_hot_key() {
    for pv in [10, 11] {
        let cold = Signer::new(0x51);
        let hot = Signer::new(0x52);
        let (mut ledger, utxo) = ledger_at(pv, &[&cold]);
        assert_apply_accepts(&apply(
            &mut ledger,
            1,
            vec![tx_with(
                0x31,
                0,
                vec![auth(&cold, &hot)],
                None,
                &[&cold, &hot],
            )],
        ));
        let vote = vote_tx(0x35, 2, &hot);
        assert!(
            mempool_errors(&ledger, &utxo, &vote).is_empty(),
            "pv {pv}: control vote before resignation must be admitted"
        );
        assert_apply_accepts(&apply(
            &mut ledger,
            2,
            vec![tx_with(0x33, 1, vec![resign(&cold)], None, &[&cold])],
        ));
        let errors = mempool_errors(&ledger, &utxo, &vote);
        assert!(
            errors.iter().any(is_voters_missing),
            "pv {pv}: Haskell raises VotersDoNotExist; mempool got {errors:?}"
        );
        // PV >= 11: `authorizedElectedHotCommitteeCredentials` is built on the
        // same function, so the vote is also an unelected committee vote.
        assert_eq!(
            errors.iter().any(is_unelected),
            pv >= 11,
            "pv {pv}: UnelectedCommitteeVoters is a PV >= 11 predicate; got {errors:?}"
        );
    }
}

/// Resignation and vote in two transactions of ONE block: the block-apply
/// registry snapshot must be refreshed after the resigning transaction.
#[test]
fn vote_after_a_resignation_earlier_in_the_same_block_is_rejected() {
    let cold = Signer::new(0x51);
    let hot = Signer::new(0x52);
    let (mut ledger, _) = ledger_at(10, &[&cold]);
    assert_apply_accepts(&apply(
        &mut ledger,
        1,
        vec![tx_with(
            0x31,
            0,
            vec![auth(&cold, &hot)],
            None,
            &[&cold, &hot],
        )],
    ));
    let outcome = apply(
        &mut ledger,
        2,
        vec![
            tx_with(0x33, 1, vec![resign(&cold)], None, &[&cold]),
            vote_tx(0x36, 2, &hot),
        ],
    );
    assert_apply_rejects(&outcome, "VotersDoNotExist");
}

/// Resignation is final (`ConwayCommitteeHasPreviouslyResigned`), so a
/// re-authorisation, even to a fresh hot key, cannot restore a vote. The
/// certificate is refused and the new hot key is still not a voter.
#[test]
fn reauthorising_a_resigned_member_is_refused_and_restores_no_vote() {
    let cold = Signer::new(0x51);
    let hot = Signer::new(0x52);
    let hot2 = Signer::new(0x53);
    let (mut ledger, utxo) = ledger_at(10, &[&cold]);
    assert_apply_accepts(&apply(
        &mut ledger,
        1,
        vec![tx_with(
            0x31,
            0,
            vec![auth(&cold, &hot)],
            None,
            &[&cold, &hot],
        )],
    ));
    assert_apply_accepts(&apply(
        &mut ledger,
        2,
        vec![tx_with(0x33, 1, vec![resign(&cold)], None, &[&cold])],
    ));

    let reauth = tx_with(0x37, 2, vec![auth(&cold, &hot2)], None, &[&cold, &hot2]);
    let errors = mempool_errors(&ledger, &utxo, &reauth);
    assert!(
        errors.iter().any(is_previously_resigned),
        "Haskell raises ConwayCommitteeHasPreviouslyResigned; mempool got {errors:?}"
    );
    assert_apply_rejects(
        &apply(&mut ledger, 3, vec![reauth]),
        "CommitteeHasPreviouslyResigned",
    );

    // Neither hot key may vote.
    for (tag, n, who) in [(0x38, 3, &hot), (0x39, 4, &hot2)] {
        let vote = vote_tx(tag, n, who);
        let errors = mempool_errors(&ledger, &utxo, &vote);
        assert!(
            errors.iter().any(is_voters_missing),
            "VotersDoNotExist expected for tag {tag:#x}; mempool got {errors:?}"
        );
    }
}

/// A resignation removes only the resigning member's hot key: another member's
/// hot key keeps voting. Guards against over-rejecting.
#[test]
fn a_resignation_does_not_unseat_another_members_hot_key() {
    let cold_a = Signer::new(0x51);
    let hot_a = Signer::new(0x52);
    let cold_b = Signer::new(0x54);
    let hot_b = Signer::new(0x55);
    let (mut ledger, utxo) = ledger_at(10, &[&cold_a, &cold_b]);
    assert_apply_accepts(&apply(
        &mut ledger,
        1,
        vec![tx_with(
            0x31,
            0,
            vec![auth(&cold_a, &hot_a), auth(&cold_b, &hot_b)],
            None,
            &[&cold_a, &hot_a, &cold_b, &hot_b],
        )],
    ));
    assert_apply_accepts(&apply(
        &mut ledger,
        2,
        vec![tx_with(0x33, 1, vec![resign(&cold_a)], None, &[&cold_a])],
    ));
    let vote = vote_tx(0x3a, 2, &hot_b);
    let errors = mempool_errors(&ledger, &utxo, &vote);
    assert!(
        errors.is_empty(),
        "member B has not resigned; mempool raised {errors:?}"
    );
    assert_apply_accepts(&apply(&mut ledger, 3, vec![vote]));
}
