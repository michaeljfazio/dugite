//! A ledger with a payer, a transaction on it, and the two ways to judge that: as the mempool does
//! and as a transaction of a block.
#![allow(dead_code)]

use dugite_crypto::keys::PaymentSigningKey;
use dugite_crypto::leios::hash_public_key;
use dugite_ledger::eras::endorser_block::{BeforeVote, NotValid};
use dugite_ledger::state::{
    BlockValidationMode, EbAnnouncement, LedgerError, LedgerState, PoolRegistration,
    RegisteredBlsKey,
};
use dugite_ledger::validation::validate_transaction_with_context;
use dugite_primitives::address::{Address, EnterpriseAddress, PointerAddress};
use dugite_primitives::block::{
    Block, BlockHeader, EbReferencesAnnouncement, OperationalCert, Point, ProtocolVersion,
    VrfOutput,
};
use dugite_primitives::credentials::{Credential, Pointer};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, blake2b_224_tagged, Hash28, Hash32};
use dugite_primitives::leios::EndorserBlock;
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, EpochNo, SlotNo};
use dugite_primitives::transaction::*;
use dugite_primitives::value::{AssetName, Lovelace, Value};
use dugite_uplc::term::{Constant, Term};
use dugite_uplc::Program;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

pub const ADA: u64 = 1_000_000;
pub const FEE: u64 = 2 * ADA;
pub const FUNDS: u64 = 1_000 * ADA;
pub const BALANCE: u64 = 100 * ADA;

/// The keys: the payer of every transaction, and those the cases are about.
pub const PAYER: u8 = 1;
pub const STAKER: u8 = 2;
pub const OPERATOR: u8 = 3;
pub const OWNER: u8 = 4;

pub const FUND: u8 = 0x10;
pub const COLLATERAL: u8 = 0x11;
pub const LOCKED: u8 = 0x12;
pub const READ: u8 = 0x13;
/// The input of the first sub-transaction; those of the others follow.
pub const OF_SUB: u8 = 0x50;
pub const SUB_FUNDS: u64 = 50 * ADA;

pub fn key(seed: u8) -> PaymentSigningKey {
    PaymentSigningKey::from_bytes(&[seed; 32]).unwrap()
}

pub fn key_hash(seed: u8) -> Hash28 {
    key(seed).verification_key().hash()
}

pub fn key_cred(seed: u8) -> Credential {
    Credential::VerificationKey(key_hash(seed))
}

/// The account of a key, on `network` (1: the node's).
pub fn account(seed: u8, network: u8) -> Vec<u8> {
    [&[0xE0 | network][..], key_hash(seed).as_bytes()].concat()
}

pub fn txin(tag: u8) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([tag; 32]),
        index: 0,
    }
}

pub fn output(payment: Credential, lovelace: u64) -> TransactionOutput {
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

pub fn pointer_output(lovelace: u64) -> TransactionOutput {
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

pub fn with_script(mut output: TransactionOutput, script: ScriptRef) -> TransactionOutput {
    output.script_ref = Some(script);
    output
}

/// A PlutusV3 script that succeeds or fails, whatever it is given.
pub fn v3(succeeds: bool) -> Vec<u8> {
    let unit = Term::Const(Constant::Unit);
    let term = if succeeds {
        Term::Lam(Rc::new(unit))
    } else {
        Term::Error
    };
    let version = Program::version_triple(1, 1, 0);
    Program { version, term }.to_cbor().unwrap()
}

pub fn v3_hash(succeeds: bool) -> Hash28 {
    blake2b_224_tagged(3, &v3(succeeds))
}

pub fn native(holds: bool) -> NativeScript {
    if holds {
        NativeScript::ScriptAll(vec![])
    } else {
        NativeScript::ScriptAny(vec![])
    }
}

pub fn native_hash(holds: bool) -> Hash28 {
    hash_of(&native(holds))
}

pub fn hash_of(script: &NativeScript) -> Hash28 {
    let bytes = dugite_serialization::encode_native_script(script);
    blake2b_224(&[&[0u8][..], &bytes].concat())
}

/// A ledger and a transaction that it takes.
pub struct World {
    pub ledger: LedgerState,
    pub tx: Transaction,
    /// Who signs, besides the payer.
    pub signers: Vec<u8>,
    /// Whether the last output takes what the transaction does not account for.
    pub balanced: bool,
    pub v3_runs: bool,
    /// The languages of the scripts that the top level runs, if any does. A sub-transaction runs
    /// PlutusV4.
    pub languages: Vec<u8>,
    /// Who signs each sub-transaction, besides the payer.
    pub sub_signers: Vec<Vec<u8>>,
    /// What the first sub-transaction creates less and the top level more.
    pub shifted: u64,
}

/// What moves value in a level besides its inputs and outputs.
struct LevelBody<'a> {
    withdrawals: &'a BTreeMap<Vec<u8>, Lovelace>,
    direct_deposits: &'a BTreeMap<Vec<u8>, Lovelace>,
    proposals: &'a [ProposalProcedure],
    donation: Option<Lovelace>,
    certificates: &'a [Certificate],
}

/// The witnesses of `signers` and the payer.
fn sign(signers: &[u8], id: Hash32) -> Vec<VKeyWitness> {
    let mut signers = [signers, &[PAYER]].concat();
    signers.sort_unstable();
    signers.dedup();
    let sign = |seed: &u8| VKeyWitness {
        vkey: key(*seed).verification_key().to_bytes().to_vec(),
        signature: key(*seed).sign(id.as_bytes()),
    };
    signers.iter().map(sign).collect()
}

impl World {
    pub fn new(era: Era) -> Self {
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
            languages: vec![3],
            sub_signers: vec![],
            shifted: 0,
        }
    }

    pub fn body(&mut self) -> &mut TransactionBody {
        &mut self.tx.body
    }

    pub fn params(&mut self) -> &mut ProtocolParameters {
        &mut self.ledger.epochs.protocol_params
    }

    /// STAKER's account, with [`BALANCE`] on it.
    pub fn staker(&mut self, delegates_to_a_drep: bool) {
        let key = key_cred(STAKER).to_typed_hash32();
        let certs = &mut self.ledger.certs;
        certs.reward_accounts.insert(key, Lovelace(BALANCE));
        certs.stake_key_deposits.insert(key, 2 * ADA);
        certs.total_stake_key_deposits = certs.stake_key_deposits.values().sum();
        if delegates_to_a_drep {
            let gov = Arc::make_mut(&mut self.ledger.gov.governance);
            gov.vote_delegations.insert(key, DRep::Abstain);
        }
    }

    pub fn withdraw(&mut self, amount: u64) {
        let of = account(STAKER, 1);
        self.body().withdrawals.insert(of, Lovelace(amount));
        self.signers.push(STAKER);
    }

    pub fn deregister(&mut self) {
        let certificate = Certificate::ConwayStakeDeregistration {
            credential: key_cred(STAKER),
            refund: Lovelace(2 * ADA),
        };
        self.body().certificates.push(certificate);
        self.signers.push(STAKER);
    }

    /// Mint a token under a PlutusV3 script of the witness set.
    pub fn mint_with_v3(&mut self, succeeds: bool) {
        self.tx.witness_set.plutus_v3_scripts.push(v3(succeeds));
        self.mint(v3_hash(succeeds));
        self.redeem(RedeemerTag::Mint);
    }

    pub fn mint(&mut self, policy: Hash28) {
        let name = AssetName(b"T".to_vec());
        let body = self.body();
        body.mint.entry(policy).or_default().insert(name.clone(), 1);
        let assets = &mut body.outputs[0].value.multi_asset;
        assets.entry(policy).or_default().insert(name, 1);
    }

    pub fn redeem(&mut self, tag: RedeemerTag) {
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

    /// Add a sub-transaction that spends an output of the payer and returns it to him, `edit`ed.
    /// Its first output takes what the rest of it does not account for.
    pub fn sub(&mut self, signers: &[u8], edit: impl FnOnce(&mut SubTransaction)) {
        let i = self.tx.body.sub_transactions.len() as u8;
        let input = txin(OF_SUB + i);
        let funds = output(key_cred(PAYER), SUB_FUNDS);
        self.ledger.utxo.utxo_set.insert(input.clone(), funds);
        let mut sub = SubTransaction {
            tx_id: Hash32::from_bytes([0xE0 + i; 32]),
            inputs: vec![input],
            outputs: vec![output(key_cred(PAYER), 0)],
            ..Default::default()
        };
        edit(&mut sub);
        self.tx.body.sub_transactions.push(sub);
        self.sub_signers.push(signers.to_vec());
    }

    /// Run a script of PlutusV3 at the top level, which the ledger calls legacy mode.
    pub fn legacy(&mut self) {
        self.mint_with_v3(true);
    }

    /// The transaction runs a script that fails, and says so.
    pub fn phase_2_invalid(&mut self) {
        self.mint_with_v3(false);
        self.tx.is_valid = false;
    }

    /// Also spend an output that `script` locks.
    pub fn spend_locked_by(&mut self, script: Hash28) {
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

    pub fn create_with(&mut self, script: ScriptRef) {
        let created = with_script(output(key_cred(PAYER), 20 * ADA), script);
        self.body().outputs.push(created);
    }

    pub fn return_collateral_with(&mut self, script: ScriptRef) {
        let returned = with_script(output(key_cred(PAYER), 2 * ADA), script);
        self.body().collateral_return = Some(returned);
    }

    pub fn read(&mut self, script: ScriptRef) {
        let read = with_script(output(key_cred(PAYER), 2 * ADA), script);
        self.ledger.utxo.utxo_set.insert(txin(READ), read);
        self.body().reference_inputs = vec![txin(READ)];
    }

    /// OPERATOR's pool is registered with [`pool`]'s parameters.
    pub fn registered_pool(&mut self) {
        self.registered_as(&pool());
    }

    /// The pool of `params` is registered, since epoch 0.
    pub fn registered_as(&mut self, params: &PoolParams) {
        let mut registered = registration(params);
        let certs = &mut self.ledger.certs;
        certs.vrf_key_hashes.insert(registered.vrf_keyhash, 1);
        if let Some(PoolBlsKey { public_key, .. }) = params.bls_key.clone() {
            certs.bls_key_hashes.insert(hash_public_key(&public_key));
            registered.bls_key = Some(RegisteredBlsKey::Active {
                public_key,
                registered_in: EpochNo(0),
            });
        }
        Arc::make_mut(&mut certs.pool_params).insert(params.operator, registered);
    }

    pub fn pending(&mut self, waiting: PoolParams) {
        let certs = &mut self.ledger.certs;
        certs
            .future_pool_params
            .insert(waiting.operator, registration(&waiting));
    }

    pub fn register(&mut self, pool: PoolParams) {
        self.body()
            .certificates
            .push(Certificate::PoolRegistration(pool));
        self.signers.push(OPERATOR);
    }

    /// Balance, hash and sign.
    pub fn finish(&mut self) {
        let left = |level: TxLevel<'_>, body: LevelBody<'_>, new_pools: &mut Vec<Hash28>| {
            let utxo = &self.ledger.utxo.utxo_set;
            let spent = |i| utxo.lookup(i).map_or(0, |o| o.value.coin.0);
            let mut consumed: u64 = level.inputs.iter().map(spent).sum();
            consumed += body.withdrawals.values().map(|w| w.0).sum::<u64>();
            let outputs = level.outputs.iter().skip(1);
            let mut produced: u64 = outputs.map(|o| o.value.coin.0).sum();
            produced += body.direct_deposits.values().map(|d| d.0).sum::<u64>();
            produced += body.proposals.iter().map(|p| p.deposit.0).sum::<u64>();
            produced += body.donation.map_or(0, |d| d.0);
            for certificate in body.certificates {
                match certificate {
                    Certificate::ConwayStakeDeregistration { refund, .. }
                    | Certificate::UnregDRep { refund, .. } => consumed += refund.0,
                    Certificate::ConwayStakeRegistration { deposit, .. }
                    | Certificate::RegDRep { deposit, .. } => produced += deposit.0,
                    Certificate::PoolRegistration(pool) => {
                        let known = self.ledger.certs.pool_params.contains_key(&pool.operator);
                        if !known && !new_pools.contains(&pool.operator) {
                            new_pools.push(pool.operator);
                            produced += self.ledger.epochs.protocol_params.pool_deposit.0;
                        }
                    }
                    _ => {}
                }
            }
            consumed.checked_sub(produced).expect("enough funds")
        };
        let mut new_pools = vec![];
        let body = &self.tx.body;
        let levels: Vec<TxLevel<'_>> = self.tx.levels().collect();
        let mut firsts = vec![];
        for (i, level) in levels.into_iter().enumerate() {
            let of_level = match body.sub_transactions.get(i) {
                Some(sub) => LevelBody {
                    withdrawals: &sub.withdrawals,
                    direct_deposits: &sub.direct_deposits,
                    proposals: &sub.proposal_procedures,
                    donation: sub.donation,
                    certificates: &sub.certificates,
                },
                None => LevelBody {
                    withdrawals: &body.withdrawals,
                    direct_deposits: &body.direct_deposits,
                    proposals: &body.proposal_procedures,
                    donation: body.donation,
                    certificates: &body.certificates,
                },
            };
            firsts.push(self.balanced.then(|| left(level, of_level, &mut new_pools)));
        }
        let of_top = firsts.pop().unwrap();
        let body = &mut self.tx.body;
        if let Some(coin) = of_top {
            body.outputs[0].value.coin = Lovelace(coin - body.fee.0 + self.shifted);
        }
        for (i, sub) in body.sub_transactions.iter_mut().enumerate() {
            if let (Some(coin), Some(first)) = (firsts[i], sub.outputs.first_mut()) {
                let less = if i == 0 { self.shifted } else { 0 };
                first.value.coin = Lovelace(coin - less);
            }
        }

        let models = &self.ledger.epochs.protocol_params.cost_models;
        let integrity = |wits: &TransactionWitnessSet, languages: &[u8]| {
            dugite_serialization::compute_script_integrity_hash(
                &wits.redeemers,
                &wits.plutus_data,
                models,
                languages,
                None,
                None,
                true,
            )
        };
        let wits = &mut self.tx.witness_set;
        if self.v3_runs {
            body.script_data_hash = Some(integrity(wits, &self.languages));
        }
        for sub in &mut body.sub_transactions {
            if !sub.witness_set.redeemers.is_empty() && sub.script_data_hash.is_none() {
                sub.script_data_hash = Some(integrity(&sub.witness_set, &[4]));
            }
        }
        wits.vkey_witnesses = sign(&self.signers, self.tx.hash);
        for (sub, signers) in body.sub_transactions.iter_mut().zip(&self.sub_signers) {
            sub.witness_set.vkey_witnesses = sign(signers, sub.tx_id);
        }
    }

    pub fn mempool(&self) -> Result<(), String> {
        validate_transaction_with_context(
            &self.tx,
            &self.ledger.utxo.utxo_set,
            &self.ledger.epochs.protocol_params,
            1,
            self.tx
                .raw_cbor
                .as_ref()
                .map_or(600, |cbor| cbor.len() as u64),
            Some(&self.ledger.slot_config),
            self.ledger.mempool_validation_context(),
        )
        .map_err(|e| e.iter().map(|e| format!("{e}; ")).collect())
    }

    pub fn block(&mut self) -> Result<(), LedgerError> {
        let block = block_of(vec![self.tx.clone()]);
        let mode = BlockValidationMode::ValidateAll;
        self.ledger.apply_block(&block, mode).map(|_| ())
    }

    /// The same in `mode`, and the ledger stays as it is.
    pub fn clone_of_ledger_applies(&self, mode: BlockValidationMode) -> Result<(), LedgerError> {
        let block = block_of(vec![self.tx.clone()]);
        self.ledger.clone().apply_block(&block, mode).map(|_| ())
    }

    /// The transaction is judged as the only one of an endorser block, before a vote on it.
    /// `horizon` is the first slot without a known time.
    pub fn before_a_vote(&self, horizon: Option<u64>) -> Result<(), NotValid> {
        let (slot, hash) = (SlotNo(1), Hash32::from_bytes([1; 32]));
        let endorser_block = EndorserBlock {
            hash: Hash32::from_bytes([0xeb; 32]),
            size: 40,
            transactions_size: 600,
            transactions: vec![self.tx.clone()],
        };
        let mut ledger = self.ledger.clone_for_mempool();
        ledger.tip.point = Point::Specific(slot, hash);
        ledger.last_eb_announcement = Some(EbAnnouncement {
            announcement: EbReferencesAnnouncement {
                hash: endorser_block.hash,
                size: endorser_block.size,
            },
            issuer: key_hash(OPERATOR),
            slot,
            header_hash: hash,
            is_applied: false,
        });
        BeforeVote(ledger).validate(&endorser_block, horizon, &|| false)
    }

    /// What STAKER's account holds.
    pub fn balance(&self) -> Option<u64> {
        let key = key_cred(STAKER).to_typed_hash32();
        self.ledger.certs.reward_accounts.get(&key).map(|b| b.0)
    }
}

pub fn block_of(transactions: Vec<Transaction>) -> Block {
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
pub fn pool() -> PoolParams {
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

pub fn costlier() -> PoolParams {
    PoolParams {
        cost: Lovelace(501 * ADA),
        ..pool()
    }
}

pub fn registration(p: &PoolParams) -> PoolRegistration {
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

pub const OK: &str = "";

/// `edit` the transaction and its ledger, and have both eras judge it. `conway` and `dijkstra`
/// are a part of the refusal, or [`OK`]. Returns Dijkstra's world after the block.
pub fn judge(case: &str, conway: &str, dijkstra: &str, edit: impl Fn(&mut World)) -> World {
    judge_in(Era::Conway, case, conway, &edit);
    judge_in(Era::Dijkstra, case, dijkstra, &edit)
}

/// The same for what a Conway transaction cannot hold: there it does not decode.
pub fn judge_new(case: &str, dijkstra: &str, edit: impl Fn(&mut World)) -> World {
    judge_in(Era::Dijkstra, case, dijkstra, &edit)
}

fn judge_in(era: Era, case: &str, want: &str, edit: &dyn Fn(&mut World)) -> World {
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
}

/// The transactions of `edits`, one after another in one Dijkstra block on `world`'s ledger.
pub fn in_one_block(
    mut world: World,
    edits: &[&dyn Fn(&mut World)],
) -> (World, Result<(), String>) {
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

/// The least fee of a transaction, from the refusal of one that pays none.
pub fn least_fee(era: Era, edit: impl Fn(&mut World)) -> u64 {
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
