//! A Plutus script supplied ONLY by a reference script (a reference input's, or a
//! spent input's, `script_ref`) must still require a redeemer.
//!
//! cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5:
//!
//! * `Babbage/UTxO.hs:143-147` — `scriptsProvided` is
//!   `getReferenceScripts utxo (referenceInputs ∪ inputs) ∪ scriptTxWits`.
//! * `Alonzo/Rules/Utxow.hs:239-262` — `hasExactSetOfRedeemers` takes every
//!   `(purpose, hash)` of `scriptsNeeded` whose hash is in `scriptsProvided` as a
//!   NON-native script, and fails with `MissingRedeemers` for any without a redeemer.
//! * `Babbage/Rules/Utxow.hs:361` — that runs unconditionally in
//!   `babbageUtxowTransition`; Conway reuses it.
//! * `Alonzo/Rules/Utxo.hs` / `Babbage/Rules/Utxo.hs` `feesOK` —
//!   `unless (null redeemers)` guards the collateral checks, so a transaction with no
//!   redeemers is told it is missing them and nothing about collateral.
//!
//! dugite gated the whole redeemer/collateral/Phase-2 block on the transaction
//! carrying a Plutus script in its WITNESS SET (or a redeemer), so a script-locked
//! UTxO whose script lives in a reference script could be spent with no witness, no
//! redeemer and no collateral (#1288).
//!
//! The matrix covers every script purpose, both ways of providing the script, and
//! Babbage (PlutusV2) as well as Conway (PlutusV2 and V3). A second half of the file
//! drives the same transactions through `apply_block(ValidateAll)` and the mempool
//! admission entry point.

#[path = "../src/test_log.rs"]
mod test_log;

use dugite_ledger::plutus::SlotConfig;
use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::validation::{
    validate_transaction, validate_transaction_with_context, ValidationError,
};
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224_tagged, Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    Anchor, Certificate, CostModels, DRep, ExUnits, GovAction, GovActionId, OutputDatum,
    PlutusData, ProposalProcedure, ProtocolParamUpdate, Redeemer, RedeemerTag, ScriptRef,
    Transaction, TransactionBody, TransactionInput, TransactionOutput, TransactionWitnessSet,
    VKeyWitness, Vote, Voter, VotingProcedure,
};
use dugite_primitives::value::{AssetName, Lovelace, Value};
use dugite_uplc::term::{Constant, Term};
use dugite_uplc::Program;
use std::collections::BTreeMap;
use std::rc::Rc;

// ---------------------------------------------------------------------------
// Fixture vocabulary
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Purpose {
    Spend,
    Mint,
    Reward,
    Cert,
    Vote,
    Propose,
}

impl Purpose {
    fn tag(self) -> &'static str {
        match self {
            Purpose::Spend => "Spend",
            Purpose::Mint => "Mint",
            Purpose::Reward => "Reward",
            Purpose::Cert => "Cert",
            Purpose::Vote => "Vote",
            Purpose::Propose => "Propose",
        }
    }
    fn redeemer_tag(self) -> RedeemerTag {
        match self {
            Purpose::Spend => RedeemerTag::Spend,
            Purpose::Mint => RedeemerTag::Mint,
            Purpose::Reward => RedeemerTag::Reward,
            Purpose::Cert => RedeemerTag::Cert,
            Purpose::Vote => RedeemerTag::Vote,
            Purpose::Propose => RedeemerTag::Propose,
        }
    }
}

/// How the Plutus script reaches the transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Provision {
    /// The `script_ref` of a (non-spent) reference input.
    RefInput,
    /// The `script_ref` of a SPENT input.
    SpentInput,
    /// Control: in the witness set.
    Witness,
}

#[derive(Clone, Copy, Debug)]
struct Row {
    era: Era,
    pv: u64,
    /// 2 or 3: the Plutus language of the script.
    lang: u8,
}

const BABBAGE_V2: Row = Row {
    era: Era::Babbage,
    pv: 8,
    lang: 2,
};
const CONWAY_V2: Row = Row {
    era: Era::Conway,
    pv: 9,
    lang: 2,
};
const CONWAY9_V3: Row = Row {
    era: Era::Conway,
    pv: 9,
    lang: 3,
};
const CONWAY10_V3: Row = Row {
    era: Era::Conway,
    pv: 10,
    lang: 3,
};

/// Every (row, purpose) the era can express.
fn matrix() -> Vec<(Row, Purpose)> {
    let mut m = Vec::new();
    for row in [BABBAGE_V2, CONWAY_V2] {
        for p in [
            Purpose::Spend,
            Purpose::Mint,
            Purpose::Reward,
            Purpose::Cert,
        ] {
            m.push((row, p));
        }
    }
    for row in [CONWAY9_V3, CONWAY10_V3] {
        for p in [
            Purpose::Spend,
            Purpose::Mint,
            Purpose::Reward,
            Purpose::Cert,
            Purpose::Vote,
            Purpose::Propose,
        ] {
            m.push((row, p));
        }
    }
    m
}

const FEE: u64 = 2_000_000;
const FUND_VALUE: u64 = 100_000_000;
const SCRIPT_VALUE: u64 = 50_000_000;
const COLLATERAL_VALUE: u64 = 10_000_000;
const PROPOSAL_DEPOSIT: u64 = 1_000_000;
const KEY_SEED: [u8; 32] = [7u8; 32];
const TX_HASH: [u8; 32] = [0xC0; 32];

fn txin(tag: u8) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([tag; 32]),
        index: 0,
    }
}

fn script_bytes(lang: u8, purpose: Purpose, fails: bool) -> Vec<u8> {
    let (version, term) = if fails {
        let v = if lang == 3 { (1, 1, 0) } else { (1, 0, 0) };
        (v, Term::Error)
    } else if lang == 3 {
        ((1, 1, 0), Term::Lam(Rc::new(Term::Const(Constant::Unit))))
    } else {
        // V2: a spending validator takes (datum, redeemer, context); every other
        // purpose takes (redeemer, context).
        let unit = Term::Const(Constant::Unit);
        let two = Term::Lam(Rc::new(Term::Lam(Rc::new(unit))));
        let body = if purpose == Purpose::Spend {
            Term::Lam(Rc::new(two))
        } else {
            two
        };
        ((1, 0, 0), body)
    };
    Program {
        version: Program::version_triple(version.0, version.1, version.2),
        term,
    }
    .to_cbor()
    .expect("encode script")
}

fn script_ref(lang: u8, bytes: &[u8]) -> ScriptRef {
    match lang {
        2 => ScriptRef::PlutusV2(bytes.to_vec()),
        _ => ScriptRef::PlutusV3(bytes.to_vec()),
    }
}

fn params(row: Row) -> ProtocolParameters {
    let mut p = ProtocolParameters::mainnet_defaults();
    p.protocol_version_major = row.pv;
    p.gov_action_deposit = Lovelace(PROPOSAL_DEPOSIT);
    p.cost_models = CostModels {
        plutus_v2: Some(vec![100; 175]),
        plutus_v3: Some(vec![100; 251]),
        ..Default::default()
    };
    p
}

fn key_hash() -> Hash28 {
    dugite_crypto::keys::PaymentSigningKey::from_bytes(&KEY_SEED)
        .unwrap()
        .verification_key()
        .hash()
}

fn vkey_witness() -> VKeyWitness {
    let sk = dugite_crypto::keys::PaymentSigningKey::from_bytes(&KEY_SEED).unwrap();
    VKeyWitness {
        vkey: sk.verification_key().to_bytes().to_vec(),
        signature: sk.sign(&TX_HASH),
    }
}

fn vkey_out(value: Value, script_ref: Option<ScriptRef>) -> TransactionOutput {
    TransactionOutput {
        address: Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Mainnet,
            payment: Credential::VerificationKey(key_hash()),
        }),
        value,
        datum: OutputDatum::None,
        script_ref,
        is_legacy: false,
        raw_cbor: None,
    }
}

/// A key-locked output at a DIFFERENT key (the attacker's / a bystander's): Plutus
/// cannot observe a Byron address, so every output a script can see is Shelley.
fn other_out(coin: u64, script_ref: Option<ScriptRef>) -> TransactionOutput {
    TransactionOutput {
        address: Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Mainnet,
            payment: Credential::VerificationKey(Hash28::from_bytes([0xBB; 28])),
        }),
        value: Value::lovelace(coin),
        datum: OutputDatum::None,
        script_ref,
        is_legacy: false,
        raw_cbor: None,
    }
}

struct Built {
    utxos: Vec<(TransactionInput, TransactionOutput)>,
    tx: Transaction,
    params: ProtocolParameters,
    /// The input a successful attack would consume.
    spent: TransactionInput,
}

impl Built {
    fn utxo_set(&self) -> UtxoSet {
        let mut s = UtxoSet::new();
        for (i, o) in &self.utxos {
            s.insert(i.clone(), o.clone());
        }
        s
    }
}

/// Build a transaction exercising `purpose` against a script that is provided as
/// `provision`. `with_redeemer` adds the matching redeemer, collateral and
/// `script_data_hash`; `fails` selects an always-failing script.
fn build(
    row: Row,
    purpose: Purpose,
    provision: Provision,
    with_redeemer: bool,
    fails: bool,
) -> Built {
    let bytes = script_bytes(row.lang, purpose, fails);
    build_with_script(row, purpose, provision, with_redeemer, bytes, params(row))
}

/// [`build`] with the given script and protocol parameters.
fn build_with_script(
    row: Row,
    purpose: Purpose,
    provision: Provision,
    with_redeemer: bool,
    bytes: Vec<u8>,
    p: ProtocolParameters,
) -> Built {
    let hash = blake2b_224_tagged(row.lang, &bytes);
    let provided_ref = || Some(script_ref(row.lang, &bytes));

    let mut utxos: Vec<(TransactionInput, TransactionOutput)> = Vec::new();

    // Funding input (key-locked) and collateral (key-locked).
    let fund = txin(0x10);
    let collateral = txin(0x11);
    let fund_ref = (provision == Provision::SpentInput && purpose != Purpose::Spend)
        .then(provided_ref)
        .flatten();
    utxos.push((
        fund.clone(),
        vkey_out(Value::lovelace(FUND_VALUE), fund_ref),
    ));
    utxos.push((
        collateral.clone(),
        vkey_out(Value::lovelace(COLLATERAL_VALUE), None),
    ));

    // The input(s) the transaction spends.
    let mut inputs = Vec::new();
    let in_value = if purpose == Purpose::Spend {
        let script_in = txin(0x12);
        let locked_ref = (provision == Provision::SpentInput)
            .then(provided_ref)
            .flatten();
        utxos.push((
            script_in.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: NetworkId::Mainnet,
                    payment: Credential::Script(hash),
                }),
                value: Value::lovelace(SCRIPT_VALUE),
                // Script-locked inputs need a datum; an inline one needs no witness.
                datum: OutputDatum::InlineDatum {
                    data: PlutusData::Integer(0.into()),
                    raw_cbor: None,
                },
                script_ref: locked_ref,
                is_legacy: false,
                raw_cbor: None,
            },
        ));
        inputs.push(script_in);
        SCRIPT_VALUE
    } else {
        inputs.push(fund.clone());
        FUND_VALUE
    };
    let spent = inputs[0].clone();

    // Reference input carrying the script.
    let mut reference_inputs = Vec::new();
    if provision == Provision::RefInput {
        let r = txin(0x13);
        utxos.push((r.clone(), other_out(2_000_000, provided_ref())));
        reference_inputs.push(r);
    }

    // The purpose under test.
    let mut body = TransactionBody {
        inputs,
        outputs: vec![],
        fee: Lovelace(FEE),
        ttl: None,
        certificates: vec![],
        withdrawals: BTreeMap::new(),
        auxiliary_data_hash: None,
        validity_interval_start: None,
        mint: BTreeMap::new(),
        script_data_hash: None,
        collateral: vec![],
        required_signers: vec![],
        network_id: None,
        collateral_return: None,
        total_collateral: None,
        reference_inputs,
        update: None,
        voting_procedures: BTreeMap::new(),
        proposal_procedures: vec![],
        treasury_value: None,
        donation: None,
        sub_transactions: vec![],
        starting_account_balance_intervals: Vec::new(),
        required_top_level_guards: Vec::new(),
        account_balance_intervals: vec![],
        direct_deposits: BTreeMap::new(),
        guards: vec![],
    };
    let mut out_value = Value::lovelace(0);
    let mut deposit = 0u64;
    match purpose {
        Purpose::Spend => {}
        Purpose::Mint => {
            body.mint
                .entry(hash)
                .or_default()
                .insert(AssetName(b"T".to_vec()), 1);
            out_value
                .multi_asset
                .entry(hash)
                .or_default()
                .insert(AssetName(b"T".to_vec()), 1);
        }
        Purpose::Reward => {
            let mut addr = vec![0xF1u8];
            addr.extend_from_slice(hash.as_bytes());
            body.withdrawals.insert(addr, Lovelace(0));
        }
        Purpose::Cert => {
            body.certificates.push(if row.lang == 2 {
                Certificate::StakeDelegation {
                    credential: Credential::Script(hash),
                    pool_hash: Hash28::from_bytes([0x55; 28]),
                }
            } else {
                Certificate::VoteDelegation {
                    credential: Credential::Script(hash),
                    drep: DRep::Abstain,
                }
            });
        }
        Purpose::Vote => {
            let mut votes = BTreeMap::new();
            votes.insert(
                GovActionId {
                    transaction_id: Hash32::from_bytes([0x20; 32]),
                    action_index: 0,
                },
                VotingProcedure {
                    vote: Vote::Yes,
                    anchor: None,
                },
            );
            body.voting_procedures
                .insert(Voter::DRep(Credential::Script(hash)), votes);
        }
        Purpose::Propose => {
            deposit = PROPOSAL_DEPOSIT;
            body.proposal_procedures.push(ProposalProcedure {
                deposit: Lovelace(PROPOSAL_DEPOSIT),
                return_addr: vec![0xE1; 29],
                gov_action: GovAction::ParameterChange {
                    prev_action_id: None,
                    protocol_param_update: Box::new(ProtocolParamUpdate {
                        min_fee_a: Some(44),
                        ..Default::default()
                    }),
                    policy_hash: Some(hash),
                },
                anchor: Anchor {
                    url: "https://example.com".to_string(),
                    data_hash: Hash32::ZERO,
                },
            });
        }
    }
    out_value.coin = Lovelace(in_value - FEE - deposit);
    body.outputs = vec![other_out(0, None)];
    body.outputs[0].value = out_value;

    let mut witness_set = TransactionWitnessSet {
        vkey_witnesses: vec![],
        native_scripts: vec![],
        bootstrap_witnesses: vec![],
        plutus_v1_scripts: vec![],
        plutus_v2_scripts: vec![],
        plutus_v3_scripts: vec![],
        plutus_v4_scripts: Vec::new(),
        plutus_data: vec![],
        redeemers: vec![],
        raw_redeemers_cbor: None,
        raw_plutus_data_cbor: None,
        original_script_data_hash: None,
    };
    if provision == Provision::Witness {
        match row.lang {
            2 => witness_set.plutus_v2_scripts.push(bytes.clone()),
            _ => witness_set.plutus_v3_scripts.push(bytes.clone()),
        }
    }
    if with_redeemer {
        witness_set.redeemers.push(Redeemer {
            tag: purpose.redeemer_tag(),
            index: 0,
            data: PlutusData::Integer(0.into()),
            ex_units: ExUnits {
                mem: 1_000_000,
                steps: 500_000_000,
            },
        });
        body.collateral = vec![collateral];
        body.script_data_hash = Some(dugite_serialization::compute_script_data_hash(
            &witness_set.redeemers,
            &[],
            &p.cost_models,
            false,
            row.lang == 2,
            row.lang == 3,
            None,
            None,
            row.pv >= 9,
        ));
    }
    // The funding/collateral key signs whenever it is involved.
    if purpose != Purpose::Spend || with_redeemer {
        witness_set.vkey_witnesses.push(vkey_witness());
    }

    let tx = Transaction {
        era: row.era,
        hash: Hash32::from_bytes(TX_HASH),
        body,
        witness_set,
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };
    Built {
        utxos,
        tx,
        params: p,
        spent,
    }
}

fn run(b: &Built) -> Result<(), Vec<ValidationError>> {
    validate_transaction(
        &b.tx,
        &b.utxo_set(),
        &b.params,
        100,
        600,
        Some(&SlotConfig::preview()),
    )
}

fn is_missing(e: &ValidationError, purpose: Purpose) -> bool {
    match (purpose, e) {
        (Purpose::Spend, ValidationError::MissingSpendRedeemer { index: 0, .. }) => true,
        (p, ValidationError::MissingRedeemer { tag, index: 0, .. }) => tag == p.tag(),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Function level
// ---------------------------------------------------------------------------

/// The script is provided by reference (or, as the control, by witness) and there is
/// no redeemer: the transaction is rejected with the missing-redeemer failure.
#[test]
fn reference_provided_plutus_script_without_redeemer_is_rejected() {
    for (row, purpose) in matrix() {
        for provision in [
            Provision::RefInput,
            Provision::SpentInput,
            Provision::Witness,
        ] {
            let b = build(row, purpose, provision, false, true);
            let errors = run(&b).expect_err(&format!(
                "{row:?} {purpose:?} via {provision:?}: a Plutus purpose with no redeemer must be rejected"
            ));
            assert!(
                errors.iter().any(|e| is_missing(e, purpose)),
                "{row:?} {purpose:?} via {provision:?}: expected the {} missing-redeemer failure, got {errors:?}",
                purpose.tag()
            );
            if provision != Provision::Witness {
                // Haskell's failure set for this shape is exactly the missing
                // redeemers: `feesOK` demands collateral only when redeemers exist.
                assert!(
                    errors.len() == 1 && is_missing(&errors[0], purpose),
                    "{row:?} {purpose:?} via {provision:?}: exactly one missing-redeemer failure expected, got {errors:?}"
                );
            }
        }
    }
}

/// With the redeemer and collateral the same transactions pass phase 1 and the
/// SCRIPT RUNS: a succeeding script is accepted, an always-failing one is a phase-2
/// `ScriptFailed`. (Phase 2 only runs after a clean phase 1, so this also proves the
/// fixtures are otherwise valid.)
#[test]
fn reference_provided_plutus_script_with_redeemer_runs_the_script() {
    for (row, purpose) in matrix() {
        for provision in [Provision::RefInput, Provision::SpentInput] {
            let ok = build(row, purpose, provision, true, false);
            if let Err(errors) = run(&ok) {
                panic!("{row:?} {purpose:?} via {provision:?}: succeeding script must be accepted, got {errors:?}");
            }

            let bad = build(row, purpose, provision, true, true);
            let errors = run(&bad).expect_err(&format!(
                "{row:?} {purpose:?} via {provision:?}: the failing script must be rejected"
            ));
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::ScriptFailed(_))),
                "{row:?} {purpose:?} via {provision:?}: expected a phase-2 ScriptFailed, got {errors:?}"
            );
        }
    }
}

/// A transaction with no Plutus content at all is untouched by the new check.
#[test]
fn plain_key_only_transaction_is_still_accepted() {
    let mut b = build(
        CONWAY10_V3,
        Purpose::Cert,
        Provision::RefInput,
        false,
        false,
    );
    b.tx.body.certificates.clear();
    b.tx.body.reference_inputs.clear();
    run(&b).expect("a key-only transaction has nothing to be missing");
}

fn guardrail_proposal(hash: Hash28) -> ProposalProcedure {
    ProposalProcedure {
        deposit: Lovelace(PROPOSAL_DEPOSIT),
        return_addr: vec![0xE1; 29],
        gov_action: GovAction::ParameterChange {
            prev_action_id: None,
            protocol_param_update: Box::new(ProtocolParamUpdate {
                min_fee_a: Some(44),
                ..Default::default()
            }),
            policy_hash: Some(hash),
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    }
}

/// Make the script of `b` unprovided while keeping SOME Plutus script reachable (so
/// the redeemer check stays live): every reference script becomes a different one.
fn unprovide(b: &mut Built, lang: u8) {
    let other = script_bytes(lang, Purpose::Propose, true);
    for (_, out) in b.utxos.iter_mut() {
        if out.script_ref.is_some() {
            out.script_ref = Some(script_ref(lang, &other));
        }
    }
}

fn missing_witness(h: Hash28) -> ValidationError {
    ValidationError::MissingScriptWitness(h.to_hex())
}

fn needed_hash(b: &Built, purpose: Purpose) -> Hash28 {
    match purpose {
        Purpose::Propose => match &b.tx.body.proposal_procedures[0].gov_action {
            GovAction::ParameterChange { policy_hash, .. } => policy_hash.unwrap(),
            _ => unreachable!(),
        },
        Purpose::Vote => match b.tx.body.voting_procedures.keys().next().unwrap() {
            Voter::DRep(Credential::Script(h))
            | Voter::ConstitutionalCommittee(Credential::Script(h)) => *h,
            _ => unreachable!(),
        },
        _ => unreachable!(),
    }
}

/// Haskell's `babbageMissingScripts` covers EVERY needed script, Voting and Proposing
/// included (`Conway/UTxO.hs` `votingScriptsNeeded` / `proposingScriptsNeeded`). A
/// guardrail script that nothing provides is a missing SCRIPT WITNESS, and nothing
/// else: `hasExactSetOfRedeemers` only asks a redeemer for a provided script.
#[test]
fn an_unprovided_guardrail_script_is_a_missing_script_witness() {
    for row in [CONWAY9_V3, CONWAY10_V3] {
        let mut b = build(row, Purpose::Propose, Provision::RefInput, false, false);
        unprovide(&mut b, 3);
        let h = needed_hash(&b, Purpose::Propose);
        assert_eq!(
            format!(
                "{:?}",
                run(&b).expect_err("an unprovided guardrail must be refused")
            ),
            format!("{:?}", vec![missing_witness(h)]),
            "{row:?}"
        );
    }
}

/// A script-credential DRep voter whose script is provided nowhere.
#[test]
fn an_unprovided_script_drep_is_a_missing_script_witness() {
    for row in [CONWAY9_V3, CONWAY10_V3] {
        let mut b = build(row, Purpose::Vote, Provision::RefInput, false, false);
        unprovide(&mut b, 3);
        let h = needed_hash(&b, Purpose::Vote);
        assert_eq!(
            format!(
                "{:?}",
                run(&b).expect_err("an unprovided script DRep must be refused")
            ),
            format!("{:?}", vec![missing_witness(h)]),
            "{row:?}"
        );
    }
}

/// A script-credential committee HOT voter, provided by reference and not, with and
/// without its redeemer.
#[test]
fn a_script_committee_hot_voter_needs_its_script_and_its_redeemer() {
    for row in [CONWAY9_V3, CONWAY10_V3] {
        let to_cc = |b: &mut Built| {
            let votes = std::mem::take(&mut b.tx.body.voting_procedures);
            for (voter, v) in votes {
                let Voter::DRep(cred) = voter else {
                    unreachable!()
                };
                b.tx.body
                    .voting_procedures
                    .insert(Voter::ConstitutionalCommittee(cred), v);
            }
        };

        // Provided by reference, no redeemer: the missing redeemer, only.
        let mut b = build(row, Purpose::Vote, Provision::RefInput, false, false);
        to_cc(&mut b);
        let errors = run(&b).expect_err("no redeemer");
        assert!(
            errors.len() == 1 && is_missing(&errors[0], Purpose::Vote),
            "{row:?}: {errors:?}"
        );

        // Not provided anywhere: the missing script witness, only.
        let mut b = build(row, Purpose::Vote, Provision::RefInput, false, false);
        to_cc(&mut b);
        unprovide(&mut b, 3);
        let h = needed_hash(&b, Purpose::Vote);
        assert_eq!(
            format!("{:?}", run(&b).expect_err("unprovided")),
            format!("{:?}", vec![missing_witness(h)]),
            "{row:?}"
        );

        // Provided and with its redeemer: accepted.
        let mut b = build(row, Purpose::Vote, Provision::RefInput, true, false);
        to_cc(&mut b);
        if let Err(e) = run(&b) {
            panic!("{row:?}: a provided script CC voter with a redeemer must pass: {e:?}");
        }
    }
}

/// The reviewer's probe: a reference-script Spend WITH its redeemer, plus a
/// `ParameterChange` whose guardrail nothing provides. `main` answered
/// `MissingRedeemer(Propose)` here; the relaxed Propose redeemer rule alone would
/// have turned that into an acceptance.
#[test]
fn a_spend_with_a_redeemer_cannot_smuggle_in_an_unprovided_guardrail() {
    for row in [CONWAY9_V3, CONWAY10_V3] {
        let mut b = build(row, Purpose::Spend, Provision::RefInput, true, false);
        let guardrail = Hash28::from_bytes([0xAA; 28]);
        b.tx.body
            .proposal_procedures
            .push(guardrail_proposal(guardrail));
        b.tx.body.outputs[0].value.coin =
            Lovelace(b.tx.body.outputs[0].value.coin.0 - PROPOSAL_DEPOSIT);
        assert_eq!(
            format!(
                "{:?}",
                run(&b).expect_err("an unprovided guardrail must be refused")
            ),
            format!("{:?}", vec![missing_witness(guardrail)]),
            "{row:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// System path
// ---------------------------------------------------------------------------

fn block_of(tx: Transaction, era: Era, pv: u64) -> Block {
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
                major: pv,
                minor: 0,
            },
            kes_signature: vec![],
        },
        transactions: vec![tx],
        era,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

fn ledger_for(b: &Built, row: Row) -> LedgerState {
    let mut ledger = LedgerState::new(b.params.clone());
    ledger.epochs.protocol_params = b.params.clone();
    ledger.epoch_length = 100;
    for (i, o) in &b.utxos {
        ledger.utxo.utxo_set.insert(i.clone(), o.clone());
    }
    let _ = row;
    ledger
}

const ATTACKS: [(Row, Provision); 4] = [
    (CONWAY10_V3, Provision::RefInput),
    (CONWAY10_V3, Provision::SpentInput),
    (BABBAGE_V2, Provision::RefInput),
    (BABBAGE_V2, Provision::SpentInput),
];

/// The attack transaction of #1288 through the mempool admission entry point
/// (`validate_transaction_with_context`, the call `LedgerTxValidator` makes for both
/// N2C LocalTxSubmission and N2N TxSubmission2): refused, naming the missing redeemer.
#[test]
fn attack_is_refused_by_mempool_admission() {
    for (row, provision) in ATTACKS {
        let b = build(row, Purpose::Spend, provision, false, true);
        let ledger = ledger_for(&b, row);
        let mempool = validate_transaction_with_context(
            &b.tx,
            &b.utxo_set(),
            &ledger.epochs.protocol_params,
            100,
            600,
            Some(&SlotConfig::preview()),
            ledger.mempool_validation_context(),
        );
        let errors = mempool.expect_err(&format!("{row:?} {provision:?}: mempool must refuse"));
        assert!(
            matches!(
                errors.as_slice(),
                [ValidationError::MissingSpendRedeemer { index: 0, .. }]
            ),
            "{row:?} {provision:?}: exactly the missing Spend redeemer, got {errors:?}"
        );
    }
}

/// The same transaction in a block under `apply_block(ValidateAll)`: the block is
/// refused, the script-locked UTxO remains and the attacker output does not exist.
#[test]
fn attack_block_is_refused_by_apply_block_and_the_utxo_survives() {
    for (row, provision) in ATTACKS {
        let b = build(row, Purpose::Spend, provision, false, true);
        let mut ledger = ledger_for(&b, row);
        let result = ledger.apply_block(
            &block_of(b.tx.clone(), row.era, row.pv),
            BlockValidationMode::ValidateAll,
        );
        assert!(
            result.is_err(),
            "{row:?} {provision:?}: apply_block(ValidateAll) must refuse the block"
        );
        assert!(
            ledger.utxo.utxo_set.contains(&b.spent),
            "{row:?} {provision:?}: the script-locked UTxO must remain after the refused block"
        );
        let produced = TransactionInput {
            transaction_id: b.tx.hash,
            index: 0,
        };
        assert!(
            !ledger.utxo.utxo_set.contains(&produced),
            "{row:?} {provision:?}: the attacker output must not exist"
        );
    }
}

/// Positive control for the system path: with the redeemer and collateral the
/// succeeding script's transaction applies under ValidateAll and spends the UTxO,
/// for every way of providing the script and in Babbage as well as Conway.
#[test]
fn correct_reference_script_spend_applies_under_validate_all() {
    for (row, provision) in ATTACKS {
        let b = build(row, Purpose::Spend, provision, true, false);
        let mut ledger = ledger_for(&b, row);
        ledger
            .apply_block(
                &block_of(b.tx.clone(), row.era, row.pv),
                BlockValidationMode::ValidateAll,
            )
            .unwrap_or_else(|e| {
                panic!("{row:?} {provision:?}: a correct reference-script spend applies: {e}")
            });
        assert!(
            !ledger.utxo.utxo_set.contains(&b.spent),
            "{row:?} {provision:?}"
        );
    }
}

/// The Voting and Proposing legs of `babbageMissingScripts` are block-fatal as
/// well: a block carrying a transaction whose guardrail or script voter nothing
/// provides is refused by `apply_block(ValidateAll)`, naming the missing script
/// witness (Haskell's `MissingScriptWitnessesUTXOW` fails `LEDGER`, so `BBODY`
/// fails the block), and the transaction's input is not consumed.
#[test]
fn unprovided_vote_and_propose_scripts_are_refused_by_apply_block() {
    for row in [CONWAY9_V3, CONWAY10_V3] {
        for purpose in [Purpose::Propose, Purpose::Vote] {
            let mut b = build(row, purpose, Provision::RefInput, false, false);
            unprovide(&mut b, 3);
            let h = needed_hash(&b, purpose);
            // The validator's whole verdict is the one missing witness.
            assert_eq!(
                format!("{:?}", run(&b).expect_err("unprovided")),
                format!("{:?}", vec![missing_witness(h)]),
                "{row:?} {purpose:?}"
            );
            let mut ledger = ledger_for(&b, row);
            let err = ledger
                .apply_block(
                    &block_of(b.tx.clone(), row.era, row.pv),
                    BlockValidationMode::ValidateAll,
                )
                .expect_err(&format!(
                    "{row:?} {purpose:?}: apply_block(ValidateAll) must refuse the block"
                ));
            let err = format!("{err:?}");
            assert!(
                err.contains("Missing script witness") && err.contains(&h.to_hex()),
                "{row:?} {purpose:?}: the refusal names the missing witness: {err}"
            );
            assert!(
                ledger.utxo.utxo_set.contains(&b.spent),
                "{row:?} {purpose:?}: the refused block consumes nothing"
            );
            let produced = TransactionInput {
                transaction_id: b.tx.hash,
                index: 0,
            };
            assert!(
                !ledger.utxo.utxo_set.contains(&produced),
                "{row:?} {purpose:?}: the refused transaction produces nothing"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// `is_valid = false` transactions are Phase-1 validated (#1184)
// ---------------------------------------------------------------------------
//
// Haskell's LEDGER rule runs UTXOW (so UTXO and UTXOS) for BOTH tags and only
// the certificate, withdrawal and governance rules for `IsValid True`
// (cardano-ledger f649f975, `Alonzo/Rules/Ledger.hs` L119-139,
// `Conway/Rules/Ledger.hs` L360-440). UTXOW's needed key witnesses include the
// COLLATERAL inputs (`Babbage/TxBody.hs` L223-229 `spendableInputsTxBodyF`).
//
// dugite ran the validator only for `is_valid = true`, so an `is_valid = false`
// transaction whose collateral input belonged to someone else and carried no
// witness consumed that UTxO, and with a `collateral_return` it paid the value to
// the block producer.

/// The victim's key hash: nothing in any transaction below signs for it.
const VICTIM_KEY: [u8; 28] = [0xAA; 28];

const ROWS: [Row; 2] = [CONWAY10_V3, BABBAGE_V2];
const PROVISIONS: [Provision; 3] = [
    Provision::Witness,
    Provision::RefInput,
    Provision::SpentInput,
];

fn victim_out(coin: u64) -> TransactionOutput {
    let mut o = other_out(coin, None);
    o.address = Address::Enterprise(EnterpriseAddress {
        network: NetworkId::Mainnet,
        payment: Credential::VerificationKey(Hash28::from_bytes(VICTIM_KEY)),
    });
    o
}

/// The honest `is_valid = false` transaction: a script-locked spend whose script
/// fails, with the producer's OWN (witnessed) collateral.
fn honest_invalid(row: Row, provision: Provision) -> Built {
    let mut b = build(row, Purpose::Spend, provision, true, true);
    b.tx.is_valid = false;
    b
}

/// The attack: the same transaction, but its collateral is the victim's UTxO (no
/// witness anywhere) and the `collateral_return` pays the remainder to the
/// attacker. Returns the victim input and the attacker's output.
fn steal_collateral(b: &mut Built) -> (TransactionInput, TransactionInput) {
    let victim = txin(0x30);
    b.utxos.push((victim.clone(), victim_out(10_000_000)));
    b.tx.body.collateral = vec![victim.clone()];
    // 10 ADA of collateral less 7 ADA returned = 3 ADA = 150% of the 2 ADA fee.
    b.tx.body.collateral_return = Some(other_out(7_000_000, None));
    let attacker_out = TransactionInput {
        transaction_id: b.tx.hash,
        index: b.tx.body.outputs.len() as u32,
    };
    (victim, attacker_out)
}

/// A key-only transaction: no script, no redeemer, no `script_data_hash`.
fn plain_invalid(row: Row) -> Built {
    let mut b = build(row, Purpose::Spend, Provision::Witness, true, false);
    // Replace the script spend by a spend of the key-locked funding input.
    let fund = txin(0x10);
    b.tx.body.inputs = vec![fund.clone()];
    b.tx.body.outputs = vec![other_out(FUND_VALUE - FEE, None)];
    b.tx.body.script_data_hash = None;
    b.tx.body.collateral = vec![];
    b.tx.witness_set.redeemers = vec![];
    b.tx.witness_set.plutus_v2_scripts = vec![];
    b.tx.witness_set.plutus_v3_scripts = vec![];
    b.spent = fund;
    b.tx.is_valid = false;
    b
}

fn hex_of(bytes: [u8; 28]) -> String {
    Hash28::from_bytes(bytes).to_hex()
}

fn assert_theft_refused(
    label: &str,
    b: &Built,
    row: Row,
    victim: &TransactionInput,
    attacker_out: &TransactionInput,
) {
    let mut ledger = ledger_for(b, row);
    let err = ledger
        .apply_block(
            &block_of(b.tx.clone(), row.era, row.pv),
            BlockValidationMode::ValidateAll,
        )
        .expect_err(&format!(
            "{label}: apply_block(ValidateAll) must refuse the block"
        ));
    let err = format!("{err:?}");
    assert!(
        err.contains("Missing VKey witness for input credential")
            && err.contains(&hex_of(VICTIM_KEY)),
        "{label}: the refusal names the victim's missing witness: {err}"
    );
    assert!(
        ledger.utxo.utxo_set.contains(victim),
        "{label}: the victim's UTxO must survive the refused block"
    );
    assert!(
        !ledger.utxo.utxo_set.contains(attacker_out),
        "{label}: the attacker's collateral-return output must not exist"
    );
    assert!(
        ledger.utxo.utxo_set.contains(&b.spent),
        "{label}: nothing else is consumed either"
    );
}

/// (a) An unwitnessed collateral input owned by someone else, with a
/// `collateral_return` to the attacker, in an `is_valid = false` transaction that
/// carries redeemers: the block is refused and the victim's UTxO survives.
#[test]
fn invalid_tx_with_unwitnessed_foreign_collateral_is_refused_by_apply_block() {
    for row in ROWS {
        for provision in PROVISIONS {
            let mut b = honest_invalid(row, provision);
            let (victim, attacker_out) = steal_collateral(&mut b);
            assert_theft_refused(
                &format!("{row:?} {provision:?}"),
                &b,
                row,
                &victim,
                &attacker_out,
            );
        }
    }
}

/// (b) The same theft with no redeemers at all (a key-only transaction).
#[test]
fn invalid_tx_with_no_redeemers_and_foreign_collateral_is_refused_by_apply_block() {
    for row in ROWS {
        let mut b = plain_invalid(row);
        let (victim, attacker_out) = steal_collateral(&mut b);
        assert!(b.tx.witness_set.redeemers.is_empty());
        assert_theft_refused(
            &format!("{row:?} no redeemers"),
            &b,
            row,
            &victim,
            &attacker_out,
        );
    }
}

/// (d) The honest `is_valid = false` transaction still applies and consumes
/// exactly its collateral: the witnessed collateral input is spent, the script
/// input the transaction named is not, and the collateral return exists.
#[test]
fn properly_witnessed_invalid_tx_still_applies_and_consumes_collateral() {
    for row in ROWS {
        for provision in PROVISIONS {
            let mut b = honest_invalid(row, provision);
            let collateral = b.tx.body.collateral[0].clone();
            // A return output as well: the witnessed producer gets 7 ADA back.
            b.tx.body.collateral_return = Some(vkey_out(Value::lovelace(7_000_000), None));
            let ret = TransactionInput {
                transaction_id: b.tx.hash,
                index: b.tx.body.outputs.len() as u32,
            };
            let mut ledger = ledger_for(&b, row);
            ledger
                .apply_block(
                    &block_of(b.tx.clone(), row.era, row.pv),
                    BlockValidationMode::ValidateAll,
                )
                .unwrap_or_else(|e| {
                    panic!("{row:?} {provision:?}: an honest invalid tx applies: {e}")
                });
            assert!(
                !ledger.utxo.utxo_set.contains(&collateral),
                "{row:?} {provision:?}: the collateral is consumed"
            );
            assert!(
                ledger.utxo.utxo_set.contains(&b.spent),
                "{row:?} {provision:?}: the regular input is not"
            );
            assert!(
                ledger.utxo.utxo_set.contains(&ret),
                "{row:?} {provision:?}: the collateral return exists"
            );
            assert!(
                !ledger.utxo.utxo_set.contains(&TransactionInput {
                    transaction_id: b.tx.hash,
                    index: 0,
                }),
                "{row:?} {provision:?}: the regular outputs do not"
            );
        }
    }
}

/// Apply `b` as a one-transaction block under `ValidateAll`.
fn apply_one(b: &Built, row: Row) -> (LedgerState, Result<(), String>) {
    let mut ledger = ledger_for(b, row);
    let r = ledger
        .apply_block(
            &block_of(b.tx.clone(), row.era, row.pv),
            BlockValidationMode::ValidateAll,
        )
        .map_err(|e| format!("{e:?}"));
    (ledger, r)
}

/// An honest invalid transaction (witnessed collateral, failing script) whose
/// first regular output is re-balanced by `delta` lovelace relative to the
/// fee-only balance: positive adds to the output (more consumed than the fee
/// accounts for, e.g. a refund), negative takes from it (a deposit).
fn invalid_with_certs(
    row: Row,
    certs: Vec<Certificate>,
    produced_extra: i64,
    params_edit: impl FnOnce(&mut ProtocolParameters),
) -> Built {
    let mut b = honest_invalid(row, Provision::Witness);
    params_edit(&mut b.params);
    b.tx.body.certificates = certs;
    let coin = SCRIPT_VALUE as i64 - FEE as i64 + produced_extra;
    b.tx.body.outputs[0].value.coin = Lovelace(coin as u64);
    b
}

fn witnessed_cred() -> Credential {
    Credential::VerificationKey(key_hash())
}

/// UTXO's `validateValueNotConservedUTxO` runs for BOTH tags, and it reads the
/// deposits and refunds from the protocol parameters and the stored state, not
/// from the amounts the certificates declare (cardano-ledger f649f975
/// `Shelley/TxCert.hs` L618-660, `Conway/TxCert.hs` L833-856). The certificate
/// rules that compare a declared amount with the real one do not run for an
/// `is_valid = false` transaction. So a block that balances with the PARAMETER
/// applies, and one that balances with the declared amount is refused.
fn assert_balances_with_parameter_not_declared(
    label: &str,
    row: Row,
    certs: impl Fn() -> Vec<Certificate>,
    by_parameter: i64,
    by_declared: i64,
    params_edit: impl Fn(&mut ProtocolParameters) + Copy,
) {
    let good = invalid_with_certs(row, certs(), by_parameter, params_edit);
    let (ledger, r) = apply_one(&good, row);
    r.unwrap_or_else(|e| panic!("{label} {row:?}: balanced with the parameter applies: {e}"));
    assert!(
        !ledger.utxo.utxo_set.contains(&good.tx.body.collateral[0]),
        "{label} {row:?}: and consumes the collateral"
    );

    let bad = invalid_with_certs(row, certs(), by_declared, params_edit);
    let (ledger, r) = apply_one(&bad, row);
    let e = r.expect_err(&format!(
        "{label} {row:?}: balanced with the declared amount is refused"
    ));
    assert!(
        e.contains("Value not conserved"),
        "{label} {row:?}: refused for ValueNotConserved: {e}"
    );
    assert!(
        ledger.utxo.utxo_set.contains(&bad.tx.body.collateral[0]),
        "{label} {row:?}: a refused block consumes nothing"
    );
}

/// A wrong-deposit stake registration: Haskell counts `ppKeyDeposit`.
#[test]
fn invalid_tx_value_conservation_counts_the_key_deposit_parameter() {
    let row = CONWAY10_V3;
    let key_deposit = params(row).key_deposit.0 as i64;
    assert_balances_with_parameter_not_declared(
        "wrong-deposit registration",
        row,
        || {
            vec![Certificate::ConwayStakeRegistration {
                credential: witnessed_cred(),
                deposit: Lovelace(key_deposit as u64 + 1),
            }]
        },
        -key_deposit,
        -(key_deposit + 1),
        |_| {},
    );
}

/// Conway deregistration of a credential nobody registered: Haskell refunds
/// nothing (no stored deposit), whatever refund the certificate declares.
#[test]
fn invalid_tx_value_conservation_refunds_nothing_for_an_unregistered_conway_dereg() {
    let row = CONWAY10_V3;
    let declared = 2_000_000i64;
    assert_balances_with_parameter_not_declared(
        "conway dereg of an unregistered credential",
        row,
        || {
            vec![Certificate::ConwayStakeDeregistration {
                credential: witnessed_cred(),
                refund: Lovelace(declared as u64),
            }]
        },
        0,
        declared,
        |_| {},
    );
}

/// Babbage legacy deregistration of a credential nobody registered: Haskell
/// refunds nothing, not `ppKeyDeposit`.
#[test]
fn invalid_tx_value_conservation_refunds_nothing_for_an_unregistered_legacy_dereg() {
    let row = BABBAGE_V2;
    let key_deposit = params(row).key_deposit.0 as i64;
    assert_balances_with_parameter_not_declared(
        "legacy dereg of an unregistered credential",
        row,
        || vec![Certificate::StakeDeregistration(witnessed_cred())],
        0,
        key_deposit,
        |_| {},
    );
}

/// `RegDRep` declaring a deposit of 1: Haskell counts `ppDRepDeposit`.
#[test]
fn invalid_tx_value_conservation_counts_the_drep_deposit_parameter() {
    let row = CONWAY10_V3;
    let drep_deposit = 3_000_000i64;
    assert_balances_with_parameter_not_declared(
        "RegDRep deposit 1",
        row,
        || {
            vec![Certificate::RegDRep {
                credential: witnessed_cred(),
                deposit: Lovelace(1),
                anchor: None,
            }]
        },
        -drep_deposit,
        -1,
        |p| p.drep_deposit = Lovelace(drep_deposit as u64),
    );
}

/// Certificates of an `is_valid = false` transaction are not checked, nor applied.
/// Conway: a wrong-deposit stake registration (CERTS). Both eras: a delegation to
/// a pool nobody registered (DELEG). The same transaction tagged `is_valid = true`
/// is refused for both, so the skip is the tag's doing.
#[test]
fn invalid_tx_with_bad_certificates_still_applies() {
    for row in ROWS {
        let key_deposit = params(row).key_deposit.0;
        let mut certs = vec![Certificate::StakeDelegation {
            credential: witnessed_cred(),
            pool_hash: Hash28::from_bytes([0x77; 28]),
        }];
        let mut extra = 0i64;
        if row.era == Era::Conway {
            certs.push(Certificate::ConwayStakeRegistration {
                credential: witnessed_cred(),
                deposit: Lovelace(key_deposit + 1),
            });
            // Balanced with the PARAMETER: see the value-conservation tests.
            extra = -(key_deposit as i64);
        }
        let b = invalid_with_certs(row, certs, extra, |_| {});

        // The valid twin: refused, and the reasons are the certificate rules.
        let mut twin = Built {
            utxos: b.utxos.clone(),
            tx: b.tx.clone(),
            params: b.params.clone(),
            spent: b.spent.clone(),
        };
        twin.tx.is_valid = true;
        let ledger = ledger_for(&twin, row);
        let errors = validate_transaction_with_context(
            &twin.tx,
            &twin.utxo_set(),
            &twin.params,
            100,
            600,
            Some(&SlotConfig::preview()),
            ledger.mempool_validation_context(),
        )
        .expect_err("a valid-tagged tx with bad certificates is refused");
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::DelegateePoolNotRegistered { .. })),
            "{row:?}: control fires the DELEG predicate: {errors:?}"
        );
        if row.era == Era::Conway {
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::StakeRegistrationDepositMismatch { .. })),
                "{row:?}: control fires the CERTS deposit predicate: {errors:?}"
            );
        }

        let (ledger, r) = apply_one(&b, row);
        r.unwrap_or_else(|e| panic!("{row:?}: an invalid tx's certificates are skipped: {e}"));
        assert!(
            ledger.certs.stake_key_deposits.is_empty() && ledger.certs.reward_accounts.is_empty(),
            "{row:?}: and not applied"
        );
    }
}

/// No failure of a rule Haskell runs only for `IsValid True` may reach an
/// `is_valid = false` transaction, whatever certificates, withdrawals, votes and
/// proposals it carries. The same transaction tagged valid raises them, which
/// proves the transaction exercises the rules.
#[test]
fn invalid_tx_raises_no_certificate_or_governance_failure() {
    for row in ROWS {
        let mut b = honest_invalid(row, Provision::Witness);
        let cred = |n: u8| Credential::VerificationKey(Hash28::from_bytes([n; 28]));
        b.tx.body.certificates = vec![
            Certificate::StakeDeregistration(cred(1)),
            Certificate::StakeDelegation {
                credential: cred(2),
                pool_hash: Hash28::from_bytes([0x78; 28]),
            },
            Certificate::PoolRetirement {
                pool_hash: Hash28::from_bytes([0x79; 28]),
                epoch: 0,
            },
        ];
        // A withdrawal from an account that does not exist.
        let mut ra = vec![0xE1u8];
        ra.extend_from_slice(&[3u8; 28]);
        b.tx.body.withdrawals.insert(ra, Lovelace(5));
        if row.era == Era::Conway {
            b.tx.body.certificates.extend([
                Certificate::RegDRep {
                    credential: cred(4),
                    deposit: Lovelace(1),
                    anchor: None,
                },
                Certificate::UnregDRep {
                    credential: cred(5),
                    refund: Lovelace(1),
                },
                Certificate::CommitteeHotAuth {
                    cold_credential: cred(6),
                    hot_credential: cred(7),
                },
            ]);
            b.tx.body.treasury_value = Some(Lovelace(123));
            b.tx.body
                .proposal_procedures
                .push(guardrail_proposal(Hash28::from_bytes([9; 28])));
            let mut votes = BTreeMap::new();
            votes.insert(
                GovActionId {
                    transaction_id: Hash32::from_bytes([0x21; 32]),
                    action_index: 0,
                },
                VotingProcedure {
                    vote: Vote::Yes,
                    anchor: None,
                },
            );
            b.tx.body
                .voting_procedures
                .insert(Voter::DRep(cred(8)), votes);
        }
        let ledger = ledger_for(&b, row);
        let run_with = |valid: bool| {
            let mut tx = b.tx.clone();
            tx.is_valid = valid;
            validate_transaction_with_context(
                &tx,
                &b.utxo_set(),
                &b.params,
                100,
                600,
                Some(&SlotConfig::preview()),
                ledger.mempool_validation_context(),
            )
            .expect_err("the transaction has other (UTXOW) failures")
        };
        let valid_errors = run_with(true);
        let valid_only = valid_errors
            .iter()
            .filter(|e| e.runs_only_for_valid_tx(row.era))
            .count();
        let expected_min = if row.era == Era::Conway { 8 } else { 3 };
        assert!(
            valid_only >= expected_min,
            "{row:?}: the control raises the certificate/governance failures ({valid_only}): \
             {valid_errors:?}"
        );
        let invalid_errors = run_with(false);
        assert!(
            !invalid_errors
                .iter()
                .any(|e| e.runs_only_for_valid_tx(row.era)),
            "{row:?}: an invalid tx raises none of them: {invalid_errors:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// An `is_valid = false` transaction with nothing to evaluate
// ---------------------------------------------------------------------------
//
// UTXOS fails an `is_valid = false` transaction with `ValidationTagMismatch
// (IsValid False) PassedUnexpectedly` whenever every script it runs passes, and
// no scripts passes vacuously: `evalPlutusScripts [] = mempty = Passes []`
// (cardano-ledger f649f975 `Alonzo/Plutus/Evaluate.hs` L191-192,
// `Cardano/Ledger/Plutus/Evaluate.hs` L180-181; Alonzo `Rules/Utxos.hs` L180-182
// and L235-238; Babbage `Rules/Utxos.hs` L201-215, reused by Conway L224).
// `feesOK` skips the collateral checks when there are no redeemers
// (`Babbage/Rules/Utxo.hs` L194-196), so before this was enforced such a
// transaction could return any amount through `collateral_return`.

const ALONZO_V2: Row = Row {
    era: Era::Alonzo,
    pv: 6,
    lang: 2,
};

const NOTHING_ROWS: [Row; 3] = [CONWAY10_V3, BABBAGE_V2, ALONZO_V2];

/// A key-only `is_valid = false` transaction. In Babbage and Conway it may also
/// return `1e15` lovelace of collateral it never put up.
fn mint_by_collateral_return(row: Row, own_collateral: bool) -> (Built, Option<TransactionInput>) {
    let mut b = plain_invalid(row);
    if own_collateral {
        b.tx.body.collateral = vec![txin(0x11)];
    }
    let mut ret = None;
    if row.era >= Era::Babbage {
        b.tx.body.collateral_return = Some(other_out(1_000_000_000_000_000, None));
        ret = Some(TransactionInput {
            transaction_id: b.tx.hash,
            index: b.tx.body.outputs.len() as u32,
        });
    }
    (b, ret)
}

/// Apply: refused, nothing consumed, nothing minted.
#[test]
fn invalid_tx_with_nothing_to_evaluate_is_refused_by_apply_block() {
    for row in NOTHING_ROWS {
        for own_collateral in [false, true] {
            let (b, ret) = mint_by_collateral_return(row, own_collateral);
            let (ledger, r) = apply_one(&b, row);
            let label = format!("{row:?} own_collateral={own_collateral}");
            let e = r.expect_err(&format!("{label}: the block is refused"));
            assert!(
                e.contains("PassedUnexpectedly"),
                "{label}: refused as ValidationTagMismatch PassedUnexpectedly: {e}"
            );
            assert!(ledger.utxo.utxo_set.contains(&b.spent), "{label}");
            assert!(
                ledger.utxo.utxo_set.contains(&txin(0x11)),
                "{label}: the collateral survives"
            );
            if let Some(ret) = ret {
                assert!(
                    !ledger.utxo.utxo_set.contains(&ret),
                    "{label}: the 1e15 collateral return was not minted"
                );
            }
        }
    }
}

/// Control: the same transaction tagged `is_valid = true` applies, so the refusal
/// above is the tag's doing and not another defect of the fixture.
#[test]
fn the_valid_tagged_twin_of_a_nothing_to_evaluate_tx_applies() {
    for row in NOTHING_ROWS {
        let mut b = plain_invalid(row);
        b.tx.is_valid = true;
        let (_, r) = apply_one(&b, row);
        r.unwrap_or_else(|e| panic!("{row:?}: the valid twin applies: {e}"));
    }
}

/// Mempool admission (also what the forge and a peer's TxSubmission2 go through):
/// refused with the dedicated failure, which the wire maps to
/// `ValidationTagMismatch`.
#[test]
fn invalid_tx_with_nothing_to_evaluate_is_refused_by_mempool_admission() {
    for row in NOTHING_ROWS {
        let (b, _) = mint_by_collateral_return(row, false);
        let ledger = ledger_for(&b, row);
        let errors = validate_transaction_with_context(
            &b.tx,
            &b.utxo_set(),
            &b.params,
            100,
            600,
            Some(&SlotConfig::preview()),
            ledger.mempool_validation_context(),
        )
        .expect_err(&format!("{row:?}: the mempool refuses"));
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::InvalidTxHasNothingToEvaluate)),
            "{row:?}: {errors:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// A collection error is fatal whatever the tag
// ---------------------------------------------------------------------------

/// Babbage PlutusV2 with no V2 cost model: Haskell's `CollectErrors [NoCostModel]`
/// is raised by UTXOS for either tag (`Babbage/Rules/Utxos.hs` L206 for an invalid
/// transaction), so the invalid one is refused just like its valid twin.
#[test]
fn a_missing_cost_model_is_fatal_for_an_invalid_tx_too() {
    for is_valid in [true, false] {
        let row = BABBAGE_V2;
        let mut b = honest_invalid(row, Provision::Witness);
        b.tx.is_valid = is_valid;
        b.params.cost_models.plutus_v2 = None;
        b.tx.body.script_data_hash = Some(dugite_serialization::compute_script_data_hash(
            &b.tx.witness_set.redeemers,
            &[],
            &b.params.cost_models,
            false,
            true,
            false,
            None,
            None,
            false,
        ));
        let (ledger, r) = apply_one(&b, row);
        let e = r.expect_err(&format!("is_valid={is_valid}: refused"));
        assert!(
            e.contains("Phase2CollectErrors") && e.contains("NoCostModel"),
            "is_valid={is_valid}: refused for the collection error: {e}"
        );
        assert!(
            ledger.utxo.utxo_set.contains(&txin(0x11)),
            "is_valid={is_valid}: nothing consumed"
        );
    }
}

/// A credential registered earlier in the same transaction is stored with
/// `ppKeyDeposit`, so a Conway deregistration of it must declare exactly that
/// refund (`Conway/Rules/Deleg.hs` L240-259); value conservation refunds that
/// amount, so the declared one has to be checked against it.
#[test]
fn conway_dereg_of_a_credential_registered_in_the_same_tx_must_declare_the_key_deposit() {
    let row = CONWAY10_V3;
    let kd = params(row).key_deposit.0;
    let mut b = invalid_with_certs(
        row,
        vec![
            Certificate::ConwayStakeRegistration {
                credential: witnessed_cred(),
                deposit: Lovelace(kd),
            },
            Certificate::ConwayStakeDeregistration {
                credential: witnessed_cred(),
                refund: Lovelace(kd + 1),
            },
        ],
        0,
        |_| {},
    );
    b.tx.is_valid = true;
    let ledger = ledger_for(&b, row);
    let errors = validate_transaction_with_context(
        &b.tx,
        &b.utxo_set(),
        &b.params,
        100,
        600,
        Some(&SlotConfig::preview()),
        ledger.mempool_validation_context(),
    )
    .expect_err("refused");
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValidationError::StakeDeregistrationRefundMismatch { .. })),
        "{errors:?}"
    );
    // The honest declaration is not flagged by that predicate.
    if let Certificate::ConwayStakeDeregistration { refund, .. } = &mut b.tx.body.certificates[1] {
        *refund = Lovelace(kd);
    }
    let errors = validate_transaction_with_context(
        &b.tx,
        &b.utxo_set(),
        &b.params,
        100,
        600,
        Some(&SlotConfig::preview()),
        ledger.mempool_validation_context(),
    )
    .expect_err("refused for the other reasons (script fails)");
    assert!(
        !errors
            .iter()
            .any(|e| matches!(e, ValidationError::StakeDeregistrationRefundMismatch { .. })),
        "{errors:?}"
    );
}

// ---------------------------------------------------------------------------
// Valid transactions: deposits and refunds in UTXO's value conservation
// ---------------------------------------------------------------------------

/// A valid-tagged key-only transaction carrying `certs`, whose output is
/// adjusted by `extra` lovelace relative to the fee-only balance.
fn valid_key_tx(row: Row, certs: Vec<Certificate>, extra: i64) -> Built {
    let mut b = plain_invalid(row);
    b.tx.is_valid = true;
    b.tx.body.certificates = certs;
    b.tx.body.outputs[0].value.coin = Lovelace((FUND_VALUE as i64 - FEE as i64 + extra) as u64);
    b
}

fn apply_prepared(
    b: &Built,
    row: Row,
    prep: impl FnOnce(&mut LedgerState),
) -> (LedgerState, Result<(), String>) {
    let mut ledger = ledger_for(b, row);
    prep(&mut ledger);
    let r = ledger
        .apply_block(
            &block_of(b.tx.clone(), row.era, row.pv),
            BlockValidationMode::ValidateAll,
        )
        .map_err(|e| format!("{e:?}"));
    (ledger, r)
}

/// A credential in `sgsStake` is registered at genesis with `ppKeyDeposit`
/// (`Shelley/Transition.hs` L568-581), and deregistering it refunds that stored
/// amount, so a valid deregistration balanced with `+ key_deposit` applies.
#[test]
fn deregistering_a_genesis_staked_credential_refunds_the_key_deposit() {
    for (row, cert) in [
        (
            CONWAY10_V3,
            Certificate::ConwayStakeDeregistration {
                credential: witnessed_cred(),
                refund: Lovelace(params(CONWAY10_V3).key_deposit.0),
            },
        ),
        (
            BABBAGE_V2,
            Certificate::StakeDeregistration(witnessed_cred()),
        ),
    ] {
        let kd = params(row).key_deposit.0;
        let seed = |l: &mut LedgerState| {
            l.seed_genesis_delegation(
                witnessed_cred().to_typed_hash32(),
                Hash28::from_bytes([0x55; 28]),
                None,
            )
        };
        let good = valid_key_tx(row, vec![cert.clone()], kd as i64);
        let (ledger, r) = apply_prepared(&good, row, seed);
        r.unwrap_or_else(|e| {
            panic!("{row:?}: a genesis-staked dereg balanced with +key_deposit applies: {e}")
        });
        assert!(
            !ledger
                .certs
                .reward_accounts
                .contains_key(&witnessed_cred().to_typed_hash32()),
            "{row:?}: the account is gone"
        );
        let bad = valid_key_tx(row, vec![cert], 0);
        let (_, r) = apply_prepared(&bad, row, seed);
        assert!(
            r.expect_err("no refund claimed")
                .contains("Value not conserved"),
            "{row:?}"
        );
    }
}

/// Registering and deregistering a credential in one valid transaction nets to
/// zero: the deregistration refunds `ppKeyDeposit` (registered earlier in the
/// transaction).
#[test]
fn a_valid_tx_registering_and_deregistering_a_credential_applies() {
    for (row, certs) in [
        (
            CONWAY10_V3,
            vec![
                Certificate::ConwayStakeRegistration {
                    credential: witnessed_cred(),
                    deposit: Lovelace(params(CONWAY10_V3).key_deposit.0),
                },
                Certificate::ConwayStakeDeregistration {
                    credential: witnessed_cred(),
                    refund: Lovelace(params(CONWAY10_V3).key_deposit.0),
                },
            ],
        ),
        (
            BABBAGE_V2,
            vec![
                Certificate::StakeRegistration(witnessed_cred()),
                Certificate::StakeDeregistration(witnessed_cred()),
            ],
        ),
    ] {
        let b = valid_key_tx(row, certs, 0);
        let (_, r) = apply_prepared(&b, row, |_| {});
        r.unwrap_or_else(|e| panic!("{row:?}: reg + dereg in one tx applies: {e}"));
    }
}

/// A credential registered under an older `keyDeposit` refunds what is STORED for
/// it, not the current parameter.
#[test]
fn a_dereg_refunds_the_stored_deposit_not_the_current_parameter() {
    for (row, mk) in [
        (
            CONWAY10_V3,
            (|stored: u64| Certificate::ConwayStakeDeregistration {
                credential: witnessed_cred(),
                refund: Lovelace(stored),
            }) as fn(u64) -> Certificate,
        ),
        (BABBAGE_V2, |_| {
            Certificate::StakeDeregistration(witnessed_cred())
        }),
    ] {
        let kd = params(row).key_deposit.0;
        let stored = kd - 500_000;
        let prep = |l: &mut LedgerState| {
            let k = witnessed_cred().to_typed_hash32();
            l.certs.reward_accounts.insert(k, Lovelace(0));
            l.certs.stake_key_deposits.insert(k, stored);
        };
        let good = valid_key_tx(row, vec![mk(stored)], stored as i64);
        let (_, r) = apply_prepared(&good, row, prep);
        r.unwrap_or_else(|e| panic!("{row:?}: balanced with the stored deposit applies: {e}"));
        let bad = valid_key_tx(row, vec![mk(stored)], kd as i64);
        let (_, r) = apply_prepared(&bad, row, prep);
        assert!(
            r.expect_err("balanced with the parameter is refused")
                .contains("Value not conserved"),
            "{row:?}"
        );
    }
}

/// A second deregistration of a credential this transaction already deregistered
/// has no account to compare a refund with, so the refund-mismatch predicate does
/// not fire for it (only "not registered" does).
#[test]
fn a_second_dereg_of_a_stored_credential_raises_no_refund_mismatch() {
    let row = CONWAY10_V3;
    let kd = params(row).key_deposit.0;
    let dereg = |refund: u64| Certificate::ConwayStakeDeregistration {
        credential: witnessed_cred(),
        refund: Lovelace(refund),
    };
    let b = valid_key_tx(row, vec![dereg(kd), dereg(kd + 1)], 2 * kd as i64);
    let mut ledger = ledger_for(&b, row);
    let k = witnessed_cred().to_typed_hash32();
    ledger.certs.reward_accounts.insert(k, Lovelace(0));
    ledger.certs.stake_key_deposits.insert(k, kd);
    let errors = validate_transaction_with_context(
        &b.tx,
        &b.utxo_set(),
        &b.params,
        100,
        600,
        Some(&SlotConfig::preview()),
        ledger.mempool_validation_context(),
    )
    .expect_err("the second dereg is of an unregistered credential");
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ValidationError::StakeKeyNotRegisteredForDeregistration { .. }
        )),
        "{errors:?}"
    );
    assert!(
        !errors
            .iter()
            .any(|e| matches!(e, ValidationError::StakeDeregistrationRefundMismatch { .. })),
        "{errors:?}"
    );
}

/// #1514. Haskell keeps a registered account's deposit INSIDE the account
/// (`ConwayAccountState`, `Conway/State/Account.hs`), so `ConwayUnRegCert`
/// (`Conway/Rules/Deleg.hs` L243-268, cardano-ledger 95b369053fd3) always has
/// a deposit to compare the declared refund with. dugite keeps it in a second
/// map; a registered credential with no entry there used to skip the comparison,
/// so any declared refund was accepted. It is refused now, whatever the
/// declaration, both at block apply and by the mempool path.
#[test]
fn conway_dereg_of_a_registered_credential_with_no_deposit_entry_is_refused() {
    let row = CONWAY10_V3;
    let kd = params(row).key_deposit.0;
    let registered_without_deposit = |l: &mut LedgerState| {
        l.certs
            .reward_accounts
            .insert(witnessed_cred().to_typed_hash32(), Lovelace(0));
    };
    for declared in [0, kd, kd + 998_000_000] {
        // Balanced the way Phase 1 balances it: nothing is held, so nothing is refunded.
        let b = valid_key_tx(
            row,
            vec![Certificate::ConwayStakeDeregistration {
                credential: witnessed_cred(),
                refund: Lovelace(declared),
            }],
            0,
        );
        let (ledger, r) = apply_prepared(&b, row, registered_without_deposit);
        let e = r.expect_err(&format!("declared {declared}: refused"));
        assert!(
            e.contains("deregistration refund mismatch"),
            "declared {declared}: refused for the refund, got: {e}"
        );
        assert!(
            ledger.utxo.utxo_set.contains(&txin(0x11)),
            "declared {declared}: nothing consumed"
        );

        let mut ledger = ledger_for(&b, row);
        registered_without_deposit(&mut ledger);
        let errors = validate_transaction_with_context(
            &b.tx,
            &b.utxo_set(),
            &b.params,
            100,
            600,
            Some(&SlotConfig::preview()),
            ledger.mempool_validation_context(),
        )
        .expect_err("refused");
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::StakeDeregistrationRefundMismatch { expected: 0, .. }
            )),
            "declared {declared}: {errors:?}"
        );
    }
}

/// #1514. A legacy snapshot (registered credential, no deposit entry) loads with
/// the entry repaired to 0, Haskell's value for such an account; a dereg
/// declaring 0 then applies and any other declaration is refused.
#[test]
fn legacy_snapshot_with_a_missing_deposit_entry_repairs_to_zero_and_refunds_zero() {
    let row = CONWAY10_V3;
    let kd = params(row).key_deposit.0;
    let through_legacy_snapshot = |l: &mut LedgerState| {
        l.certs
            .reward_accounts
            .insert(witnessed_cred().to_typed_hash32(), Lovelace(0));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.snap");
        l.save_snapshot(&path).unwrap();
        *l = LedgerState::load_snapshot(&path).expect("the legacy snapshot loads");
    };
    let dereg = |refund: u64| {
        valid_key_tx(
            row,
            vec![Certificate::ConwayStakeDeregistration {
                credential: witnessed_cred(),
                refund: Lovelace(refund),
            }],
            0,
        )
    };
    let (ledger, r) = apply_prepared(&dereg(0), row, through_legacy_snapshot);
    r.unwrap_or_else(|e| panic!("refund 0 applies after the repair: {e}"));
    assert!(!ledger
        .certs
        .reward_accounts
        .contains_key(&witnessed_cred().to_typed_hash32()));
    let (_, r) = apply_prepared(&dereg(kd), row, through_legacy_snapshot);
    assert!(r
        .expect_err("a non-zero refund is refused")
        .contains("deregistration refund mismatch"));
}

// ---------------------------------------------------------------------------
// `ValidationTagMismatch` is block-fatal (#1188)
// ---------------------------------------------------------------------------
//
// cardano-ledger 95b369053fd3 (the node 11.2.x ledger):
//
// * `Babbage/Rules/Utxos.hs` L139-155 `expectScriptsToPass` (called by Conway's
//   `conwayEvalScriptsTxValid`, `Conway/Rules/Utxos.hs` L248): a `Fails` evaluation of an
//   `is_valid = true` transaction is `failBecause (ValidationTagMismatch (IsValid True)
//   (FailedUnexpectedly …))`.
// * `Babbage/Rules/Utxos.hs` L201-222 `babbageEvalScriptsTxInvalid`: a `Passes` evaluation of
//   an `is_valid = false` transaction is `failBecause (ValidationTagMismatch (IsValid False)
//   PassedUnexpectedly)`.
// * A `UTXOS` failure fails `UTXO`, `UTXOW` and `LEDGER`
//   (`Conway/Rules/Ledger.hs` L439-450 runs `UTXOW` for BOTH tags); `Shelley/Rules/Ledgers.hs`
//   L208-222 folds `LEDGER` over the block's transactions; `Alonzo/Rules/Bbody.hs` L207-213
//   embeds `LEDGERS`; `Shelley/API/Validation.hs` L151-154 `applyBlockEither` is `Left` on any
//   failure. So the block is refused.
// * The mempool (`Shelley/API/Mempool.hs` `applyTxWithFullValidation`) runs the same rules and
//   returns `Left ApplyTxError`: the transaction is rejected, the node goes on.
//
// dugite warned and trusted the tag at block apply, so a block producer could spend a
// script-locked UTxO with a script that fails (the second shape of #1288), or tag a passing
// script `is_valid = false` and take the collateral.

/// A transaction with a redeemer and collateral whose script passes or fails, tagged `is_valid`.
fn tagged(row: Row, purpose: Purpose, provision: Provision, is_valid: bool, fails: bool) -> Built {
    let mut b = build(row, purpose, provision, true, fails);
    b.tx.is_valid = is_valid;
    b
}

/// The purposes whose fixture passes Phase-1 against an empty certificate/governance state, so
/// that the tag is the only thing under test at block apply. (Cert, Vote and Propose need a
/// registered pool, DRep or committee: their Phase-2 verdicts go through the same code, and
/// the validator-level test below covers them.)
fn apply_matrix() -> Vec<(Row, Purpose)> {
    matrix()
        .into_iter()
        .filter(|(_, p)| matches!(p, Purpose::Spend | Purpose::Mint | Purpose::Reward))
        .collect()
}

const TAG_PROVISIONS: [Provision; 3] = [
    Provision::Witness,
    Provision::RefInput,
    Provision::SpentInput,
];

/// `is_valid = true` with a failing script: the block is refused for every purpose, every way
/// of providing the script, in Babbage and Conway. The script-locked UTxO survives and the
/// attacker's output does not exist.
#[test]
fn valid_tagged_tx_whose_script_fails_is_refused_by_apply_block() {
    for (row, purpose) in apply_matrix() {
        for provision in TAG_PROVISIONS {
            let label = format!("{row:?} {purpose:?} via {provision:?}");
            let b = tagged(row, purpose, provision, true, true);
            let (ledger, r) = apply_one(&b, row);
            let e = r.expect_err(&format!("{label}: the block must be refused"));
            assert!(
                e.contains("ValidationTagMismatch") && e.contains("FailedUnexpectedly"),
                "{label}: refused as ValidationTagMismatch FailedUnexpectedly: {e}"
            );
            assert!(
                ledger.utxo.utxo_set.contains(&b.spent),
                "{label}: the refused block consumes nothing"
            );
            assert!(
                !ledger.utxo.utxo_set.contains(&TransactionInput {
                    transaction_id: b.tx.hash,
                    index: 0,
                }),
                "{label}: the refused transaction produces nothing"
            );
        }
    }
}

/// `is_valid = false` with a passing script: the block is refused, and the collateral the
/// producer meant to take survives.
#[test]
fn invalid_tagged_tx_whose_script_passes_is_refused_by_apply_block() {
    for (row, purpose) in apply_matrix() {
        for provision in TAG_PROVISIONS {
            let label = format!("{row:?} {purpose:?} via {provision:?}");
            let b = tagged(row, purpose, provision, false, false);
            let collateral = b.tx.body.collateral[0].clone();
            let (ledger, r) = apply_one(&b, row);
            let e = r.expect_err(&format!("{label}: the block must be refused"));
            assert!(
                e.contains("ValidationTagMismatch") && e.contains("PassedUnexpectedly"),
                "{label}: refused as ValidationTagMismatch PassedUnexpectedly: {e}"
            );
            assert!(
                ledger.utxo.utxo_set.contains(&collateral),
                "{label}: the collateral is not consumed"
            );
            assert!(
                ledger.utxo.utxo_set.contains(&b.spent),
                "{label}: nothing else is consumed either"
            );
        }
    }
}

/// The two AGREEING pairs still apply: a passing script tagged valid spends its input, a
/// failing script tagged invalid consumes only the collateral.
#[test]
fn agreeing_tags_still_apply_under_validate_all() {
    for (row, purpose) in apply_matrix() {
        for provision in TAG_PROVISIONS {
            let label = format!("{row:?} {purpose:?} via {provision:?}");

            let good = tagged(row, purpose, provision, true, false);
            let (ledger, r) = apply_one(&good, row);
            r.unwrap_or_else(|e| panic!("{label}: valid + passing applies: {e}"));
            assert!(
                !ledger.utxo.utxo_set.contains(&good.spent),
                "{label}: the input is spent"
            );

            let bad = tagged(row, purpose, provision, false, true);
            let collateral = bad.tx.body.collateral[0].clone();
            let (ledger, r) = apply_one(&bad, row);
            r.unwrap_or_else(|e| panic!("{label}: invalid + failing applies: {e}"));
            assert!(
                !ledger.utxo.utxo_set.contains(&collateral),
                "{label}: the collateral is consumed"
            );
            assert!(
                ledger.utxo.utxo_set.contains(&bad.spent),
                "{label}: the regular input is not"
            );
        }
    }
}

/// The mempool path is unchanged: both mismatches are refused (the transaction is dropped,
/// the node goes on) and both agreeing pairs are admitted, for every purpose. This is the
/// Phase-2 half of the validator that `LedgerTxValidator` calls for N2C LocalTxSubmission and
/// N2N TxSubmission2 (`validate_transaction_with_context`).
#[test]
fn the_mempool_refuses_both_mismatches_and_admits_both_agreeing_pairs() {
    for (row, purpose) in matrix() {
        for provision in [Provision::RefInput, Provision::Witness] {
            let label = format!("{row:?} {purpose:?} via {provision:?}");
            for (is_valid, fails) in [(true, true), (false, false), (true, false), (false, true)] {
                let b = tagged(row, purpose, provision, is_valid, fails);
                let verdict = run(&b);
                if purpose == Purpose::Spend {
                    // The same verdict through the entry point the mempool calls, with a
                    // ledger state behind it.
                    let ledger = ledger_for(&b, row);
                    let with_context = validate_transaction_with_context(
                        &b.tx,
                        &b.utxo_set(),
                        &ledger.epochs.protocol_params,
                        100,
                        600,
                        Some(&SlotConfig::preview()),
                        ledger.mempool_validation_context(),
                    );
                    assert_eq!(
                        format!("{with_context:?}"),
                        format!("{verdict:?}"),
                        "{label}: is_valid={is_valid} fails={fails}: the contextual validator agrees"
                    );
                }
                match (is_valid, fails) {
                    (true, true) => {
                        let errors = verdict.expect_err(&label);
                        assert!(
                            errors
                                .iter()
                                .any(|e| matches!(e, ValidationError::ScriptFailed(_))),
                            "{label}: valid + failing is ScriptFailed: {errors:?}"
                        );
                    }
                    (false, false) => {
                        let errors = verdict.expect_err(&label);
                        assert!(
                            errors.iter().any(|e| matches!(
                                e,
                                ValidationError::IsValidTagMismatch {
                                    declared: false,
                                    evaluated: true
                                }
                            )),
                            "{label}: invalid + passing is IsValidTagMismatch: {errors:?}"
                        );
                    }
                    _ => {
                        verdict.unwrap_or_else(|e| {
                            panic!("{label}: is_valid={is_valid} fails={fails} is admitted: {e:?}")
                        });
                    }
                }
            }
        }
    }
}

/// A spending validator that ends in `last` after it built a nested value: 60
/// levels that each hold the one before twice, or (`endless`) one level after
/// the other until the budget is spent. A level is a `constr` in PlutusV3 and a
/// partly applied `chooseData` in PlutusV2.
fn nesting_script(lang: u8, endless: bool, last: Term) -> Vec<u8> {
    let var = |i: u64| Rc::new(Term::Var(i));
    let lam = |body: Term| Term::Lam(Rc::new(body));
    let app = |f: Term, a: Term| Term::App(Rc::new(f), Rc::new(a));
    let level = |copies: usize| {
        if lang == 3 {
            return Term::Constr {
                tag: 0,
                args: vec![var(1); copies],
            };
        }
        let data = Term::Const(Constant::Data(Rc::new(dugite_uplc::Data::I(0.into()))));
        let choose = Term::Builtin(dugite_uplc::term::BuiltinId::ChooseData);
        let partial = app(Term::Force(Rc::new(choose)), data);
        (0..copies).fold(partial, |f, _| Term::App(Rc::new(f), var(1)))
    };
    let unit = Term::Const(Constant::Unit);
    let nested = if endless {
        let step = lam(lam(app(Term::App(var(2), var(2)), level(1))));
        app(app(lam(Term::App(var(1), var(1))), step), unit)
    } else {
        (0..60).fold(unit, |inner, _| app(lam(level(2)), inner))
    };
    let body = app(lam(last), nested);
    let args = if lang == 3 { 1 } else { 3 };
    Program {
        version: Program::version_triple(1, u64::from(lang == 3), 0),
        term: (0..args).fold(body, |t, _| lam(t)),
    }
    .to_cbor()
    .expect("encode script")
}

/// Scripts whose values share their parts, or nest as deep as the budget
/// allows, get their verdict in the mempool and in a block, with both tags.
#[test]
fn scripts_that_nest_values_get_their_verdict_in_mempool_and_block() {
    let unit = || Term::Const(Constant::Unit);
    for row in [BABBAGE_V2, CONWAY9_V3, CONWAY10_V3] {
        for (endless, last, fails) in [
            (false, unit(), false),
            (false, Term::Error, true),
            (true, unit(), true), // out of budget
        ] {
            for is_valid in [true, false] {
                let label = format!("{row:?} endless={endless} fails={fails} valid={is_valid}");
                // Every step costs 1, so the redeemer's budget allows about
                // 100,000 levels.
                let mut p = params(row);
                p.cost_models.plutus_v2 = Some(vec![1; 175]);
                p.cost_models.plutus_v3 = Some(vec![1; 251]);
                let bytes = nesting_script(row.lang, endless, last.clone());
                let mut b =
                    build_with_script(row, Purpose::Spend, Provision::Witness, true, bytes, p);
                b.tx.is_valid = is_valid;
                let agrees = is_valid != fails;

                let ledger = ledger_for(&b, row);
                let mempool = validate_transaction_with_context(
                    &b.tx,
                    &b.utxo_set(),
                    &ledger.epochs.protocol_params,
                    100,
                    600,
                    Some(&SlotConfig::preview()),
                    ledger.mempool_validation_context(),
                );
                assert_eq!(mempool.is_ok(), agrees, "{label}: mempool: {mempool:?}");

                let (ledger, block) = apply_one(&b, row);
                assert_eq!(block.is_ok(), agrees, "{label}: block: {block:?}");
                if let Err(e) = block {
                    assert!(e.contains("ValidationTagMismatch"), "{label}: {e}");
                }
                let collateral = &b.tx.body.collateral[0];
                assert_eq!(
                    ledger.utxo.utxo_set.contains(collateral),
                    !(agrees && fails),
                    "{label}: only an agreeing invalid transaction consumes the collateral"
                );
            }
        }
    }
}

/// The survey switch, `DUGITE_PHASE1_COUNT_AND_CONTINUE=1`, applies a mismatching block as
/// tagged and counts it. The switch is read once per process, so the check runs in a child
/// process (`survey_switch_child`) started with the variable set.
#[test]
fn the_survey_switch_counts_and_applies_a_tag_mismatch() {
    let exe = std::env::current_exe().expect("test binary path");
    let out = std::process::Command::new(exe)
        .args([
            "--exact",
            "survey_switch_child",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("DUGITE_PHASE1_COUNT_AND_CONTINUE", "1")
        .output()
        .expect("run the child test");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success() && text.contains("1 passed"),
        "the child test must run and pass:\n{text}"
    );
}

/// Run by [`the_survey_switch_counts_and_applies_a_tag_mismatch`] only.
#[test]
#[ignore = "runs in a child process with DUGITE_PHASE1_COUNT_AND_CONTINUE=1"]
fn survey_switch_child() {
    use std::sync::atomic::Ordering;
    assert!(
        dugite_ledger::state::phase1_count_and_continue_enabled(),
        "the child is started with the switch set"
    );
    let counted = || dugite_ledger::state::PHASE2_TAG_MISMATCHES_COUNTED.load(Ordering::Relaxed);
    let mut expected = 0;
    // (is_valid, fails): both polarities.
    for (is_valid, fails) in [(true, true), (false, false)] {
        let b = tagged(
            CONWAY10_V3,
            Purpose::Spend,
            Provision::RefInput,
            is_valid,
            fails,
        );
        let (ledger, r) = apply_one(&b, CONWAY10_V3);
        r.unwrap_or_else(|e| panic!("is_valid={is_valid}: the switch applies the block: {e}"));
        expected += 1;
        assert_eq!(counted(), expected, "is_valid={is_valid}: counted once");
        // Applied as tagged: a valid tag spends the input, an invalid tag consumes only the
        // collateral.
        if is_valid {
            assert!(!ledger.utxo.utxo_set.contains(&b.spent));
        } else {
            assert!(ledger.utxo.utxo_set.contains(&b.spent));
            assert!(!ledger.utxo.utxo_set.contains(&b.tx.body.collateral[0]));
        }
    }
}

// ---------------------------------------------------------------------------
// The per-redeemer budget is the redeemer's declared ExUnits, whatever the environment
// ---------------------------------------------------------------------------
//
// cardano-ledger rev 95b369053fd3:
// * `Alonzo/Plutus/Evaluate.hs` L148-166: `scriptsWithContextFromLedgerTxInfoWithResult` takes
//   `(d, exUnits)` from the transaction's redeemer map and builds the `PlutusWithContext` with
//   THAT `exUnits` (`pwcExUnits`).
// * `Alonzo/Plutus/Evaluate.hs` L187-206: `evalPlutusScripts` runs `runPlutusScriptWithLogs` on
//   each one.
// * `libs/cardano-ledger-core/.../Plutus/Evaluate.hs` L383-393: `evaluatePlutusWithContext`
//   passes `transExUnits pwcExUnits` as the budget to `evaluatePlutusRunnable`.
// * `libs/cardano-ledger-core/.../Plutus/Language.hs` L568-569 (PlutusV3; L528-529 V1, L548-549
//   V2): `evaluatePlutusRunnable ... = PV3.evaluateScriptRestricting ... exBudget rs`, so a
//   script that needs more than its redeemer declares is halted and `Fails`.
// * `Alonzo/Rules/Utxos.hs` L175-183 and L210-215: for `is_valid = true`, `Fails` is
//   `ValidationTagMismatch ... FailedUnexpectedly`, which refuses the block.
//
// No switch lifts that budget. dugite's `DUGITE_PHASE2_UNCAPPED`, merely set in the process
// environment, raised it to the transaction-level maximum, so an over-budget script PASSED
// and the block was applied (#1220).

/// `b` with its one redeemer declaring `mem`/`steps`, and the `script_data_hash` recomputed.
fn with_declared_budget(mut b: Built, row: Row, mem: u64, steps: u64) -> Built {
    b.tx.witness_set.redeemers[0].ex_units = ExUnits { mem, steps };
    b.tx.body.script_data_hash = Some(dugite_serialization::compute_script_data_hash(
        &b.tx.witness_set.redeemers,
        &[],
        &b.params.cost_models,
        false,
        row.lang == 2,
        row.lang == 3,
        None,
        None,
        row.pv >= 9,
    ));
    b
}

/// The checks shared by the in-process test and the child process with the old switch set: a
/// passing script whose redeemer declares one CPU step and one memory unit runs out of budget,
/// so its `is_valid = true` block is refused as `FailedUnexpectedly` with the script-locked UTxO
/// intact, and its `is_valid = false` twin applies and consumes the collateral. The same
/// transaction with an ample declaration applies (control).
fn assert_the_declared_budget_decides() {
    for row in [BABBAGE_V2, CONWAY10_V3] {
        let label = format!("{row:?}");

        let ample = tagged(row, Purpose::Spend, Provision::Witness, true, false);
        let (ledger, r) = apply_one(&ample, row);
        r.unwrap_or_else(|e| panic!("{label}: control, an ample budget applies: {e}"));
        assert!(!ledger.utxo.utxo_set.contains(&ample.spent), "{label}");

        let short = with_declared_budget(
            tagged(row, Purpose::Spend, Provision::Witness, true, false),
            row,
            1,
            1,
        );
        let (ledger, r) = apply_one(&short, row);
        let e = r.expect_err(&format!(
            "{label}: a script over its declared budget fails, so is_valid = true is refused"
        ));
        assert!(
            e.contains("ValidationTagMismatch") && e.contains("FailedUnexpectedly"),
            "{label}: {e}"
        );
        assert!(ledger.utxo.utxo_set.contains(&short.spent), "{label}");

        let mut short_invalid = with_declared_budget(
            tagged(row, Purpose::Spend, Provision::Witness, false, false),
            row,
            1,
            1,
        );
        short_invalid.tx.is_valid = false;
        let (ledger, r) = apply_one(&short_invalid, row);
        r.unwrap_or_else(|e| {
            panic!("{label}: is_valid = false agrees with the over-budget failure: {e}")
        });
        assert!(
            ledger.utxo.utxo_set.contains(&short_invalid.spent),
            "{label}: the script input is not spent"
        );
        assert!(
            !ledger
                .utxo
                .utxo_set
                .contains(&short_invalid.tx.body.collateral[0]),
            "{label}: the collateral is consumed"
        );
    }
}

/// `apply_block(ValidateAll)` evaluates each script within its redeemer's declared ExUnits.
#[test]
fn a_script_over_its_declared_budget_fails_at_block_apply() {
    assert_the_declared_budget_decides();
}

/// The same verdicts with `DUGITE_PHASE2_UNCAPPED` set, in a child process (the environment is
/// process-global and other tests in this binary run concurrently).
#[test]
fn the_declared_budget_decides_with_the_old_uncapped_switch_set() {
    let exe = std::env::current_exe().expect("test binary path");
    let out = std::process::Command::new(exe)
        .args([
            "--exact",
            "uncapped_switch_child",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("DUGITE_PHASE2_UNCAPPED", "1")
        .output()
        .expect("run the child test");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success() && text.contains("1 passed"),
        "the child test must run and pass:\n{text}"
    );
}

/// Run by [`the_declared_budget_decides_with_the_old_uncapped_switch_set`] only.
#[test]
#[ignore = "runs in a child process with DUGITE_PHASE2_UNCAPPED=1"]
fn uncapped_switch_child() {
    assert_eq!(
        std::env::var("DUGITE_PHASE2_UNCAPPED").as_deref(),
        Ok("1"),
        "the child is started with the old switch set"
    );
    assert_the_declared_budget_decides();
}

/// The bulk-sync path the node uses (`apply_block_defer_phase2`, then a pooled Plutus
/// evaluation, then `apply_phase2_outcomes`) reaches the same verdict as the inline path:
/// the state is applied first and the drain refuses the block, which the node then rolls back
/// (`flush_pending_phase2`).
#[cfg(feature = "parallel-verification")]
#[test]
fn the_deferred_pooled_path_refuses_both_mismatches_and_accepts_the_agreeing_pairs() {
    for (row, purpose) in apply_matrix() {
        for (is_valid, fails) in [(true, true), (false, false), (true, false), (false, true)] {
            let label = format!("{row:?} {purpose:?} is_valid={is_valid} fails={fails}");
            let b = tagged(row, purpose, Provision::RefInput, is_valid, fails);
            let mut ledger = ledger_for(&b, row);
            let block = block_of(b.tx.clone(), row.era, row.pv);
            let items = ledger
                .apply_block_defer_phase2(&block, BlockValidationMode::ValidateAll)
                .unwrap_or_else(|e| panic!("{label}: the state applies, Plutus is deferred: {e}"));
            assert_eq!(items.len(), 1, "{label}: one work item captured");
            let outcomes = dugite_ledger::plutus::run_phase2_parallel_pooled(vec![items]).remove(0);
            let verdict = dugite_ledger::state::apply_phase2_outcomes(&block, outcomes);
            if is_valid == fails {
                // valid + failing, invalid + passing.
                let e = format!("{:?}", verdict.expect_err(&label));
                let name = if is_valid {
                    "FailedUnexpectedly"
                } else {
                    "PassedUnexpectedly"
                };
                assert!(
                    e.contains("ValidationTagMismatch") && e.contains(name),
                    "{label}: {e}"
                );
            } else {
                verdict.unwrap_or_else(|e| panic!("{label}: agreeing pair is accepted: {e}"));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The "could not complete" WARN is for an evaluation that did not finish
// ---------------------------------------------------------------------------

/// The WARN-and-above lines `f` emits on this thread.
fn warnings_during<R>(f: impl FnOnce() -> R) -> (R, String) {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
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
    let buf = Arc::new(Mutex::new(Vec::new()));
    let sub = tracing_subscriber::fmt()
        .with_writer(Sink(buf.clone()))
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .finish();
    test_log::keep_callsites_live();
    let r = tracing::subscriber::with_default(sub, f);
    let text = String::from_utf8_lossy(&buf.lock().unwrap()).into_owned();
    (r, text)
}

/// An `is_valid = false` transaction whose script fails as the tag says: the
/// evaluation completed and AGREES with the chain, so block apply must not log
/// that it "could not complete". It did on every such transaction of a replay,
/// which also hid the evaluations that genuinely could not finish.
#[test]
fn an_invalid_tx_whose_script_fails_as_tagged_logs_no_could_not_complete_warning() {
    for (row, purpose) in apply_matrix() {
        for provision in TAG_PROVISIONS {
            let label = format!("{row:?} {purpose:?} via {provision:?}");
            let b = tagged(row, purpose, provision, false, true);
            let (result, warnings) = warnings_during(|| apply_one(&b, row));
            let (ledger, verdict) = result;
            verdict.unwrap_or_else(|e| panic!("{label}: the agreeing block applies: {e}"));
            // Applied as tagged: only the collateral is consumed.
            assert!(
                !ledger.utxo.utxo_set.contains(&b.tx.body.collateral[0]),
                "{label}: collateral consumed"
            );
            assert!(
                !warnings.contains("could not complete"),
                "{label}: a completed, agreeing evaluation is not 'could not complete':\n{warnings}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Nothing to evaluate after a Phase-1 failure: only the Phase-1 failure
// ---------------------------------------------------------------------------
//
// UTXOS runs its `is_valid = false` branch under `whenFailureFree`
// (cardano-ledger 95b369053fd3 `Babbage/Rules/Utxos.hs` L208-215), and
// small-steps skips an `IfFailureFree` clause once any failure is recorded, a
// sub-rule inheriting its parent's failing state (`Extended.hs` L711-714,
// L725-727). An unknown input is `BadInputsUTxO` (`Babbage/Rules/Utxo.hs`
// L388-390, over spending, collateral and reference inputs alike), recorded by
// UTXO before it calls UTXOS, so the transaction raises that failure and no
// `PassedUnexpectedly`.
//
// The unknown input here is a spending input: dugite checks a collateral
// input's existence only when the transaction carries redeemers, which is a
// separate divergence from `BadInputsUTxO`.

/// A key-only `is_valid = false` transaction that also spends an input which
/// is not in the UTxO. The missing input adds nothing to the consumed side, so
/// the transaction still balances and the bad input is its only Phase-1 failure.
fn nothing_to_evaluate_with_unknown_input(row: Row) -> Built {
    let mut b = plain_invalid(row);
    b.tx.body.inputs.push(txin(0x77));
    assert!(b.tx.witness_set.redeemers.is_empty());
    b
}

/// (1) Mempool admission: exactly the Phase-1 failure.
#[test]
fn nothing_to_evaluate_after_a_phase1_failure_raises_only_it_in_the_mempool() {
    for row in NOTHING_ROWS {
        let b = nothing_to_evaluate_with_unknown_input(row);
        let ledger = ledger_for(&b, row);
        let errors = validate_transaction_with_context(
            &b.tx,
            &b.utxo_set(),
            &b.params,
            100,
            600,
            Some(&SlotConfig::preview()),
            ledger.mempool_validation_context(),
        )
        .expect_err(&format!("{row:?}: the mempool refuses"));
        assert_eq!(
            format!("{errors:?}"),
            format!(
                "{:?}",
                vec![ValidationError::BadInputsUTxO(vec![txin(0x77)])]
            ),
            "{row:?}: only the Phase-1 failure, no PassedUnexpectedly"
        );
    }
}

/// (2) Block apply under `ValidateAll`: the block is refused with only the
/// Phase-1 failure.
#[test]
fn nothing_to_evaluate_after_a_phase1_failure_raises_only_it_in_apply_block() {
    for row in NOTHING_ROWS {
        let b = nothing_to_evaluate_with_unknown_input(row);
        let (ledger, r) = apply_one(&b, row);
        let e = r.expect_err(&format!("{row:?}: the block is refused"));
        let phase1 = ValidationError::BadInputsUTxO(vec![txin(0x77)]).to_string();
        assert!(
            e.contains(&format!("errors: {phase1:?}")),
            "{row:?}: the block error carries exactly the Phase-1 failure: {e}"
        );
        assert!(
            !e.contains("PassedUnexpectedly"),
            "{row:?}: no PassedUnexpectedly after a Phase-1 failure: {e}"
        );
        assert!(ledger.utxo.utxo_set.contains(&b.spent), "{row:?}");
    }
}

/// (3) Control: the Phase-1-clean twin (no collateral) still raises
/// `PassedUnexpectedly`, and only that, on both paths.
#[test]
fn nothing_to_evaluate_without_a_phase1_failure_still_raises_passed_unexpectedly() {
    for row in NOTHING_ROWS {
        let b = plain_invalid(row);
        assert!(b.tx.witness_set.redeemers.is_empty());
        let ledger = ledger_for(&b, row);
        let errors = validate_transaction_with_context(
            &b.tx,
            &b.utxo_set(),
            &b.params,
            100,
            600,
            Some(&SlotConfig::preview()),
            ledger.mempool_validation_context(),
        )
        .expect_err(&format!("{row:?}: the mempool refuses"));
        assert_eq!(
            format!("{errors:?}"),
            format!("{:?}", vec![ValidationError::InvalidTxHasNothingToEvaluate]),
            "{row:?}: exactly PassedUnexpectedly"
        );
        let (_, r) = apply_one(&b, row);
        let e = r.expect_err(&format!("{row:?}: the block is refused"));
        assert!(e.contains("PassedUnexpectedly"), "{row:?}: {e}");
    }
}

/// The genesis-delegate key that `with_failed_mir_quorum` registers and that no
/// transaction here signs with.
const UNSIGNING_DELEGATE: [u8; 28] = [0xB2; 28];

/// Add a MIR certificate to `b`, which no genesis delegate signs.
fn with_failed_mir_quorum(b: &mut Built) {
    use dugite_primitives::transaction::{MIRSource, MIRTarget};
    b.tx.body.certificates = vec![Certificate::MoveInstantaneousRewards {
        source: MIRSource::Reserves,
        target: MIRTarget::OtherAccountingPot(1_000),
    }];
}

/// Mempool admission with one genesis delegate registered and a quorum of 1.
fn mempool_with_mir_quorum(b: &Built, row: Row) -> Result<(), Vec<ValidationError>> {
    let ledger = ledger_for(b, row);
    let ctx = ledger
        .mempool_validation_context()
        .with_genesis_delegate_keys(std::collections::HashSet::from([Hash28::from_bytes(
            UNSIGNING_DELEGATE,
        )]))
        .with_update_quorum(1);
    validate_transaction_with_context(
        &b.tx,
        &b.utxo_set(),
        &b.params,
        100,
        600,
        Some(&SlotConfig::preview()),
        ctx,
    )
}

/// `apply_block(ValidateAll)` with the same genesis delegate and quorum in the
/// ledger state.
fn apply_with_mir_quorum(b: &Built, row: Row) -> (LedgerState, Result<(), String>) {
    let mut ledger = ledger_for(b, row);
    ledger.genesis_delegates.insert(
        Hash28::from_bytes([0xA0; 28]),
        (Hash28::from_bytes(UNSIGNING_DELEGATE), Hash32::ZERO),
    );
    ledger.update_quorum = 1;
    let r = ledger
        .apply_block(
            &block_of(b.tx.clone(), row.era, row.pv),
            BlockValidationMode::ValidateAll,
        )
        .map_err(|e| format!("{e:?}"));
    (ledger, r)
}

/// Assert that both paths refuse `b` with exactly the MIR quorum failure.
fn assert_only_the_mir_quorum_failure(label: &str, b: &Built, row: Row) {
    let errors = mempool_with_mir_quorum(b, row).expect_err(&format!("{label}: mempool refuses"));
    assert!(
        matches!(
            errors.as_slice(),
            [ValidationError::MIRInsufficientGenesisSigs {
                present: 0,
                required: 1,
                ..
            }]
        ),
        "{label}: mempool raises only the MIR quorum failure: {errors:?}"
    );
    let (ledger, r) = apply_with_mir_quorum(b, row);
    let e = r.expect_err(&format!("{label}: the block is refused"));
    let only = format!("errors: {:?}", errors[0].to_string());
    assert!(
        e.contains(&only),
        "{label}: the block error carries exactly the MIR quorum failure: {e}"
    );
    assert!(!e.contains("PassedUnexpectedly"), "{label}: {e}");
    assert!(ledger.utxo.utxo_set.contains(&b.spent), "{label}");
}

/// (4) A UTXOW failure recorded before UTXO is called also suppresses it: an
/// `is_valid = false` transaction with no redeemers, a MIR certificate and too
/// few genesis-delegate signatures (`validateMIRInsufficientGenesisSigs`, run
/// before UTXO: cardano-ledger 95b369053fd3 Alonzo `Rules/Utxow.hs` L370-371
/// before L386; Babbage `babbageUtxowMirTransition` L310-320 before
/// `babbageUtxowTransition`, L439, whose UTXO call is L406) raises only that
/// failure, in the mempool and under `apply_block(ValidateAll)`.
#[test]
fn nothing_to_evaluate_after_a_mir_quorum_failure_raises_only_it() {
    for row in [BABBAGE_V2, ALONZO_V2] {
        let mut b = plain_invalid(row);
        with_failed_mir_quorum(&mut b);
        assert_only_the_mir_quorum_failure(&format!("{row:?}"), &b, row);
    }
}

/// (5) The same for an `is_valid = false` transaction whose Plutus script
/// PASSES: UTXOS's `whenFailureFree` (`Babbage/Rules/Utxos.hs` L208-215) skips
/// the evaluation, so there is no `ValidationTagMismatch PassedUnexpectedly`
/// after the quorum failure.
#[test]
fn a_passing_script_after_a_mir_quorum_failure_raises_only_it() {
    let row = BABBAGE_V2;
    let mut b = build(row, Purpose::Spend, Provision::Witness, true, false);
    b.tx.is_valid = false;
    assert!(!b.tx.witness_set.redeemers.is_empty());
    with_failed_mir_quorum(&mut b);
    assert_only_the_mir_quorum_failure(&format!("{row:?} passing script"), &b, row);
}
