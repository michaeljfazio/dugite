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
    let p = params(row);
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
        (Purpose::Spend, ValidationError::MissingSpendRedeemer { index: 0 }) => true,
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
            prev_nonce: None,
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
        assert_eq!(
            format!("{:?}", errors),
            format!(
                "{:?}",
                vec![ValidationError::MissingSpendRedeemer { index: 0 }]
            ),
            "{row:?} {provision:?}: exactly the missing Spend redeemer"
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
