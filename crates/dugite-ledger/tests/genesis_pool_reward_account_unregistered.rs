//! A genesis stake pool's reward credential is not a registered stake account.
//!
//! cardano-ledger 95b369053fd32422695a81fb7d5289d6dd35eee2:
//!
//! * `eras/shelley/impl/src/Cardano/Ledger/Shelley/Transition.hs` L527-545,
//!   `injectStakePools`: each `sgsPools` entry becomes
//!   `Map.insert poolId (mkStakePoolState ...)` and only
//!   `psStakePoolsL .~ poolsMap` is written. The accounts map is untouched.
//! * Same file L270-305 (Shelley) and
//!   `eras/conway/impl/src/Cardano/Ledger/Conway/Transition.hs` L214-237
//!   (Conway), `injectStakeCredentials`: only the `sgsStake` credentials go
//!   into `accountsL`, through `registerShelleyAccount` /
//!   `registerConwayAccount` with `ppKeyDeposit`.
//! * `eras/conway/impl/src/Cardano/Ledger/Conway/Rules/Deleg.hs` L282-286:
//!   `ConwayDelegCert stakeCred delegatee` looks the credential up with
//!   `lookupAccountStateIntern stakeCred accounts` and fails with
//!   `StakeKeyNotRegisteredDELEG stakeCred` when it is absent.
//!
//! dugite's `seed_genesis_pool` also registered the pool's reward credential
//! as an account, so a delegation-only certificate for it passed the DELEG
//! check: dugite admitted and forged a transaction that cardano-node 11.0.1
//! rejected (`ConwayCertsFailure (DelegFailure (StakeKeyNotRegisteredDELEG
//! ...))`) and the devnet forked. The opposite direction was wrong too: a
//! registration certificate for that credential, which Haskell accepts, was
//! refused as already registered.
//!
//! Every case is driven through the mempool validator AND through
//! `apply_block(ValidateAll)` with a single-transaction block, starting from a
//! ledger built by the same genesis seeding calls `init_fresh_ledger` makes.

use dugite_ledger::state::{BlockValidationMode, LedgerState, PoolRegistration};
use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::validation::{validate_transaction_with_context, ValidationError};
#[path = "common/byron_fixture.rs"]
mod byron_fixture;

use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    Certificate, DRep, OutputDatum, Transaction, TransactionBody, TransactionInput,
    TransactionOutput, TransactionWitnessSet, VKeyWitness,
};
use dugite_primitives::value::{Lovelace, Value};

const KEY_DEPOSIT: u64 = 2_000_000;
const POOL_DEPOSIT: u64 = 4_000_000;
const FEE: u64 = 200_000;
const INPUT_AMOUNT: u64 = 100_000_000;

struct Signer {
    sk: dugite_crypto::keys::PaymentSigningKey,
}

impl Signer {
    fn new(seed: u8) -> Self {
        Self {
            sk: dugite_crypto::keys::PaymentSigningKey::from_bytes(&[seed; 32]).unwrap(),
        }
    }
    fn hash(&self) -> Hash28 {
        self.sk.verification_key().hash()
    }
    fn cred(&self) -> Credential {
        Credential::VerificationKey(self.hash())
    }
    fn key(&self) -> Hash32 {
        self.cred().to_typed_hash32()
    }
    /// Testnet reward address (`0xe0` header, key credential), the shape
    /// `parse_genesis_reward_account` produces for a genesis pool.
    fn reward_addr(&self) -> Vec<u8> {
        let mut a = vec![0xe0];
        a.extend_from_slice(self.hash().as_bytes());
        a
    }
    fn witness(&self, tx_hash: &Hash32) -> VKeyWitness {
        VKeyWitness {
            vkey: self.sk.verification_key().to_bytes().to_vec(),
            signature: self.sk.sign(tx_hash.as_bytes()),
        }
    }
}

/// The genesis pool's cold key (its hash is the pool id).
fn operator() -> Signer {
    Signer::new(0x31)
}
/// The genesis pool's reward credential: in `staking.pools`, NOT in `staking.stake`.
fn pool_reward() -> Signer {
    Signer::new(0x32)
}
/// A genesis delegator: in `staking.stake`.
fn delegator() -> Signer {
    Signer::new(0x33)
}

fn byron_out(lovelace: u64) -> TransactionOutput {
    TransactionOutput {
        // A well-formed Byron address (the strict Byron decoder refuses a
        // made-up payload); the tx carries the vkey witness that covers it.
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

/// A Conway ledger seeded the way `init_fresh_ledger` seeds a devnet genesis
/// with a `staking` section: one pool whose reward credential is not staked,
/// and one delegator staked to it. Plus the same UTxO for the mempool path.
fn genesis_ledger() -> (LedgerState, UtxoSet) {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 10;
    params.key_deposit = Lovelace(KEY_DEPOSIT);
    params.pool_deposit = Lovelace(POOL_DEPOSIT);
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.epoch_length = 100;

    let op = operator();
    ledger.seed_genesis_pool(PoolRegistration {
        pool_id: op.hash(),
        vrf_keyhash: Hash32::from_bytes([0x77; 32]),
        pledge: Lovelace(0),
        cost: Lovelace(340_000_000),
        margin_numerator: 0,
        margin_denominator: 1,
        reward_account: pool_reward().reward_addr(),
        owners: vec![pool_reward().hash()],
        relays: vec![],
        metadata_url: None,
        metadata_hash: None,
        bls_key: None,
    });
    ledger.seed_genesis_delegation(delegator().key(), op.hash(), None);

    ledger
        .utxo
        .utxo_set
        .insert(seed_input(), byron_out(INPUT_AMOUNT));
    let mut utxo_set = UtxoSet::new();
    utxo_set.insert(seed_input(), byron_out(INPUT_AMOUNT));
    (ledger, utxo_set)
}

fn cert_tx(tag: u8, certs: Vec<Certificate>, deposit: u64, signers: &[&Signer]) -> Transaction {
    let hash = Hash32::from_bytes([tag; 32]);
    Transaction {
        era: Era::Conway,
        hash,
        body: TransactionBody {
            inputs: vec![seed_input()],
            outputs: vec![byron_out(INPUT_AMOUNT - FEE - deposit)],
            fee: Lovelace(FEE),
            certificates: certs,
            ..Default::default()
        },
        witness_set: TransactionWitnessSet {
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

fn stake_deleg(s: &Signer) -> Certificate {
    Certificate::StakeDelegation {
        credential: s.cred(),
        pool_hash: operator().hash(),
    }
}

fn vote_deleg(s: &Signer) -> Certificate {
    Certificate::VoteDelegation {
        credential: s.cred(),
        drep: DRep::Abstain,
    }
}

fn reg_stake(s: &Signer) -> Certificate {
    Certificate::ConwayStakeRegistration {
        credential: s.cred(),
        deposit: Lovelace(KEY_DEPOSIT),
    }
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

fn block_apply(ledger: &mut LedgerState, tx: Transaction) -> Result<(), String> {
    ledger
        .apply_block(&block_of(tx), BlockValidationMode::ValidateAll)
        .map_err(|e| e.to_string())
}

fn is_not_registered_for(s: &Signer) -> impl Fn(&ValidationError) -> bool {
    let want = s.key().to_hex();
    move |e| {
        matches!(e, ValidationError::StakeKeyNotRegisteredForDelegation { credential_hash }
            if *credential_hash == want)
    }
}

fn assert_rejected_not_registered(tx: Transaction, s: &Signer) {
    // Both paths are evaluated before asserting, so a failure reports each.
    let (mut ledger, utxo) = genesis_ledger();
    let errors = mempool_errors(&ledger, &utxo, &tx);
    let mempool_ok = errors.iter().any(is_not_registered_for(s));
    let result = block_apply(&mut ledger, tx);
    let block_ok = matches!(&result, Err(msg)
        if msg.contains("StakeKeyNotRegisteredDELEG") && msg.contains(&s.key().to_hex()));
    assert!(
        mempool_ok && block_ok,
        "Haskell rejects this tx with StakeKeyNotRegisteredDELEG (the genesis pool reward \
         credential is not in the accounts map).\n  mempool: {errors:?}\n  \
         apply_block(ValidateAll): {result:?}"
    );
}

fn assert_accepted(tx: Transaction) -> LedgerState {
    let (mut ledger, utxo) = genesis_ledger();
    let errors = mempool_errors(&ledger, &utxo, &tx);
    let result = block_apply(&mut ledger, tx);
    assert!(
        errors.is_empty() && result.is_ok(),
        "Haskell accepts this tx.\n  mempool: {errors:?}\n  apply_block(ValidateAll): {result:?}"
    );
    ledger
}

/// The genesis state itself: the pool reward credential (and owner) is not an
/// account; the `staking.stake` credential is, with `ppKeyDeposit` recorded.
#[test]
fn genesis_pool_reward_credential_is_not_a_registered_account() {
    let (ledger, _) = genesis_ledger();
    let r = pool_reward().key();
    assert!(
        !ledger.certs.reward_accounts.contains_key(&r),
        "injectStakePools writes only psStakePools; the reward credential must not be an account"
    );
    assert!(!ledger.certs.stake_key_deposits.contains_key(&r));
    assert!(!ledger.certs.delegations.contains_key(&r));

    let d = delegator().key();
    assert!(ledger.certs.reward_accounts.contains_key(&d));
    assert_eq!(
        ledger.certs.stake_key_deposits.get(&d).copied(),
        Some(KEY_DEPOSIT)
    );
    assert_eq!(
        ledger.certs.delegations.get(&d).copied(),
        Some(operator().hash())
    );
    assert!(ledger.certs.pool_params.contains_key(&operator().hash()));
}

/// The devnet reproduction: a pool-delegation-only certificate for the genesis
/// pool's reward credential.
#[test]
fn stake_delegation_of_genesis_pool_reward_credential_is_rejected() {
    let r = pool_reward();
    let tx = cert_tx(0x01, vec![stake_deleg(&r)], 0, &[&r]);
    assert_rejected_not_registered(tx, &r);
}

/// The same DELEG arm (`ConwayDelegCert`) with a DRep delegatee.
#[test]
fn vote_delegation_of_genesis_pool_reward_credential_is_rejected() {
    let r = pool_reward();
    let tx = cert_tx(0x02, vec![vote_deleg(&r)], 0, &[&r]);
    assert_rejected_not_registered(tx, &r);
}

/// Opposite direction: Haskell ACCEPTS registering the genesis pool reward
/// credential (`checkAccountAlreadyRegistered` passes, Deleg.hs L238), and
/// register-then-delegate in one tx. dugite used to refuse it as already
/// registered.
#[test]
fn registering_genesis_pool_reward_credential_is_accepted() {
    let r = pool_reward();
    let ledger = assert_accepted(cert_tx(
        0x03,
        vec![reg_stake(&r), stake_deleg(&r)],
        KEY_DEPOSIT,
        &[&r],
    ));
    assert!(ledger.certs.reward_accounts.contains_key(&r.key()));
    assert_eq!(
        ledger.certs.delegations.get(&r.key()).copied(),
        Some(operator().hash())
    );
}

/// Opposite direction: a credential in `staking.stake` IS registered at
/// genesis, so a delegation-only certificate for it is accepted.
#[test]
fn delegation_of_genesis_staked_credential_is_accepted() {
    let d = delegator();
    assert_accepted(cert_tx(
        0x04,
        vec![stake_deleg(&d), vote_deleg(&d)],
        0,
        &[&d],
    ));
}
