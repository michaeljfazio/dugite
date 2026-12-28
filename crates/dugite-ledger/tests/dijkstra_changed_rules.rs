//! What Dijkstra changes for a transaction that Conway could already hold, each case with
//! Conway's verdict beside it.
//!
//! Every transaction is judged as the mempool judges it and as a transaction of a block, by both
//! eras, and the two ways have to agree. The cases marked "Imp" are those of the ledger's own
//! tests (cardano-ledger 12.0.1, `eras/dijkstra/impl/testlib/Test/Cardano/Ledger/Dijkstra/Imp`).

use dugite_crypto::keys::PaymentSigningKey;
use dugite_ledger::eras::dijkstra_unjudged::runs_unjudged_script;
use dugite_ledger::state::{
    BlockValidationMode, DRepRegistration, LedgerError, LedgerState, PoolRegistration,
};
use dugite_ledger::validation::validate_transaction_with_context;
use dugite_primitives::address::{Address, EnterpriseAddress, PointerAddress};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::{Credential, Pointer};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, blake2b_224_tagged, Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::*;
use dugite_primitives::value::{AssetName, Lovelace, Value};
use dugite_uplc::term::{Constant, Term};
use dugite_uplc::Program;
use std::rc::Rc;
use std::sync::Arc;

const ADA: u64 = 1_000_000;
const FEE: u64 = 2 * ADA;
const FUNDS: u64 = 1_000 * ADA;
const BALANCE: u64 = 100 * ADA;

/// The keys: the payer of every transaction, and those the cases are about.
const PAYER: u8 = 1;
const STAKER: u8 = 2;
const OPERATOR: u8 = 3;
const OWNER: u8 = 4;

const FUND: u8 = 0x10;
const COLLATERAL: u8 = 0x11;
const LOCKED: u8 = 0x12;
const READ: u8 = 0x13;

fn key(seed: u8) -> PaymentSigningKey {
    PaymentSigningKey::from_bytes(&[seed; 32]).unwrap()
}

fn key_hash(seed: u8) -> Hash28 {
    key(seed).verification_key().hash()
}

fn key_cred(seed: u8) -> Credential {
    Credential::VerificationKey(key_hash(seed))
}

/// The account of a key, on `network` (1: the node's).
fn account(seed: u8, network: u8) -> Vec<u8> {
    [&[0xE0 | network][..], key_hash(seed).as_bytes()].concat()
}

fn txin(tag: u8) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([tag; 32]),
        index: 0,
    }
}

fn output(payment: Credential, lovelace: u64) -> TransactionOutput {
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

fn pointer_output(lovelace: u64) -> TransactionOutput {
    let mut output = output(key_cred(PAYER), lovelace);
    output.address = Address::Pointer(PointerAddress {
        network: NetworkId::Mainnet,
        payment: key_cred(PAYER),
        pointer: Pointer {
            slot: 1,
            tx_index: 0,
            cert_index: 0,
        },
    });
    output
}

fn with_script(mut output: TransactionOutput, script: ScriptRef) -> TransactionOutput {
    output.script_ref = Some(script);
    output
}

/// A PlutusV3 script that succeeds or fails, whatever it is given.
fn v3(succeeds: bool) -> Vec<u8> {
    let unit = Term::Const(Constant::Unit);
    let term = if succeeds {
        Term::Lam(Rc::new(unit))
    } else {
        Term::Error
    };
    let version = Program::version_triple(1, 1, 0);
    Program { version, term }.to_cbor().unwrap()
}

fn v3_hash(succeeds: bool) -> Hash28 {
    blake2b_224_tagged(3, &v3(succeeds))
}

fn native(holds: bool) -> NativeScript {
    if holds {
        NativeScript::ScriptAll(vec![])
    } else {
        NativeScript::ScriptAny(vec![])
    }
}

fn native_hash(holds: bool) -> Hash28 {
    let bytes = dugite_serialization::encode_native_script(&native(holds));
    blake2b_224(&[&[0u8][..], &bytes].concat())
}

/// A ledger and a transaction that it takes.
struct World {
    ledger: LedgerState,
    tx: Transaction,
    /// Who signs, besides the payer.
    signers: Vec<u8>,
    /// Whether the last output takes what the transaction does not account for.
    balanced: bool,
    v3_runs: bool,
}

impl World {
    fn new(era: Era) -> Self {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 11;
        params.min_fee_ref_script_cost_per_byte = Rational {
            numerator: 0,
            denominator: 1,
        };
        params.cost_models = CostModels {
            plutus_v3: Some(vec![100; 251]),
            ..Default::default()
        };
        if era == Era::Dijkstra {
            params.protocol_version_major = 12;
            let genesis = dugite_primitives::genesis::DijkstraGenesis::shipped_for_tests();
            params.dijkstra = Some(genesis.pparams);
        }
        let mut ledger = LedgerState::new(params);
        ledger.era = era;
        ledger.epoch_length = 100;
        ledger.node_network = Some(NetworkId::Mainnet);
        ledger.epochs.treasury = Lovelace(77 * ADA);
        let utxo = &mut ledger.utxo.utxo_set;
        utxo.insert(txin(FUND), output(key_cred(PAYER), FUNDS));
        utxo.insert(txin(COLLATERAL), output(key_cred(PAYER), 10 * ADA));

        let tx = Transaction {
            era,
            hash: Hash32::from_bytes([0xC0; 32]),
            body: TransactionBody {
                inputs: vec![txin(FUND)],
                outputs: vec![output(key_cred(PAYER), 0)],
                fee: Lovelace(FEE),
                ..Default::default()
            },
            witness_set: Default::default(),
            is_valid: true,
            auxiliary_data: None,
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        };
        World {
            ledger,
            tx,
            signers: vec![],
            balanced: true,
            v3_runs: false,
        }
    }

    fn body(&mut self) -> &mut TransactionBody {
        &mut self.tx.body
    }

    fn params(&mut self) -> &mut ProtocolParameters {
        &mut self.ledger.epochs.protocol_params
    }

    /// STAKER's account, with [`BALANCE`] on it.
    fn staker(&mut self, delegates_to_a_drep: bool) {
        let key = key_cred(STAKER).to_typed_hash32();
        let certs = &mut self.ledger.certs;
        certs.reward_accounts.insert(key, Lovelace(BALANCE));
        certs.stake_key_deposits.insert(key, 2 * ADA);
        if delegates_to_a_drep {
            let gov = Arc::make_mut(&mut self.ledger.gov.governance);
            gov.vote_delegations.insert(key, DRep::Abstain);
        }
    }

    fn withdraw(&mut self, amount: u64) {
        let of = account(STAKER, 1);
        self.body().withdrawals.insert(of, Lovelace(amount));
        self.signers.push(STAKER);
    }

    fn deregister(&mut self) {
        let certificate = Certificate::ConwayStakeDeregistration {
            credential: key_cred(STAKER),
            refund: Lovelace(2 * ADA),
        };
        self.body().certificates.push(certificate);
        self.signers.push(STAKER);
    }

    /// Mint a token under a PlutusV3 script of the witness set.
    fn mint_with_v3(&mut self, succeeds: bool) {
        self.tx.witness_set.plutus_v3_scripts.push(v3(succeeds));
        self.mint(v3_hash(succeeds));
        self.redeem(RedeemerTag::Mint);
    }

    fn mint(&mut self, policy: Hash28) {
        let name = AssetName(b"T".to_vec());
        let body = self.body();
        body.mint.entry(policy).or_default().insert(name.clone(), 1);
        let assets = &mut body.outputs[0].value.multi_asset;
        assets.entry(policy).or_default().insert(name, 1);
    }

    fn redeem(&mut self, tag: RedeemerTag) {
        self.v3_runs = true;
        self.body().collateral = vec![txin(COLLATERAL)];
        self.tx.witness_set.redeemers.push(Redeemer {
            tag,
            index: 0,
            data: PlutusData::Integer(0.into()),
            ex_units: ExUnits {
                mem: 1_000_000,
                steps: 500_000_000,
            },
        });
    }

    /// The transaction runs a script that fails, and says so.
    fn phase_2_invalid(&mut self) {
        self.mint_with_v3(false);
        self.tx.is_valid = false;
    }

    /// Also spend an output that `script` locks.
    fn spend_locked_by(&mut self, script: Hash28) {
        let mut locked = output(Credential::Script(script), 50 * ADA);
        locked.datum = OutputDatum::InlineDatum {
            data: PlutusData::Integer(0.into()),
            raw_cbor: None,
        };
        // The first input in order.
        let mut input = txin(LOCKED);
        input.transaction_id = Hash32::from_bytes([1; 32]);
        self.ledger.utxo.utxo_set.insert(input.clone(), locked);
        self.body().inputs.push(input);
    }

    fn create_with(&mut self, script: ScriptRef) {
        let created = with_script(output(key_cred(PAYER), 20 * ADA), script);
        self.body().outputs.push(created);
    }

    fn return_collateral_with(&mut self, script: ScriptRef) {
        let returned = with_script(output(key_cred(PAYER), 2 * ADA), script);
        self.body().collateral_return = Some(returned);
    }

    fn read(&mut self, script: ScriptRef) {
        let read = with_script(output(key_cred(PAYER), 2 * ADA), script);
        self.ledger.utxo.utxo_set.insert(txin(READ), read);
        self.body().reference_inputs = vec![txin(READ)];
    }

    /// OPERATOR's pool is registered with [`pool`]'s parameters.
    fn registered_pool(&mut self) {
        let registered = registration(&pool());
        let certs = &mut self.ledger.certs;
        certs.vrf_key_hashes.insert(registered.vrf_keyhash, 1);
        Arc::make_mut(&mut certs.pool_params).insert(key_hash(OPERATOR), registered);
    }

    fn pending(&mut self, waiting: PoolParams) {
        let certs = &mut self.ledger.certs;
        certs
            .future_pool_params
            .insert(waiting.operator, registration(&waiting));
    }

    fn register(&mut self, pool: PoolParams) {
        self.body()
            .certificates
            .push(Certificate::PoolRegistration(pool));
        self.signers.push(OPERATOR);
    }

    /// Balance, hash and sign.
    fn finish(&mut self) {
        let body = &mut self.tx.body;
        if self.balanced {
            let utxo = &self.ledger.utxo.utxo_set;
            let spent = |i| utxo.lookup(i).map_or(0, |o| o.value.coin.0);
            let certs = body.certificates.iter();
            let refunds =
                certs.filter(|c| matches!(c, Certificate::ConwayStakeDeregistration { .. }));
            let new_pool = |c: &&Certificate| matches!(c, Certificate::PoolRegistration(p) if !self.ledger.certs.pool_params.contains_key(&p.operator));
            let pools = body.certificates.iter().filter(new_pool).count() as u64;
            let deposits = pools * self.ledger.epochs.protocol_params.pool_deposit.0;
            let consumed = body.inputs.iter().map(spent).sum::<u64>()
                + body.withdrawals.values().map(|w| w.0).sum::<u64>()
                + refunds.count() as u64 * 2 * ADA;
            let others: u64 = body.outputs[1..].iter().map(|o| o.value.coin.0).sum();
            body.outputs[0].value.coin = Lovelace(consumed - others - deposits - body.fee.0);
        }
        let wits = &mut self.tx.witness_set;
        if self.v3_runs {
            let models = &self.ledger.epochs.protocol_params.cost_models;
            let hash = dugite_serialization::compute_script_data_hash(
                &wits.redeemers,
                &[],
                models,
                false,
                false,
                true,
                None,
                None,
                true,
            );
            body.script_data_hash = Some(hash);
        }
        self.signers.push(PAYER);
        self.signers.sort_unstable();
        self.signers.dedup();
        let sign = |seed: &u8| VKeyWitness {
            vkey: key(*seed).verification_key().to_bytes().to_vec(),
            signature: key(*seed).sign(self.tx.hash.as_bytes()),
        };
        wits.vkey_witnesses = self.signers.iter().map(sign).collect();
    }

    fn mempool(&self) -> Result<(), String> {
        validate_transaction_with_context(
            &self.tx,
            &self.ledger.utxo.utxo_set,
            &self.ledger.epochs.protocol_params,
            1,
            600,
            Some(&self.ledger.slot_config),
            self.ledger.mempool_validation_context(),
        )
        .map_err(|e| e.iter().map(|e| format!("{e}; ")).collect())
    }

    fn block(&mut self) -> Result<(), LedgerError> {
        let block = block_of(vec![self.tx.clone()]);
        let mode = BlockValidationMode::ValidateAll;
        self.ledger.apply_block(&block, mode).map(|_| ())
    }

    /// What STAKER's account holds.
    fn balance(&self) -> Option<u64> {
        let key = key_cred(STAKER).to_typed_hash32();
        self.ledger.certs.reward_accounts.get(&key).map(|b| b.0)
    }
}

fn block_of(transactions: Vec<Transaction>) -> Block {
    let era = transactions[0].era;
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
                major: if era == Era::Dijkstra { 12 } else { 11 },
                minor: 0,
            },
            kes_signature: vec![],
        },
        transactions,
        era,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

/// The parameters OPERATOR's pool has in every case that has one.
fn pool() -> PoolParams {
    PoolParams {
        operator: key_hash(OPERATOR),
        vrf_keyhash: Hash32::from_bytes([0x70; 32]),
        pledge: Lovelace(ADA),
        cost: Lovelace(500 * ADA),
        margin: Rational {
            numerator: 1,
            denominator: 20,
        },
        reward_account: account(OWNER, 1),
        pool_owners: vec![key_hash(OWNER)],
        relays: vec![],
        pool_metadata: None,
        bls_key: None,
    }
}

fn costlier() -> PoolParams {
    PoolParams {
        cost: Lovelace(501 * ADA),
        ..pool()
    }
}

fn registration(p: &PoolParams) -> PoolRegistration {
    PoolRegistration {
        pool_id: p.operator,
        vrf_keyhash: p.vrf_keyhash,
        pledge: p.pledge,
        cost: p.cost,
        margin_numerator: p.margin.numerator,
        margin_denominator: p.margin.denominator,
        reward_account: p.reward_account.clone(),
        owners: p.pool_owners.clone(),
        relays: p.relays.clone(),
        metadata_url: None,
        metadata_hash: None,
        bls_key: None,
    }
}

const OK: &str = "";

/// `edit` the transaction and its ledger, and have both eras judge it. `conway` and `dijkstra`
/// are a part of the refusal, or [`OK`]. Returns Dijkstra's world after the block.
fn judge(case: &str, conway: &str, dijkstra: &str, edit: impl Fn(&mut World)) -> World {
    let judge = |era: Era, want: &str| {
        let mut world = World::new(era);
        edit(&mut world);
        world.finish();
        let mempool = world.mempool();
        let block = world.block().map_err(|e| format!("{e:?}"));
        for (way, verdict) in [("mempool", mempool), ("block", block)] {
            match verdict {
                Ok(()) => assert!(want == OK, "{case}, {era:?}, {way}: accepted"),
                Err(e) => assert!(
                    want != OK && e.contains(want),
                    "{case}, {era:?}, {way}: {e}, not {want:?}"
                ),
            }
        }
        world
    };
    judge(Era::Conway, conway);
    judge(Era::Dijkstra, dijkstra)
}

// ---------------------------------------------------------------------------
// Withdrawals: Rules/Entities.hs:291-313, L345-410; Rules/Ledger.hs:553
// ---------------------------------------------------------------------------

const INCOMPLETE: &str = "ConwayIncompleteWithdrawals";
const MISSING: &str = "ConwayWithdrawalsMissingAccounts";
const NO_DREP: &str = "WdrlNotDelegatedToDRep";

#[test]
fn a_withdrawal_needs_no_drep() {
    let after = judge("the whole balance, no DRep", NO_DREP, OK, |w| {
        w.staker(false);
        w.withdraw(BALANCE);
    });
    assert_eq!(after.balance(), Some(0));
    judge("the whole balance", OK, OK, |w| {
        w.staker(true);
        w.withdraw(BALANCE);
    });
}

/// Imp: Entities "Partial withdrawals", "Individual withdrawal exceeds account balance",
/// "Withdrawals from an unregistered staking address".
#[test]
fn a_withdrawal_takes_any_amount_the_account_holds() {
    for amount in [0, 1, BALANCE - 1] {
        let after = judge("a part", INCOMPLETE, OK, |w| {
            w.staker(true);
            w.withdraw(amount);
        });
        assert_eq!(after.balance(), Some(BALANCE - amount));
    }
    let exceeds = "WithdrawalsExceedAccountBalance";
    let after = judge("one lovelace too many", INCOMPLETE, exceeds, |w| {
        w.staker(true);
        w.withdraw(BALANCE + 1);
    });
    assert_eq!(after.balance(), Some(BALANCE));
    for amount in [0, 1] {
        judge("no account", MISSING, MISSING, |w| w.withdraw(amount));
    }
}

/// Imp: Entities "Partial withdrawals" and "Withdraws zero", in legacy mode.
#[test]
fn with_a_plutus_v1_to_v3_script_a_withdrawal_takes_all_or_nothing() {
    for (amount, conway, dijkstra) in [
        (0, INCOMPLETE, OK),
        (1, INCOMPLETE, INCOMPLETE),
        (BALANCE - 1, INCOMPLETE, INCOMPLETE),
        (BALANCE, OK, OK),
        (BALANCE + 1, INCOMPLETE, INCOMPLETE),
    ] {
        judge("legacy mode", conway, dijkstra, |w| {
            w.staker(true);
            w.withdraw(amount);
            w.mint_with_v3(true);
        });
    }
    judge("legacy mode, no account", MISSING, MISSING, |w| {
        w.withdraw(1);
        w.mint_with_v3(true);
    });
    // The mode asks for a script that is needed, and of an old language.
    judge("a V3 script nobody needs", INCOMPLETE, OK, |w| {
        w.staker(true);
        w.withdraw(1);
        w.read(ScriptRef::PlutusV3(v3(true)));
    });
    judge("a native script", INCOMPLETE, OK, |w| {
        w.staker(true);
        w.withdraw(1);
        w.spend_locked_by(native_hash(true));
        w.tx.witness_set.native_scripts.push(native(true));
    });
}

/// `Shelley.validateWrongNetworkWithdrawal` runs in ENTITIES (L284), no longer in UTXO.
#[test]
fn a_phase_2_invalid_transaction_may_withdraw_from_another_network() {
    let wrong = "WrongNetworkWithdrawal";
    let elsewhere = |w: &mut World| {
        w.body().withdrawals.insert(account(STAKER, 0), Lovelace(0));
        w.signers.push(STAKER);
    };
    judge("another network", wrong, wrong, |w| {
        w.staker(true);
        elsewhere(w);
    });
    let after = judge("another network, phase-2 invalid", wrong, OK, |w| {
        w.staker(true);
        elsewhere(w);
        w.phase_2_invalid();
    });
    assert_eq!(after.balance(), Some(BALANCE));
}

#[test]
fn an_account_goes_when_nothing_is_left_on_it() {
    let left = "has non-zero balance";
    let after = judge("all of it", OK, OK, |w| {
        w.staker(true);
        w.withdraw(BALANCE);
        w.deregister();
    });
    assert_eq!(after.balance(), None);
    judge("a part of it", INCOMPLETE, left, |w| {
        w.staker(true);
        w.withdraw(BALANCE - 1);
        w.deregister();
    });
    judge("none of it", left, left, |w| {
        w.staker(true);
        w.deregister();
    });
}

/// The transactions of `edits`, one after another in one Dijkstra block on `world`'s ledger.
fn in_one_block(mut world: World, edits: &[&dyn Fn(&mut World)]) -> (World, Result<(), String>) {
    let mut transactions = vec![];
    for (i, edit) in edits.iter().enumerate() {
        let i = i as u8;
        let mut one = World::new(Era::Dijkstra);
        one.ledger = world.ledger.clone();
        one.ledger
            .utxo
            .utxo_set
            .insert(txin(0x40 + i), output(key_cred(PAYER), FUNDS));
        world.ledger = one.ledger.clone();
        one.body().inputs = vec![txin(0x40 + i)];
        one.tx.hash = Hash32::from_bytes([0xD0 + i; 32]);
        edit(&mut one);
        one.finish();
        transactions.push(one.tx);
    }
    let block = block_of(transactions);
    let applied = world
        .ledger
        .apply_block(&block, BlockValidationMode::ValidateAll);
    let applied = applied.map(|_| ()).map_err(|e| format!("{e:?}"));
    (world, applied)
}

#[test]
fn the_next_transaction_of_a_block_finds_what_the_last_one_left() {
    let ledger = || {
        let mut world = World::new(Era::Dijkstra);
        world.staker(false);
        world
    };
    let most = |w: &mut World| w.withdraw(BALANCE - 5);
    let rest = |w: &mut World| w.withdraw(5);
    let (after, applied) = in_one_block(ledger(), &[&most, &rest]);
    assert_eq!((after.balance(), applied), (Some(0), Ok(())));
    let too_much = |w: &mut World| w.withdraw(6);
    let (_, applied) = in_one_block(ledger(), &[&most, &too_much]);
    assert!(applied.unwrap_err().contains("ExceedAccountBalance"));
}

/// Replay does not judge, but it does not make up lovelace either.
#[test]
fn a_replayed_withdrawal_has_to_fit_the_accounts() {
    for (amount, fits) in [(BALANCE - 1, true), (BALANCE + 1, false)] {
        let mut world = World::new(Era::Dijkstra);
        world.staker(false);
        world.withdraw(amount);
        world.finish();
        // As a block of the ImmutableDB is decoded.
        world.tx.witness_set = Default::default();
        let block = block_of(vec![world.tx.clone()]);
        let applied = world
            .ledger
            .apply_block(&block, BlockValidationMode::ApplyOnly);
        assert_eq!(applied.is_ok(), fits, "{amount}");
        let left = if fits { 1 } else { BALANCE };
        assert_eq!(world.balance(), Some(left));
    }
}

// ---------------------------------------------------------------------------
// Before the phase-2 branch of LEDGER: Rules/Ledger.hs:350-360, L429-433
// ---------------------------------------------------------------------------

/// Imp: Ledger "DijkstraTreasuryValueMismatch", "Accepted at the boundary", "A phase-2 invalid
/// top level transaction".
#[test]
fn a_phase_2_invalid_transaction_names_the_right_treasury_too() {
    const TREASURY: u64 = 77 * ADA;
    let wrong = "Treasury value mismatch";
    judge("the right one", OK, OK, |w| {
        w.body().treasury_value = Some(Lovelace(TREASURY));
    });
    judge("another one", wrong, wrong, |w| {
        w.body().treasury_value = Some(Lovelace(TREASURY + 1));
    });
    judge("the right one, phase-2 invalid", OK, OK, |w| {
        w.body().treasury_value = Some(Lovelace(TREASURY));
        w.phase_2_invalid();
    });
    judge("another one, phase-2 invalid", OK, wrong, |w| {
        w.body().treasury_value = Some(Lovelace(TREASURY + 1));
        w.phase_2_invalid();
    });
}

/// Imp: the same, "DijkstraTxRefScriptsSizeTooBig".
#[test]
fn the_reference_scripts_of_a_transaction_have_a_limit_for_both_tags() {
    const LIMIT: usize = 200 * 1024;
    let read = |w: &mut World, size: usize| w.read(ScriptRef::PlutusV2(vec![0; size]));
    judge("at the limit", OK, OK, |w| read(w, LIMIT));
    judge("over it", "RefScript", "RefScript", |w| read(w, LIMIT + 1));
    judge("at the limit, phase-2 invalid", OK, OK, |w| {
        read(w, LIMIT);
        w.phase_2_invalid();
    });
    judge("over it, phase-2 invalid", OK, "RefScript", |w| {
        read(w, LIMIT + 1);
        w.phase_2_invalid();
    });
    // Dijkstra's limit is a parameter.
    for (limit, size, verdict) in [
        (1_000, 1_000, OK),
        (1_000, 1_001, "RefScript"),
        (300_000, 300_000, OK),
    ] {
        let conway = if size > LIMIT { "RefScript" } else { OK };
        judge("a limit of its own", conway, verdict, |w| {
            read(w, size);
            if let Some(d) = &mut w.params().dijkstra {
                d.max_ref_script_size_per_tx = limit;
            }
        });
    }
}

#[test]
fn the_reference_scripts_of_a_block_have_dijkstras_limit() {
    for (limit, fits) in [(2_000, true), (1_999, false)] {
        let mut world = World::new(Era::Dijkstra);
        let d = world.params().dijkstra.as_mut().unwrap();
        d.max_ref_script_size_per_block = limit;
        let read = |w: &mut World| w.read(ScriptRef::PlutusV2(vec![0; 1_000]));
        read(&mut world);
        let (_, applied) = in_one_block(world, &[&read, &read]);
        assert_eq!(applied.is_ok(), fits, "{applied:?}");
        if let Err(e) = applied {
            assert!(e.contains("BodyRefScriptsSizeTooBig"), "{e}");
        }
    }
}

/// The least fee of a transaction, from the refusal of one that pays none.
fn least_fee(era: Era, edit: impl Fn(&mut World)) -> u64 {
    let mut world = World::new(era);
    edit(&mut world);
    world.body().fee = Lovelace(0);
    world.finish();
    let refused = world.mempool().unwrap_err();
    let (_, rest) = refused
        .split_once("Fee too small: minimum=")
        .expect(&refused);
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().unwrap()
}

/// `getConwayMinFeeTx` with `ppRefScriptCostStrideG` and `ppRefScriptCostMultiplierG`
/// (`Conway/Tx.hs:110-152`).
#[test]
fn stride_and_multiplier_set_the_price_of_reference_scripts() {
    let price = |era, created: bool| {
        let with_base = |base| {
            least_fee(era, |w| {
                let script = ScriptRef::PlutusV3(v3(true));
                if created {
                    w.create_with(script);
                } else {
                    w.read(ScriptRef::PlutusV2(vec![0; 250]));
                }
                w.params().min_fee_ref_script_cost_per_byte.numerator = base;
                if let Some(d) = &mut w.params().dijkstra {
                    d.ref_script_cost_stride = 100.try_into().unwrap();
                    d.ref_script_cost_multiplier = Rational {
                        numerator: 2,
                        denominator: 1,
                    };
                }
            })
        };
        with_base(15) - with_base(0)
    };
    assert_eq!(price(Era::Conway, false), 250 * 15);
    let strides = 100 * 15 + 100 * 30 + 50 * 60;
    assert_eq!(price(Era::Dijkstra, false), strides);
    // A script that the transaction creates is not paid for.
    assert_eq!(price(Era::Dijkstra, true), 0);
}

// ---------------------------------------------------------------------------
// UTXO: Rules/Utxo.hs:249-260, L386-401, L433
// ---------------------------------------------------------------------------

/// Imp: Utxo "Value preservation", legacy mode, phase-2 invalid.
#[test]
fn nobody_balances_a_phase_2_invalid_transaction() {
    let unbalanced = "not conserved";
    let edit = |w: &mut World| {
        w.balanced = false;
        w.body().outputs[0].value.coin = Lovelace(FUNDS);
    };
    judge("too much", unbalanced, unbalanced, edit);
    judge("too much, phase-2 invalid", unbalanced, OK, |w| {
        w.phase_2_invalid();
        edit(w);
    });
    judge("a token gone, phase-2 invalid", unbalanced, OK, |w| {
        w.phase_2_invalid();
        w.body().outputs[0].value.multi_asset.clear();
    });
    judge("a token gone", unbalanced, unbalanced, |w| {
        w.mint_with_v3(true);
        w.body().outputs[0].value.multi_asset.clear();
    });
}

#[test]
fn the_collateral_return_has_no_pointer() {
    let refused = "PtrPresentInCollateralReturn";
    let edit = |w: &mut World| w.body().collateral_return = Some(pointer_output(2 * ADA));
    judge("no script runs", OK, refused, edit);
    judge("a script runs", OK, refused, |w| {
        w.mint_with_v3(true);
        edit(w);
    });
    judge("phase-2 invalid", OK, refused, |w| {
        w.phase_2_invalid();
        edit(w);
    });
    judge("a pointer in another output", OK, OK, |w| {
        w.body().outputs.push(pointer_output(5 * ADA));
    });
    judge("no pointer", OK, OK, |w| {
        w.mint_with_v3(true);
        w.body().collateral_return = Some(output(key_cred(PAYER), 2 * ADA));
    });
}

// ---------------------------------------------------------------------------
// The owners of a pool: Rules/Utxow.hs:512-527, UTxO.hs:187-203
// ---------------------------------------------------------------------------

const UNSIGNED: &str = "Missing VKey witness for certificate";

/// Imp: Pool "Owner witnesses are needed", "Owner witnesses are not needed".
#[test]
fn the_owners_sign_what_changes_their_pool() {
    judge("a new pool", UNSIGNED, UNSIGNED, |w| w.register(pool()));
    judge("a new pool, signed", OK, OK, |w| {
        w.register(pool());
        w.signers.push(OWNER);
    });
    judge("nothing changes", UNSIGNED, OK, |w| {
        w.registered_pool();
        w.register(pool());
    });
    judge("a retirement is cancelled", UNSIGNED, OK, |w| {
        w.registered_pool();
        let retiring = &mut w.ledger.certs.pending_retirements;
        retiring.insert(key_hash(OPERATOR), dugite_primitives::time::EpochNo(2));
        w.register(pool());
    });
    type Change = fn(&mut PoolParams);
    let changes: [(&str, Change); 8] = [
        ("VRF key", |p| {
            p.vrf_keyhash = Hash32::from_bytes([0x71; 32])
        }),
        ("pledge", |p| p.pledge = Lovelace(0)),
        ("cost", |p| p.cost.0 += 1),
        ("margin", |p| p.margin.numerator = 2),
        ("account", |p| p.reward_account = account(STAKER, 1)),
        ("owners", |p| p.pool_owners.push(key_hash(STAKER))),
        ("relays", |p| {
            p.relays.push(Relay::SingleHostName {
                port: Some(3001),
                dns_name: "relay.example".into(),
            })
        }),
        ("metadata", |p| {
            p.pool_metadata = Some(PoolMetadata {
                url: "https://example.com".into(),
                hash: vec![0; 32],
            })
        }),
    ];
    for (field, change) in changes {
        let mut changed = pool();
        change(&mut changed);
        judge(field, UNSIGNED, UNSIGNED, |w| {
            w.registered_pool();
            w.register(changed.clone());
        });
        judge(field, OK, OK, |w| {
            w.registered_pool();
            w.register(changed.clone());
            w.signers.extend([OWNER, STAKER]);
        });
    }
}

/// The parameters that wait count, not those in force (Imp: "on top of a pending update", "to
/// re-register with the active parameters while an update is pending").
#[test]
fn the_owners_have_signed_the_update_that_waits() {
    for (new, dijkstra) in [(costlier(), OK), (pool(), UNSIGNED)] {
        judge("an update waits", UNSIGNED, dijkstra, |w| {
            w.registered_pool();
            w.pending(costlier());
            w.register(new.clone());
        });
    }
    // Also when it waits since the last transaction of the block.
    let update = |w: &mut World| {
        w.register(costlier());
        w.signers.push(OWNER);
    };
    for (new, fits) in [(costlier(), true), (pool(), false)] {
        let mut world = World::new(Era::Dijkstra);
        world.registered_pool();
        let again = |w: &mut World| w.register(new.clone());
        let (_, applied) = in_one_block(world, &[&update, &again]);
        assert_eq!(applied.is_ok(), fits, "{applied:?}");
    }
    // Two in one transaction are both asked about the state before it.
    for (first, second, dijkstra) in [(pool(), pool(), OK), (costlier(), pool(), UNSIGNED)] {
        judge("two registrations", UNSIGNED, dijkstra, |w| {
            w.registered_pool();
            w.register(first.clone());
            w.register(second.clone());
        });
    }
}

#[test]
fn a_phase_2_invalid_transaction_needs_no_owner() {
    judge("a new pool", UNSIGNED, OK, |w| {
        w.register(pool());
        w.phase_2_invalid();
    });
    judge("a new cost", UNSIGNED, OK, |w| {
        w.registered_pool();
        w.register(costlier());
        w.phase_2_invalid();
    });
    judge("the operator is needed", UNSIGNED, UNSIGNED, |w| {
        w.register(pool());
        w.signers.clear();
        w.phase_2_invalid();
    });
}

// ---------------------------------------------------------------------------
// Scripts on what the transaction creates (CIP-0172): UTxO.hs:207-233, Rules/Utxow.hs:285-288
// ---------------------------------------------------------------------------

/// Imp: Utxow "Reference scripts in outputs (CIP-0172)".
#[test]
fn a_transaction_runs_the_scripts_it_creates() {
    let missing = "Missing";
    type Create = fn(&mut World, ScriptRef);
    let ways: [(&str, Create); 2] = [
        ("an output", World::create_with),
        ("the collateral return", World::return_collateral_with),
    ];
    for (place, create) in ways {
        judge(place, missing, OK, |w| {
            w.spend_locked_by(native_hash(true));
            create(w, ScriptRef::native(native(true)));
        });
        judge(place, missing, "Native script validation failed", |w| {
            w.spend_locked_by(native_hash(false));
            create(w, ScriptRef::native(native(false)));
        });
        // A copy among the witnesses is one too many.
        judge(place, OK, "Extraneous script witness", |w| {
            w.spend_locked_by(native_hash(true));
            w.tx.witness_set.native_scripts.push(native(true));
            create(w, ScriptRef::native(native(true)));
        });
        judge(place, OK, OK, |w| {
            w.spend_locked_by(native_hash(true));
            w.read(ScriptRef::native(native(true)));
            create(w, ScriptRef::native(native(true)));
        });

        judge(place, missing, OK, |w| {
            w.spend_locked_by(v3_hash(true));
            w.redeem(RedeemerTag::Spend);
            create(w, ScriptRef::PlutusV3(v3(true)));
        });
        judge(place, missing, "script returned Error term", |w| {
            w.spend_locked_by(v3_hash(false));
            w.redeem(RedeemerTag::Spend);
            create(w, ScriptRef::PlutusV3(v3(false)));
        });
        judge(place, missing, OK, |w| {
            w.spend_locked_by(v3_hash(false));
            w.redeem(RedeemerTag::Spend);
            create(w, ScriptRef::PlutusV3(v3(false)));
            w.tx.is_valid = false;
        });
        judge(place, missing, "no matching Spend redeemer", |w| {
            w.spend_locked_by(v3_hash(true));
            create(w, ScriptRef::PlutusV3(v3(true)));
        });
        // It is one of the scripts that make for legacy mode.
        judge(place, missing, INCOMPLETE, |w| {
            w.staker(true);
            w.withdraw(1);
            w.spend_locked_by(v3_hash(true));
            w.redeem(RedeemerTag::Spend);
            create(w, ScriptRef::PlutusV3(v3(true)));
        });
    }
}

// ---------------------------------------------------------------------------
// What stays refused
// ---------------------------------------------------------------------------

#[test]
fn a_v4_script_from_the_utxo_stops_the_node_only_where_it_runs() {
    let v4 = vec![1, 2, 3];
    let world = |runs: bool| {
        let mut world = World::new(Era::Dijkstra);
        world.read(ScriptRef::PlutusV4(v4.clone()));
        if runs {
            world.mint(blake2b_224_tagged(4, &v4));
            world.redeem(RedeemerTag::Mint);
        }
        world.finish();
        world
    };
    let mut idle = world(false);
    assert_eq!(
        runs_unjudged_script(&idle.tx, &idle.ledger.utxo.utxo_set),
        None
    );
    idle.block().unwrap();
    let mut running = world(true);
    let form = runs_unjudged_script(&running.tx, &running.ledger.utxo.utxo_set);
    assert_eq!(form, Some("a PlutusV4 script"));
    match running.block() {
        Err(LedgerError::UnjudgedTransaction { form, .. }) => {
            assert_eq!(form, "a PlutusV4 script")
        }
        other => panic!("{other:?}"),
    }
}

/// A key that guards a transaction signs it, as a required signer does.
#[test]
fn a_key_guard_signs() {
    for (signed, provides) in [(true, true), (true, false), (false, true)] {
        let mut world = World::new(Era::Dijkstra);
        let guard = NativeScript::RequireGuard(key_cred(STAKER));
        let bytes = dugite_serialization::encode_native_script(&guard);
        world.spend_locked_by(blake2b_224(&[&[0u8][..], &bytes].concat()));
        world.tx.witness_set.native_scripts.push(guard);
        if provides {
            // As the decoder does it.
            world.body().guards = vec![key_cred(STAKER)];
            world.body().required_signers = vec![key_hash(STAKER).to_hash32_padded()];
        }
        if signed {
            world.signers.push(STAKER);
        }
        world.finish();
        let accepted = signed && provides;
        let mempool = world.mempool();
        assert_eq!(mempool.is_ok(), accepted, "{mempool:?}");
        // Application alone takes a block that was decoded without its witnesses.
        let mut replayed = world.ledger.clone();
        let mut tx = world.tx.clone();
        tx.witness_set = Default::default();
        let replay = BlockValidationMode::ApplyOnly;
        replayed.apply_block(&block_of(vec![tx]), replay).unwrap();
        assert_eq!(world.block().is_ok(), accepted);
    }
}

/// A DRep's activity counts on as in Conway: ENTITIES updates it before the withdrawals.
#[test]
fn a_vote_keeps_a_drep_active() {
    let after = judge("a vote", OK, OK, |w| {
        w.signers.push(STAKER);
        let gov = Arc::make_mut(&mut w.ledger.gov.governance);
        let drep = DRepRegistration {
            credential: key_cred(STAKER),
            deposit: Lovelace(0),
            anchor: None,
            registered_epoch: dugite_primitives::time::EpochNo(0),
            drep_expiry: dugite_primitives::time::EpochNo(1),
            active: true,
            delegs: Default::default(),
        };
        gov.dreps.insert(key_cred(STAKER).to_typed_hash32(), drep);
        let id = GovActionId {
            transaction_id: Hash32::from_bytes([9; 32]),
            action_index: 0,
        };
        let proposal = dugite_ledger::state::ProposalState {
            procedure: ProposalProcedure {
                deposit: Lovelace(0),
                return_addr: account(STAKER, 1),
                gov_action: GovAction::InfoAction,
                anchor: Anchor {
                    url: String::new(),
                    data_hash: Hash32::ZERO,
                },
            },
            proposed_epoch: dugite_primitives::time::EpochNo(0),
            expires_epoch: dugite_primitives::time::EpochNo(6),
            yes_votes: 0,
            no_votes: 0,
            abstain_votes: 0,
            submission_index: 0,
        };
        gov.proposals.insert(id.clone(), proposal);
        let vote = VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        };
        let voter = Voter::DRep(key_cred(STAKER));
        let votes = [(id, vote)].into();
        w.body().voting_procedures.insert(voter, votes);
    });
    let drep = &after.ledger.gov.governance.dreps[&key_cred(STAKER).to_typed_hash32()];
    let activity = after.ledger.epochs.protocol_params.drep_activity;
    assert_eq!(drep.drep_expiry.0, activity);
}
