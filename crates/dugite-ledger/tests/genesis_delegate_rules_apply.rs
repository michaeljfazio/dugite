//! The genesis delegates' rules (Shelley to Babbage), through block application and the mempool's
//! context, on a chain that begins with Byron epochs.
//!
//! * DELEG `checkSlotNotTooLate` (`Shelley/Rules/Deleg.hs` L438-445): a MIR certificate is refused
//!   from `firstSlotNextEpoch *- stabilityWindow` on;
//! * PPUP (`Shelley/Rules/Ppup.hs`): only genesis keys propose an update, and it names this epoch
//!   before `firstSlotNextEpoch *- (2 * stabilityWindow)` and the next one from there on;
//! * UTXOW `witsVKeyNeededGenDelegs` (`Shelley/UTxO.hs` L188-201): the delegate of each genesis
//!   key that proposes an update signs the transaction;
//! * DELEG's rules on the pots (`Shelley/Rules/Deleg.hs` L374-426, L455-470): a MIR certificate
//!   pays or moves no more than the pot has left after the epoch's earlier ones.
//!
//! The epochs are preprod's: 4 of 21,600 slots, then 432,000 each. Counting every epoch as 432,000
//! slots puts the end of an epoch 1,641,600 slots too late, so no deadline was ever met.

use dugite_crypto::keys::PaymentSigningKey;
use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_ledger::validation::checks_run::genesis_rule_counts;
use dugite_ledger::validation::validate_transaction_with_context;
use dugite_ledger::{GenesisConfig, ShelleyGenesisTerms, SlotConfig, ValidationError};
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::block::{
    Block, BlockHeader, OperationalCert, Point, ProtocolVersion, Tip, VrfOutput,
};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash, Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, EpochNo, SlotNo};
use dugite_primitives::transaction::{
    Certificate, MIRSource, MIRTarget, OutputDatum, ProtocolParamUpdate, Transaction,
    TransactionInput, TransactionOutput, UpdateProposal, VKeyWitness,
};
use dugite_primitives::value::{Lovelace, Value};

const FEE: u64 = 200_000;
const INPUT_AMOUNT: u64 = 10_000_000;
const EPOCH: u64 = 10;
/// The first slot of epoch 11.
const NEXT_EPOCH: u64 = 4 * 21_600 + (EPOCH + 1 - 4) * 432_000;
/// `3k/f` for `k` = 2160 and `f` = 1/20.
const WINDOW: u64 = 129_600;
/// The first slot in which a MIR certificate is too late.
const MIR_TOO_LATE: u64 = NEXT_EPOCH - WINDOW;
/// The first slot in which an update is for the next epoch.
const VOTE_FOR_NEXT: u64 = NEXT_EPOCH - 2 * WINDOW;

const GENESIS_KEYS: [Hash28; 2] = [Hash([0x11; 28]), Hash([0x12; 28])];

fn key(seed: u8) -> PaymentSigningKey {
    PaymentSigningKey::from_bytes(&[seed; 32]).expect("a key")
}

fn spender() -> PaymentSigningKey {
    key(0x42)
}

/// The delegate of genesis key `i`.
fn delegate(i: u8) -> PaymentSigningKey {
    key(0x50 + i)
}

fn seed_input() -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([0xAA; 32]),
        index: 0,
    }
}

fn out(lovelace: u64) -> TransactionOutput {
    TransactionOutput {
        address: Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Testnet,
            payment: Credential::VerificationKey(spender().verification_key().hash()),
        }),
        value: Value::lovelace(lovelace),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

/// A transaction that is right but for what the test puts in it, signed by the owner of its
/// input and by `signers`.
fn tx(signers: &[PaymentSigningKey]) -> Transaction {
    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([0x5C; 32]));
    tx.era = Era::Shelley;
    tx.body.inputs = vec![seed_input()];
    tx.body.outputs = vec![out(INPUT_AMOUNT - FEE)];
    tx.body.fee = Lovelace(FEE);
    tx.witness_set.vkey_witnesses = std::iter::once(&spender())
        .chain(signers)
        .map(|sk| VKeyWitness {
            vkey: sk.verification_key().to_bytes().to_vec(),
            signature: sk.sign(tx.hash.as_bytes()),
        })
        .collect();
    tx
}

fn mir() -> Transaction {
    let mut tx = tx(&[delegate(0)]);
    tx.body.certificates = vec![Certificate::MoveInstantaneousRewards {
        source: MIRSource::Reserves,
        target: MIRTarget::StakeCredentials(vec![(
            Credential::VerificationKey(Hash28::from_bytes([0x33; 28])),
            1_000,
        )]),
    }];
    tx
}

fn update(epoch: u64, keys: &[Hash28], signers: &[PaymentSigningKey]) -> Transaction {
    let mut tx = tx(signers);
    let proposal = ProtocolParamUpdate::default();
    tx.body.update = Some(UpdateProposal {
        proposed_updates: keys
            .iter()
            .map(|k| (k.to_hash32_padded(), proposal.clone()))
            .collect(),
        epoch,
    });
    tx
}

/// An update by the first genesis key, with its delegate's signature.
fn good_update(epoch: u64) -> Transaction {
    update(epoch, &GENESIS_KEYS[..1], &[delegate(0)])
}

fn genesis() -> GenesisConfig {
    GenesisConfig {
        shelley: Some(ShelleyGenesisTerms {
            max_lovelace_supply: 45_000_000_000_000_000,
            epoch_length: 432_000,
            security_param: 2160,
            slot_config: SlotConfig::default(),
            update_quorum: 1,
            genesis_delegates: (0u8..2)
                .map(|i| {
                    (
                        GENESIS_KEYS[usize::from(i)].as_bytes().to_vec(),
                        delegate(i).verification_key().hash().as_bytes().to_vec(),
                        vec![i; 32],
                    )
                })
                .collect(),
            kes_key_lifetime: 62 * 129_600,
        }),
        genesis_hash: None,
        shelley_transition_epoch: 4,
        byron_epoch_length: 21_600,
        network_magic: 1,
        node_network: NetworkId::Testnet,
        conway_genesis_init: None,
        dijkstra_genesis: None,
        hard_fork_triggers: Default::default(),
    }
}

/// A Shelley ledger in [`EPOCH`], whose tip is one slot before `slot`.
fn ledger_before(slot: u64, genesis: Option<&GenesisConfig>) -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 2;
    params.protocol_version_minor = 0;
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    if let Some(genesis) = genesis {
        ledger.apply_genesis_config(genesis);
        assert_eq!(ledger.stability_window_3kf, WINDOW);
        assert_eq!(ledger.epoch_of_slot(slot), EPOCH);
    }
    ledger.epochs.reserves = Lovelace(1_000_000_000_000);
    ledger.utxo.utxo_set.insert(seed_input(), out(INPUT_AMOUNT));
    ledger.era = Era::Shelley;
    ledger.epoch = EpochNo(EPOCH);
    ledger.tip = Tip {
        point: Point::Specific(SlotNo(slot - 1), Hash32::ZERO),
        block_number: BlockNo(0),
    };
    ledger
}

fn block(slot: u64, tx: Transaction) -> Block {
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
            header_protocol: dugite_primitives::block::HeaderProtocol::TPraos,
            leios: None,
            block_number: BlockNo(1),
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
            protocol_version: ProtocolVersion { major: 2, minor: 0 },
            kes_signature: vec![],
        },
        transactions: vec![tx],
        era: Era::Shelley,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

fn apply_to(ledger: &mut LedgerState, slot: u64, tx: Transaction) -> Result<(), String> {
    ledger
        .apply_block(&block(slot, tx), BlockValidationMode::ValidateAll)
        .map_err(|e| e.to_string())
}

fn apply(slot: u64, tx: Transaction) -> Result<(), String> {
    apply_to(&mut ledger_before(slot, Some(&genesis())), slot, tx)
}

#[track_caller]
fn accepted(result: Result<(), String>) {
    if let Err(e) = result {
        panic!("refused: {e}");
    }
}

#[track_caller]
fn refused(result: Result<(), String>, why: &[&str]) {
    let e = result.expect_err("accepted");
    for w in why {
        assert!(e.contains(w), "no {w:?} in: {e}");
    }
}

/// What the mempool's context gives for `tx` at `slot`.
fn mempool_errors(ledger: &LedgerState, slot: u64, tx: &Transaction) -> Vec<ValidationError> {
    validate_transaction_with_context(
        tx,
        &ledger.utxo.utxo_set,
        &ledger.epochs.protocol_params,
        slot,
        300,
        None,
        ledger.mempool_validation_context(),
    )
    .err()
    .unwrap_or_default()
}

#[test]
fn a_mir_certificate_is_too_late_one_stability_window_before_the_epoch_ends() {
    let before = genesis_rule_counts();
    accepted(apply(MIR_TOO_LATE - 1, mir()));
    let deadline = format!("{MIR_TOO_LATE}");
    refused(apply(MIR_TOO_LATE, mir()), &[&deadline]);
    refused(apply(NEXT_EPOCH - 1, mir()), &[&deadline]);
    let after = genesis_rule_counts();
    assert!(after.mir_deadline >= before.mir_deadline + 3);
    assert!(after.mir_quorum >= before.mir_quorum + 3);

    let ledger = ledger_before(MIR_TOO_LATE, Some(&genesis()));
    let too_late = |slot| {
        mempool_errors(&ledger, slot, &mir())
            .iter()
            .any(|e| matches!(e, ValidationError::MIRCertificateTooLateInEpoch { .. }))
    };
    assert!(!too_late(MIR_TOO_LATE - 1) && too_late(MIR_TOO_LATE));
}

#[test]
fn an_update_names_the_epoch_of_its_voting_period() {
    let before = genesis_rule_counts();
    accepted(apply(VOTE_FOR_NEXT - 1, good_update(EPOCH)));
    accepted(apply(VOTE_FOR_NEXT, good_update(EPOCH + 1)));
    accepted(apply(NEXT_EPOCH - 1, good_update(EPOCH + 1)));
    let after = genesis_rule_counts();
    assert!(after.update_this_epoch > before.update_this_epoch);
    assert!(after.update_next_epoch >= before.update_next_epoch + 2);

    let wrong = "PPUpdateWrongEpoch";
    for epoch in [EPOCH - 1, EPOCH + 1] {
        let result = apply(VOTE_FOR_NEXT - 1, good_update(epoch));
        refused(result, &[wrong, "ForThisEpoch"]);
    }
    for epoch in [EPOCH, EPOCH + 2] {
        let result = apply(VOTE_FOR_NEXT, good_update(epoch));
        refused(result, &[wrong, "ForNextEpoch"]);
    }
}

#[test]
fn only_a_genesis_key_proposes_an_update() {
    let slot = VOTE_FOR_NEXT - 1;
    let both = update(EPOCH, &GENESIS_KEYS, &[delegate(0), delegate(1)]);
    accepted(apply(slot, both));

    // A key that is no genesis key, alone and beside one that is. A delegate's own hash is
    // no genesis key either.
    let stranger = Hash28::from_bytes([0x77; 28]);
    let a_delegate = delegate(0).verification_key().hash();
    for keys in [
        vec![stranger],
        vec![GENESIS_KEYS[0], stranger],
        vec![a_delegate],
    ] {
        let result = apply(slot, update(EPOCH, &keys, &[delegate(0), key(0x77)]));
        refused(result, &["NonGenesisUpdatePPUP"]);
    }
}

#[test]
fn the_delegate_of_every_proposing_genesis_key_signs() {
    let slot = VOTE_FOR_NEXT - 1;
    let hash = |i| delegate(i).verification_key().hash().to_hex();
    let missing = "genesis delegate";
    let nobody = update(EPOCH, &GENESIS_KEYS[..1], &[]);
    refused(apply(slot, nobody), &[missing, &hash(0)]);
    let one_of_two = update(EPOCH, &GENESIS_KEYS, &[delegate(0)]);
    refused(apply(slot, one_of_two), &[missing, &hash(1)]);
    let another = update(EPOCH, &GENESIS_KEYS[..1], &[delegate(1)]);
    refused(apply(slot, another), &[missing, &hash(0)]);
}

/// The delegates are the ledger's, not the genesis file's: after a genesis key has moved to a
/// new delegate, that one signs. Applying the genesis configuration again, as a restart does,
/// keeps it.
#[test]
fn a_changed_delegate_signs_instead_of_the_one_in_the_genesis_file() {
    let slot = VOTE_FOR_NEXT - 1;
    let new = key(0x60);
    let moved = || {
        let mut ledger = ledger_before(slot, Some(&genesis()));
        let entry = (new.verification_key().hash(), Hash32::ZERO);
        ledger.genesis_delegates.insert(GENESIS_KEYS[0], entry);
        ledger.apply_genesis_config(&genesis());
        ledger
    };
    let by = |signer| update(EPOCH, &GENESIS_KEYS[..1], &[signer]);
    accepted(apply_to(&mut moved(), slot, by(key(0x60))));
    let result = apply_to(&mut moved(), slot, by(delegate(0)));
    refused(result, &["genesis delegate"]);
}

/// UTXOW judges both tags; DELEG and PPUP only a transaction that is valid.
#[test]
fn an_invalid_transaction_needs_the_delegates_signature_and_nothing_else_of_these() {
    let mut ledger = ledger_before(MIR_TOO_LATE, Some(&genesis()));
    ledger.epochs.protocol_params.protocol_version_major = 7;
    ledger.era = Era::Babbage;
    let keys = [GENESIS_KEYS[0], Hash28::from_bytes([0x77; 28])];
    let mut tx = update(EPOCH + 5, &keys, &[]);
    tx.era = Era::Babbage;
    tx.body.certificates = mir().body.certificates;

    let of_these = |tx: &Transaction| {
        let errors = mempool_errors(&ledger, MIR_TOO_LATE, tx);
        let has = |f: fn(&ValidationError) -> bool| errors.iter().any(f);
        [
            has(|e| matches!(e, ValidationError::MissingGenesisDelegateWitness(_))),
            has(|e| matches!(e, ValidationError::MIRCertificateTooLateInEpoch { .. })),
            has(|e| matches!(e, ValidationError::NonGenesisUpdatePPUP { .. })),
            has(|e| matches!(e, ValidationError::PPUpdateWrongEpoch { .. })),
        ]
    };
    assert_eq!(of_these(&tx), [true; 4], "valid");
    tx.is_valid = false;
    assert_eq!(of_these(&tx), [true, false, false, false], "invalid");
}

/// A genesis without delegates is a chain on which nobody proposes an update or signs for a MIR
/// certificate: an empty `dsGenDelegs` is a map like any other.
#[test]
fn a_chain_without_genesis_delegates_takes_no_update_and_no_mir_certificate() {
    let slot = VOTE_FOR_NEXT - 1;
    let mut nobody = genesis();
    let shelley = nobody.shelley.as_mut().expect("a Shelley genesis");
    shelley.genesis_delegates.clear();
    let apply = |tx| apply_to(&mut ledger_before(slot, Some(&nobody)), slot, tx);
    refused(apply(good_update(EPOCH)), &["NonGenesisUpdatePPUP"]);
    refused(apply(mir()), &["MIRInsufficientGenesisSigs"]);
}

/// Without a Shelley genesis nobody is refused for not being a genesis delegate the ledger does
/// not know, and there is no deadline to hold anyone to: neither is guessed.
#[test]
fn what_the_ledger_does_not_know_refuses_nothing() {
    let slot = VOTE_FOR_NEXT - 1;
    let ledger = ledger_before(slot, None);
    let unsigned = update(EPOCH, &[Hash28::from_bytes([0x77; 28])], &[]);
    let errors = mempool_errors(&ledger, slot, &unsigned);
    assert!(errors.is_empty(), "{errors:?}");

    let mut ledger = ledger_before(slot, None);
    let delegate_0 = delegate(0).verification_key().hash();
    ledger
        .genesis_delegates
        .insert(GENESIS_KEYS[0], (delegate_0, Hash32::ZERO));
    let errors = mempool_errors(&ledger, slot, &good_update(EPOCH + 5));
    assert!(errors.is_empty(), "{errors:?}");
}

/// The rewards of `amounts` (credential, lovelace) out of the reserves.
fn rewards(amounts: &[(u8, i64)]) -> Certificate {
    let credential = |i| Credential::VerificationKey(Hash28::from_bytes([i; 28]));
    let amounts = amounts.iter().map(|(i, amount)| (credential(*i), *amount));
    Certificate::MoveInstantaneousRewards {
        source: MIRSource::Reserves,
        target: MIRTarget::StakeCredentials(amounts.collect()),
    }
}

fn transfer(source: MIRSource, coin: u64) -> Certificate {
    Certificate::MoveInstantaneousRewards {
        source,
        target: MIRTarget::OtherAccountingPot(coin),
    }
}

/// The `n`th of a chain of transactions, each spending the one before it.
fn nth(n: u8, certificate: Certificate) -> Transaction {
    let hash = |n| Hash32::from_bytes([0x5C + n; 32]);
    let mut tx = Transaction::empty_with_hash(hash(n));
    tx.era = Era::Shelley;
    tx.body.fee = Lovelace(FEE);
    tx.body.outputs = vec![out(INPUT_AMOUNT - FEE * (u64::from(n) + 1))];
    tx.body.inputs = vec![match n {
        0 => seed_input(),
        n => TransactionInput {
            transaction_id: hash(n - 1),
            index: 0,
        },
    }];
    tx.witness_set.vkey_witnesses = [spender(), delegate(0)]
        .map(|sk| VKeyWitness {
            vkey: sk.verification_key().to_bytes().to_vec(),
            signature: sk.sign(tx.hash.as_bytes()),
        })
        .to_vec();
    tx.body.certificates = vec![certificate];
    tx
}

/// Apply `certificates` at protocol version `pv` to a ledger with 1,000 lovelace of reserves and
/// 500 of treasury, in every way an epoch can hold them: in one transaction, in one block and in
/// a block each. All give the same answer.
#[track_caller]
fn in_one_epoch(pv: u64, certificates: &[Certificate]) -> Result<(), String> {
    let slot = MIR_TOO_LATE - 100;
    let era = match pv {
        4 => Era::Mary,
        5 => Era::Alonzo,
        _ => Era::Shelley,
    };
    let ledger = || {
        let mut ledger = ledger_before(slot, Some(&genesis()));
        ledger.era = era;
        ledger.epochs.protocol_params.protocol_version_major = pv;
        ledger.epochs.reserves = Lovelace(1_000);
        ledger.epochs.treasury = Lovelace(500);
        ledger
    };
    // The `n`th block from `slot` on.
    let nth_block = |n: u8, transactions: Vec<Transaction>| {
        let mut block = block(slot + u64::from(n), tx(&[]));
        block.era = era;
        block.header.protocol_version.major = pv;
        block.header.block_number = BlockNo(u64::from(n) + 1);
        block.header.header_hash = Hash32::from_bytes([n + 1; 32]);
        block.header.prev_hash = Hash32::from_bytes([n; 32]);
        block.transactions = transactions;
        for tx in &mut block.transactions {
            tx.era = era;
        }
        block
    };
    let validate = |ledger: &mut LedgerState, block: Block| {
        ledger
            .apply_block(&block, BlockValidationMode::ValidateAll)
            .map_err(|e| e.to_string())
    };

    let mut in_one_tx = tx(&[delegate(0)]);
    in_one_tx.body.certificates = certificates.to_vec();
    let one_tx = validate(&mut ledger(), nth_block(0, vec![in_one_tx]));

    let txs = || (0u8..).zip(certificates).map(|(n, c)| nth(n, c.clone()));
    let one_block = validate(&mut ledger(), nth_block(0, txs().collect()));

    let mut chain = ledger();
    let mut blocks = (0u8..).zip(txs()).map(|(n, tx)| nth_block(n, vec![tx]));
    let blocks = blocks.try_for_each(|block| validate(&mut chain, block));

    assert_eq!(
        one_tx.is_ok(),
        one_block.is_ok(),
        "{one_tx:?} {one_block:?}"
    );
    assert_eq!(one_tx.is_ok(), blocks.is_ok(), "{one_tx:?} {blocks:?}");
    blocks
}

#[test]
fn the_rewards_of_an_epoch_do_not_exceed_the_pot() {
    let before = genesis_rule_counts();
    let short = "InsufficientForInstantaneousRewards";
    for pv in [2, 5] {
        accepted(in_one_epoch(
            pv,
            &[rewards(&[(1, 600)]), rewards(&[(2, 400)])],
        ));
        let result = in_one_epoch(pv, &[rewards(&[(1, 600)]), rewards(&[(2, 401)])]);
        refused(result, &[short, "required=1001", "available=1000"]);
    }
    // A second amount for the same credential replaces the first up to Mary and adds to it from
    // Alonzo on.
    let twice = [rewards(&[(1, 600)]), rewards(&[(1, 500)])];
    accepted(in_one_epoch(4, &twice));
    refused(in_one_epoch(5, &twice), &[short, "required=1100"]);
    assert!(genesis_rule_counts().mir_pots >= before.mir_pots + 36);
}

#[test]
fn a_transfer_does_not_exceed_what_the_epoch_leaves_of_the_pot() {
    use MIRSource::{Reserves, Treasury};
    let short = "InsufficientForTransferDELEG";
    accepted(in_one_epoch(
        5,
        &[rewards(&[(1, 600)]), transfer(Reserves, 400)],
    ));
    let result = in_one_epoch(5, &[rewards(&[(1, 600)]), transfer(Reserves, 401)]);
    refused(result, &[short, "requested=401", "available=400"]);
    // A transfer into the pot counts, one out of it too.
    accepted(in_one_epoch(
        5,
        &[transfer(Reserves, 100), transfer(Treasury, 600)],
    ));
    let result = in_one_epoch(5, &[transfer(Reserves, 100), transfer(Treasury, 601)]);
    refused(result, &[short, "available=600"]);
    let result = in_one_epoch(5, &[transfer(Reserves, 100), rewards(&[(1, 901)])]);
    refused(
        result,
        &["InsufficientForInstantaneousRewards", "available=900"],
    );
}

/// What counts is the epoch's reward out of the same pot, not what is in the account.
#[test]
fn a_negative_amount_takes_back_no_more_than_the_epoch_gave() {
    accepted(in_one_epoch(
        5,
        &[rewards(&[(1, 600)]), rewards(&[(1, -600)])],
    ));
    let result = in_one_epoch(5, &[rewards(&[(1, 600)]), rewards(&[(1, -601)])]);
    refused(result, &["MIRProducesNegativeUpdate"]);
    let account = Credential::VerificationKey(Hash28::from_bytes([1; 28])).to_typed_hash32();
    let slot = MIR_TOO_LATE - 100;
    let mut ledger = ledger_before(slot, Some(&genesis()));
    ledger.epochs.protocol_params.protocol_version_major = 5;
    ledger
        .certs
        .reward_accounts
        .insert(account, Lovelace(1_000));
    let result = apply_to(&mut ledger, slot, nth(0, rewards(&[(1, -1)])));
    refused(result, &["MIRProducesNegativeUpdate"]);
}

/// A replay applies the blocks it has validated before and judges none of this again.
#[test]
fn a_replay_does_not_judge() {
    let slot = MIR_TOO_LATE;
    let mut ledger = ledger_before(slot, Some(&genesis()));
    ledger
        .apply_block(&block(slot, mir()), BlockValidationMode::ApplyOnly)
        .unwrap_or_else(|e| panic!("{e}"));

    let mut ledger = ledger_before(slot - 1, Some(&genesis()));
    ledger.epochs.reserves = Lovelace(999);
    let more_than_there_is = block(slot - 1, nth(0, rewards(&[(1, 1_000)])));
    ledger
        .apply_block(&more_than_there_is, BlockValidationMode::ApplyOnly)
        .unwrap_or_else(|e| panic!("{e}"));
}
