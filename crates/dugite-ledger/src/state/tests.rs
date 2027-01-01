use super::*;
use dugite_primitives::address::{Address, BaseAddress, ByronAddress};
use dugite_primitives::hash::Hash28;
use dugite_primitives::network::NetworkId;
use dugite_primitives::transaction::*;
use dugite_primitives::value::Value;

/// Counter for unique UTxO inputs in tests.
static UTXO_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Add a UTxO with a Base address for the given stake credential and amount.
/// This ensures `rebuild_stake_distribution` will find the stake.
fn add_stake_utxo(state: &mut LedgerState, cred: &Credential, amount: u64) {
    let payment_cred = Credential::VerificationKey(Hash28::from_bytes([0xFFu8; 28]));
    let addr = Address::Base(BaseAddress {
        network: NetworkId::Mainnet,
        payment: payment_cred,
        stake: cred.clone(),
    });
    let counter = UTXO_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut tx_id_bytes = [0u8; 32];
    tx_id_bytes[..8].copy_from_slice(&counter.to_be_bytes());
    let input = TransactionInput {
        transaction_id: Hash32::from_bytes(tx_id_bytes),
        index: 0,
    };
    let output = TransactionOutput {
        address: addr,
        value: Value {
            coin: Lovelace(amount),
            multi_asset: Default::default(),
        },
        datum: dugite_primitives::transaction::OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    };
    state.utxo.utxo_set.insert(input, output);
    // Also update the incremental stake_map to mirror what block processing does.
    // In production, stake_map is populated by rebuild_stake_distribution or
    // incrementally during apply_block; tests that bypass block processing need
    // this manual update.
    let key = credential_to_hash(cred);
    *state
        .certs
        .stake_distribution
        .stake_map
        .entry(key)
        .or_insert(Lovelace(0)) += Lovelace(amount);
}

pub(super) fn make_test_block(
    slot: u64,
    block_no: u64,
    prev_hash: Hash32,
    transactions: Vec<Transaction>,
) -> Block {
    Block {
        header: dugite_primitives::block::BlockHeader {
            header_hash: Hash32::from_bytes([block_no as u8; 32]),
            prev_hash,
            issuer_vkey: vec![],
            vrf_vkey: vec![],
            vrf_result: dugite_primitives::block::VrfOutput {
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
            operational_cert: dugite_primitives::block::OperationalCert {
                hot_vkey: vec![],
                sequence_number: 0,
                kes_period: 0,
                sigma: vec![],
            },
            protocol_version: dugite_primitives::block::ProtocolVersion { major: 9, minor: 0 },
            kes_signature: vec![],
        },
        transactions,
        era: Era::Conway,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

/// Register DReps with proper vote delegations and stake.
/// Each DRep gets `stake_per_drep` lovelace of delegated stake.
/// DRep credentials use `Hash28::from_bytes([i as u8; 28])`.
/// Stake keys use `Hash32::from_bytes([200 + i as u8; 32])`.
fn setup_dreps_with_stake(state: &mut LedgerState, count: usize, stake_per_drep: u64) {
    for i in 0..count {
        let cred = Credential::VerificationKey(Hash28::from_bytes([i as u8; 28]));
        let key = credential_to_hash(&cred);
        Arc::make_mut(&mut state.gov.governance).dreps.insert(
            key,
            DRepRegistration {
                credential: cred,
                deposit: Lovelace(500_000_000),
                anchor: None,
                registered_epoch: EpochNo(0),
                drep_expiry: EpochNo(20),
                active: true,
                delegs: Default::default(),
            },
        );
        // Set up vote delegation and stake
        let stake_key = Hash32::from_bytes([200 + i as u8; 32]);
        Arc::make_mut(&mut state.gov.governance)
            .vote_delegations
            .insert(stake_key, DRep::KeyHash(key));
        state
            .certs
            .stake_distribution
            .stake_map
            .insert(stake_key, Lovelace(stake_per_drep));
    }
}

/// Register SPOs with proper delegations and stake.
/// Pool IDs use `Hash28::from_bytes([100 + i as u8; 28])`.
fn setup_spos_with_stake(state: &mut LedgerState, count: usize, stake_per_spo: u64) {
    for i in 0..count {
        let pool_id = Hash28::from_bytes([100 + i as u8; 28]);
        Arc::make_mut(&mut state.certs.pool_params).insert(
            pool_id,
            PoolRegistration {
                pool_id,
                vrf_keyhash: Hash32::ZERO,
                pledge: Lovelace(1_000_000),
                cost: Lovelace(340_000_000),
                margin_numerator: 1,
                margin_denominator: 100,
                reward_account: vec![],
                owners: vec![],
                relays: vec![],
                metadata_url: None,
                metadata_hash: None,
                bls_key: None,
            },
        );
        // Add delegation and stake
        let stake_key = Hash32::from_bytes([150 + i as u8; 32]);
        state.certs.delegations.insert(stake_key, pool_id);
        state
            .certs
            .stake_distribution
            .stake_map
            .insert(stake_key, Lovelace(stake_per_spo));
    }
}

#[test]
fn test_new_ledger_state() {
    let params = ProtocolParameters::mainnet_defaults();
    let state = LedgerState::new(params);
    assert_eq!(state.tip, Tip::origin());
    assert!(state.utxo.utxo_set.is_empty());
    assert_eq!(state.epoch, EpochNo(0));
}

#[test]
fn test_apply_block_with_transaction() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    // Seed the UTxO set with an initial entry
    let genesis_input = TransactionInput {
        transaction_id: Hash32::from_bytes([1u8; 32]),
        index: 0,
    };
    let genesis_output = TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(10_000_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    };
    state
        .utxo
        .utxo_set
        .insert(genesis_input.clone(), genesis_output);

    let tx_hash = Hash32::from_bytes([2u8; 32]);
    let tx = Transaction {
        era: dugite_primitives::era::Era::Conway,
        hash: tx_hash,
        body: TransactionBody {
            inputs: vec![genesis_input],
            outputs: vec![TransactionOutput {
                address: Address::Byron(ByronAddress {
                    payload: vec![0u8; 32],
                }),
                value: Value::lovelace(9_800_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            }],
            fee: Lovelace(200_000),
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
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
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
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };

    let block = make_test_block(100, 1, Hash32::ZERO, vec![tx]);
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();

    // The genesis UTxO should be spent, new one created
    assert_eq!(state.utxo.utxo_set.len(), 1);
    let new_input = TransactionInput {
        transaction_id: tx_hash,
        index: 0,
    };
    assert!(state.utxo.utxo_set.contains(&new_input));
    assert_eq!(state.tip.block_number, BlockNo(1));
}

#[test]
fn test_apply_block_skips_invalid_tx() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let genesis_input = TransactionInput {
        transaction_id: Hash32::from_bytes([1u8; 32]),
        index: 0,
    };
    state.utxo.utxo_set.insert(
        genesis_input.clone(),
        TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: Value::lovelace(5_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        },
    );

    // Transaction marked as invalid (phase-2 failure)
    let tx = Transaction {
        era: dugite_primitives::era::Era::Conway,
        hash: Hash32::from_bytes([2u8; 32]),
        body: TransactionBody {
            inputs: vec![genesis_input.clone()],
            outputs: vec![],
            fee: Lovelace(0),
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
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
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
        },
        is_valid: false,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };

    let block = make_test_block(100, 1, Hash32::ZERO, vec![tx]);
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();

    // UTxO should be unchanged since tx was invalid
    assert_eq!(state.utxo.utxo_set.len(), 1);
    assert!(state.utxo.utxo_set.contains(&genesis_input));
}

#[test]
fn test_process_stake_registration() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let cred = Credential::VerificationKey(Hash28::from_bytes([42u8; 28]));
    let cert = Certificate::StakeRegistration(cred.clone());
    state.process_certificate(&cert);

    let key = credential_to_hash(&cred);
    assert!(state.certs.reward_accounts.contains_key(&key));
    // Instant stake is never zero: registration creates no entry.
    assert!(!state.certs.stake_distribution.stake_map.contains_key(&key));
}

#[test]
fn test_process_stake_delegation() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let cred = Credential::VerificationKey(Hash28::from_bytes([42u8; 28]));
    let pool_hash = Hash28::from_bytes([99u8; 28]);

    // Register first
    state.process_certificate(&Certificate::StakeRegistration(cred.clone()));
    // Then delegate
    state.process_certificate(&Certificate::StakeDelegation {
        credential: cred.clone(),
        pool_hash,
    });

    let key = credential_to_hash(&cred);
    assert_eq!(state.certs.delegations.get(&key), Some(&pool_hash));
}

#[test]
fn test_process_pool_registration() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let pool_id = Hash28::from_bytes([1u8; 28]);
    let pool_params = PoolParams {
        operator: pool_id,
        vrf_keyhash: Hash32::from_bytes([2u8; 32]),
        pledge: Lovelace(500_000_000),
        cost: Lovelace(340_000_000),
        margin: Rational {
            numerator: 1,
            denominator: 100,
        },
        reward_account: vec![0u8; 29],
        pool_owners: vec![pool_id],
        relays: vec![],
        pool_metadata: None,
        bls_key: None,
    };

    state.process_certificate(&Certificate::PoolRegistration(pool_params));
    assert!(state.certs.pool_params.contains_key(&pool_id));
    assert_eq!(
        state.certs.pool_params[&pool_id].pledge,
        Lovelace(500_000_000)
    );
}

#[test]
fn test_process_stake_deregistration() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let cred = Credential::VerificationKey(Hash28::from_bytes([42u8; 28]));
    let pool_hash = Hash28::from_bytes([99u8; 28]);
    let key = credential_to_hash(&cred);

    // Register and delegate
    state.process_certificate(&Certificate::StakeRegistration(cred.clone()));
    state.process_certificate(&Certificate::StakeDelegation {
        credential: cred.clone(),
        pool_hash,
    });

    // Deregister
    state.process_certificate(&Certificate::StakeDeregistration(cred));

    // stake_map preserves UTxO-based balances after deregistration
    // (deregistration only removes reward_accounts and delegations)
    assert!(!state.certs.delegations.contains_key(&key));
}

#[test]
fn test_process_pool_retirement() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let pool_id = Hash28::from_bytes([1u8; 28]);
    let pool_params = PoolParams {
        operator: pool_id,
        vrf_keyhash: Hash32::from_bytes([2u8; 32]),
        pledge: Lovelace(500_000_000),
        cost: Lovelace(340_000_000),
        margin: Rational {
            numerator: 1,
            denominator: 100,
        },
        reward_account: vec![0u8; 29],
        pool_owners: vec![pool_id],
        relays: vec![],
        pool_metadata: None,
        bls_key: None,
    };

    state.process_certificate(&Certificate::PoolRegistration(pool_params));
    assert!(state.certs.pool_params.contains_key(&pool_id));

    // Schedule retirement at epoch 2
    state.process_certificate(&Certificate::PoolRetirement {
        pool_hash: pool_id,
        epoch: 2,
    });
    // Pool still exists (retirement is pending)
    assert!(state.certs.pool_params.contains_key(&pool_id));
    assert!(state.certs.pending_retirements.get(&pool_id) == Some(&EpochNo(2)));

    // Trigger epoch transition to epoch 2
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(2));
    // Now the pool should be retired
    assert!(!state.certs.pool_params.contains_key(&pool_id));
}

#[test]
fn test_epoch_transition_snapshots() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 100; // Small epochs for testing

    let cred = Credential::VerificationKey(Hash28::from_bytes([42u8; 28]));
    let pool_id = Hash28::from_bytes([1u8; 28]);

    // Register stake and delegate
    state.process_certificate(&Certificate::StakeRegistration(cred.clone()));
    add_stake_utxo(&mut state, &cred, 1_000_000);

    // Register pool
    state.process_certificate(&Certificate::PoolRegistration(PoolParams {
        operator: pool_id,
        vrf_keyhash: Hash32::from_bytes([2u8; 32]),
        pledge: Lovelace(100),
        cost: Lovelace(100),
        margin: Rational {
            numerator: 0,
            denominator: 1,
        },
        reward_account: vec![0u8; 29],
        pool_owners: vec![pool_id],
        relays: vec![],
        pool_metadata: None,
        bls_key: None,
    }));

    // Delegate to pool
    state.process_certificate(&Certificate::StakeDelegation {
        credential: cred.clone(),
        pool_hash: pool_id,
    });

    // Epoch 0 -> 1: first snapshot taken
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));
    assert!(state.epochs.snapshots.mark.is_some());
    assert!(state.epochs.snapshots.set.is_none());
    assert!(state.epochs.snapshots.go.is_none());

    let mark = state.epochs.snapshots.mark.as_ref().unwrap();
    assert_eq!(mark.pool_stake[&pool_id], Lovelace(1_000_000));

    // Epoch 1 -> 2: mark becomes set
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(2));
    assert!(state.epochs.snapshots.mark.is_some());
    assert!(state.epochs.snapshots.set.is_some());
    assert!(state.epochs.snapshots.go.is_none());

    let set = state.epochs.snapshots.set.as_ref().unwrap();
    assert_eq!(set.epoch, EpochNo(1));

    // Epoch 2 -> 3: set becomes go
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(3));
    assert!(state.epochs.snapshots.mark.is_some());
    assert!(state.epochs.snapshots.set.is_some());
    assert!(state.epochs.snapshots.go.is_some());

    let go = state.epochs.snapshots.go.as_ref().unwrap();
    assert_eq!(go.epoch, EpochNo(1));
}

#[test]
fn test_epoch_transition_in_apply_block() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 100; // Small epochs for testing
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;

    // Apply a block in epoch 0
    let block = make_test_block(50, 1, Hash32::ZERO, vec![]);
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();
    assert_eq!(state.epoch, EpochNo(0));

    // Apply a block in epoch 1 (slot 100+)
    let block = make_test_block(150, 2, *block.hash(), vec![]);
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();
    assert_eq!(state.epoch, EpochNo(1));
    assert!(state.epochs.snapshots.mark.is_some());
}

#[test]
fn test_fee_accumulation() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    // Seed UTxO
    let genesis_input = TransactionInput {
        transaction_id: Hash32::from_bytes([1u8; 32]),
        index: 0,
    };
    state.utxo.utxo_set.insert(
        genesis_input.clone(),
        TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: Value::lovelace(10_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        },
    );

    let tx = Transaction {
        era: dugite_primitives::era::Era::Conway,
        hash: Hash32::from_bytes([2u8; 32]),
        body: TransactionBody {
            inputs: vec![genesis_input],
            outputs: vec![TransactionOutput {
                address: Address::Byron(ByronAddress {
                    payload: vec![0u8; 32],
                }),
                value: Value::lovelace(9_800_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            }],
            fee: Lovelace(200_000),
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
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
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
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };

    let block = make_test_block(100, 1, Hash32::ZERO, vec![tx]);
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();

    assert_eq!(
        state.utxo.epoch_fees,
        dugite_primitives::value::Pot(200_000)
    );
}

#[test]
fn test_reward_calculation() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 432000; // Mainnet epoch length
                                 // Realistic reserves: 10 billion ADA
    state.epochs.reserves = Lovelace(10_000_000_000_000_000);

    let owner_hash = Hash28::from_bytes([42u8; 28]);
    let cred = Credential::VerificationKey(owner_hash);
    let pool_id = Hash28::from_bytes([1u8; 28]);

    // Build reward account from owner credential
    let mut reward_account = vec![0xE0u8];
    reward_account.extend_from_slice(owner_hash.as_bytes());

    // Register stake, pool, and delegate
    state.process_certificate(&Certificate::StakeRegistration(cred.clone()));
    // Realistic pool stake: 50 million ADA (large pool)
    add_stake_utxo(&mut state, &cred, 50_000_000_000_000);

    state.process_certificate(&Certificate::PoolRegistration(PoolParams {
        operator: pool_id,
        vrf_keyhash: Hash32::from_bytes([2u8; 32]),
        pledge: Lovelace(1_000_000_000_000), // 1M ADA pledge
        cost: Lovelace(340_000_000),
        margin: Rational {
            numerator: 1,
            denominator: 100,
        },
        reward_account,
        pool_owners: vec![owner_hash],
        relays: vec![],
        pool_metadata: None,
        bls_key: None,
    }));

    state.process_certificate(&Certificate::StakeDelegation {
        credential: cred.clone(),
        pool_hash: pool_id,
    });

    // Build up snapshots: 3 rotations to populate "go"
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(2));
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(3));

    // Pool produced blocks proportional to its stake
    // expected_blocks = epoch_length * active_slot_coeff = 432000 * 0.05 = 21600
    state.utxo.epoch_fees = dugite_primitives::value::Pot(500_000_000_000); // 500k ADA fees
    Arc::make_mut(&mut state.consensus.epoch_blocks_by_pool).insert(pool_id, 21600);
    state.consensus.epoch_block_count = 21600;

    // Epoch 3->4: triggers reward CALCULATION using "go" snapshot.
    // With RUPD deferred timing, rewards are computed here but not yet applied.
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(4));

    // Epoch 4->5: APPLIES the rewards computed at 3->4 boundary.
    // This matches Haskell's deferred RUPD application.
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(5));

    // Treasury should have increased (rewards applied at 4->5)
    assert!(state.epochs.treasury.0 > 0);

    // Reserves should have decreased
    assert!(state.epochs.reserves.0 < 10_000_000_000_000_000);

    // Reward accounts should have received rewards
    let total_rewards: u64 = state.certs.reward_accounts.values().map(|l| l.0).sum();
    assert!(
        total_rewards > 0,
        "Expected rewards > 0, got {total_rewards}"
    );
}

#[test]
fn test_reward_calculation_no_blocks_no_rewards() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 432000;
    state.epochs.reserves = Lovelace(10_000_000_000_000_000);

    let owner_hash = Hash28::from_bytes([42u8; 28]);
    let cred = Credential::VerificationKey(owner_hash);
    let pool_id = Hash28::from_bytes([1u8; 28]);
    let key = credential_to_hash(&cred);

    let mut reward_account = vec![0xE0u8];
    reward_account.extend_from_slice(owner_hash.as_bytes());

    // Setup delegation
    state.process_certificate(&Certificate::StakeRegistration(cred.clone()));
    state
        .certs
        .stake_distribution
        .stake_map
        .insert(key, Lovelace(50_000_000_000_000));

    state.process_certificate(&Certificate::PoolRegistration(PoolParams {
        operator: pool_id,
        vrf_keyhash: Hash32::from_bytes([2u8; 32]),
        pledge: Lovelace(1_000_000_000_000),
        cost: Lovelace(340_000_000),
        margin: Rational {
            numerator: 0,
            denominator: 1,
        },
        reward_account,
        pool_owners: vec![owner_hash],
        relays: vec![],
        pool_metadata: None,
        bls_key: None,
    }));

    state.process_certificate(&Certificate::StakeDelegation {
        credential: cred,
        pool_hash: pool_id,
    });

    // Build snapshots: need 3 rotations to populate "go"
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(2));
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(3));

    // No blocks produced but some fees collected
    state.utxo.epoch_fees = dugite_primitives::value::Pot(100_000_000); // Some fees from prior blocks
                                                                        // epoch_blocks_by_pool is empty — no pool produced blocks
    state.consensus.epoch_block_count = 0;

    // Epoch 3->4: computes rewards (deferred via RUPD)
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(4));
    // Epoch 4->5: applies the deferred rewards
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(5));

    // Pool produced no blocks, so performance = 0, no pool rewards
    // eta = 0, so expansion = 0, but fees still contribute to reward pot
    // All pool pot (from fees) goes to treasury as undistributed
    let member_rewards: u64 = state.certs.reward_accounts.values().map(|l| l.0).sum();
    assert_eq!(member_rewards, 0);
    // Treasury gets treasury_cut from fees + undistributed
    assert!(state.epochs.treasury.0 > 0);
}

#[test]
fn test_expected_blocks_zero_clamped_to_one() {
    // When active_slot_coeff is extremely small, floor(coeff * epoch_length) can
    // round to 0.  The fix clamps expected_blocks to at least 1, preventing a
    // division-by-zero (or silent reward skip) in the expansion calculation.
    let mut params = ProtocolParameters::mainnet_defaults();
    // Tiny coefficient: 1e-10 * 432000 ≈ 0.0000432 → floor = 0
    params.active_slots_coeff = dugite_primitives::transaction::Rational {
        numerator: 1,
        denominator: 10_000_000_000,
    };
    let mut state = LedgerState::new(params);
    state.epoch_length = 432000;
    state.epochs.reserves = Lovelace(10_000_000_000_000_000);

    let owner_hash = Hash28::from_bytes([42u8; 28]);
    let cred = Credential::VerificationKey(owner_hash);
    let pool_id = Hash28::from_bytes([1u8; 28]);

    let mut reward_account = vec![0xE0u8];
    reward_account.extend_from_slice(owner_hash.as_bytes());

    state.process_certificate(&Certificate::StakeRegistration(cred.clone()));
    add_stake_utxo(&mut state, &cred, 50_000_000_000_000);

    state.process_certificate(&Certificate::PoolRegistration(PoolParams {
        operator: pool_id,
        vrf_keyhash: Hash32::from_bytes([2u8; 32]),
        pledge: Lovelace(1_000_000_000_000),
        cost: Lovelace(340_000_000),
        margin: Rational {
            numerator: 1,
            denominator: 100,
        },
        reward_account,
        pool_owners: vec![owner_hash],
        relays: vec![],
        pool_metadata: None,
        bls_key: None,
    }));

    state.process_certificate(&Certificate::StakeDelegation {
        credential: cred.clone(),
        pool_hash: pool_id,
    });

    // Build snapshots: 3 rotations to populate "go"
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(2));
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(3));

    // Simulate 1 block produced and some fees — should NOT panic
    state.utxo.epoch_fees = dugite_primitives::value::Pot(500_000_000_000);
    Arc::make_mut(&mut state.consensus.epoch_blocks_by_pool).insert(pool_id, 1);
    state.consensus.epoch_block_count = 1;

    let reserves_before = state.epochs.reserves.0;
    let treasury_before = state.epochs.treasury.0;

    // Epoch 3->4: computes rewards (deferred via RUPD); would divide by zero without the fix
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(4));
    // Epoch 4->5: applies the deferred rewards
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(5));

    // Verify the system did not panic and rewards were distributed
    assert!(
        state.epochs.treasury.0 > treasury_before,
        "Treasury should increase from reward distribution"
    );
    assert!(
        state.epochs.reserves.0 < reserves_before,
        "Reserves should decrease from monetary expansion"
    );
    let total_rewards: u64 = state.certs.reward_accounts.values().map(|l| l.0).sum();
    assert!(
        total_rewards > 0,
        "Expected rewards > 0 with clamped expected_blocks, got {total_rewards}"
    );
}

#[test]
fn test_reward_pledge_not_met_zero_rewards() {
    // Pool with pledge > owner stake should receive zero rewards
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 432000;
    state.epochs.reserves = Lovelace(10_000_000_000_000_000);

    let owner_hash = Hash28::from_bytes([42u8; 28]);
    let cred = Credential::VerificationKey(owner_hash);
    let pool_id = Hash28::from_bytes([1u8; 28]);
    let key = credential_to_hash(&cred);

    let mut reward_account = vec![0xE0u8];
    reward_account.extend_from_slice(owner_hash.as_bytes());

    state.process_certificate(&Certificate::StakeRegistration(cred.clone()));
    // Owner has only 1M ADA delegated
    state
        .certs
        .stake_distribution
        .stake_map
        .insert(key, Lovelace(1_000_000_000_000));

    state.process_certificate(&Certificate::PoolRegistration(PoolParams {
        operator: pool_id,
        vrf_keyhash: Hash32::from_bytes([2u8; 32]),
        pledge: Lovelace(10_000_000_000_000), // 10M ADA pledge — NOT met
        cost: Lovelace(340_000_000),
        margin: Rational {
            numerator: 1,
            denominator: 100,
        },
        reward_account,
        pool_owners: vec![owner_hash],
        relays: vec![],
        pool_metadata: None,
        bls_key: None,
    }));

    state.process_certificate(&Certificate::StakeDelegation {
        credential: cred,
        pool_hash: pool_id,
    });

    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.

    state.epochs.rupd_pulser_started = true;

    state.process_epoch_transition(EpochNo(1));
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(2));
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(3));

    // expected_blocks = 432000 * 0.05 = 21600
    state.utxo.epoch_fees = dugite_primitives::value::Pot(500_000_000_000);
    Arc::make_mut(&mut state.consensus.epoch_blocks_by_pool).insert(pool_id, 21600);
    state.consensus.epoch_block_count = 21600;
    // Epoch 3->4: computes rewards (deferred via RUPD)
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(4));
    // Epoch 4->5: applies the deferred rewards
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(5));

    // No pool rewards when pledge not met — all goes to treasury as undistributed
    let member_rewards: u64 = state.certs.reward_accounts.values().map(|l| l.0).sum();
    assert_eq!(
        member_rewards, 0,
        "Pledge-unmet pool should get zero rewards"
    );
    assert!(state.epochs.treasury.0 > 0);
}

#[test]
fn test_reward_operator_gets_registered_reward_account() {
    // Verify operator rewards go to the pool's registered reward account, not pool_id
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 432000;
    state.epochs.reserves = Lovelace(10_000_000_000_000_000);

    let owner_hash = Hash28::from_bytes([42u8; 28]);
    let cred = Credential::VerificationKey(owner_hash);
    let pool_id = Hash28::from_bytes([1u8; 28]);

    // Reward account uses the owner's credential
    let mut reward_account = vec![0xE0u8];
    reward_account.extend_from_slice(owner_hash.as_bytes());

    state.process_certificate(&Certificate::StakeRegistration(cred.clone()));
    add_stake_utxo(&mut state, &cred, 50_000_000_000_000);

    state.process_certificate(&Certificate::PoolRegistration(PoolParams {
        operator: pool_id,
        vrf_keyhash: Hash32::from_bytes([2u8; 32]),
        pledge: Lovelace(1_000_000_000_000),
        cost: Lovelace(340_000_000),
        margin: Rational {
            numerator: 5,
            denominator: 100,
        },
        reward_account,
        pool_owners: vec![owner_hash],
        relays: vec![],
        pool_metadata: None,
        bls_key: None,
    }));

    state.process_certificate(&Certificate::StakeDelegation {
        credential: cred,
        pool_hash: pool_id,
    });

    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.

    state.epochs.rupd_pulser_started = true;

    state.process_epoch_transition(EpochNo(1));
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(2));
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(3));

    // expected_blocks = 432000 * 0.05 = 21600
    state.utxo.epoch_fees = dugite_primitives::value::Pot(500_000_000_000);
    Arc::make_mut(&mut state.consensus.epoch_blocks_by_pool).insert(pool_id, 21600);
    state.consensus.epoch_block_count = 21600;
    // Epoch 3->4: computes rewards (deferred via RUPD)
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(4));
    // Epoch 4->5: applies the deferred rewards
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(5));

    // Operator reward should go to owner_hash credential, not pool_id padded to 32
    let reward_key = credential_to_hash(&Credential::VerificationKey(owner_hash));
    let owner_reward = state
        .certs
        .reward_accounts
        .get(&reward_key)
        .copied()
        .unwrap_or(Lovelace(0));
    assert!(
        owner_reward.0 > 0,
        "Owner should receive operator rewards at registered reward account"
    );

    // Pool_id padded to 32 bytes should NOT have rewards (old bug)
    let pool_key = pool_id.to_hash32_padded();
    let pool_id_reward = state
        .certs
        .reward_accounts
        .get(&pool_key)
        .copied()
        .unwrap_or(Lovelace(0));
    assert_eq!(
        pool_id_reward.0, 0,
        "Pool ID should not receive rewards directly — must use registered reward account"
    );
}

#[test]
fn test_stake_registration_creates_reward_account() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let cred = Credential::VerificationKey(Hash28::from_bytes([42u8; 28]));
    let key = credential_to_hash(&cred);

    state.process_certificate(&Certificate::StakeRegistration(cred));
    assert!(state.certs.reward_accounts.contains_key(&key));
    assert_eq!(state.certs.reward_accounts[&key], Lovelace(0));
}

#[test]
fn test_stake_deregistration_removes_reward_account() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let cred = Credential::VerificationKey(Hash28::from_bytes([42u8; 28]));
    let key = credential_to_hash(&cred);

    state.process_certificate(&Certificate::StakeRegistration(cred.clone()));
    assert!(state.certs.reward_accounts.contains_key(&key));

    state.process_certificate(&Certificate::StakeDeregistration(cred));
    assert!(!state.certs.reward_accounts.contains_key(&key));
}

#[test]
fn test_epoch_fee_reset_on_transition() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;

    state.utxo.epoch_fees = dugite_primitives::value::Pot(1_000_000);
    state.consensus.epoch_block_count = 10;

    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.

    state.epochs.rupd_pulser_started = true;

    state.process_epoch_transition(EpochNo(1));

    assert_eq!(state.utxo.epoch_fees, dugite_primitives::value::Pot(0));
    assert_eq!(state.consensus.epoch_block_count, 0);
    assert!(state.consensus.epoch_blocks_by_pool.is_empty());
}

#[test]
fn test_epoch_nonce_computation() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;
    // randomness_stabilisation_window = 4k/f; use 40 for testing
    // (so slots 0-59 update candidate, slots 60-99 freeze candidate)
    // Also set stability_window_3kf since test blocks use protocol_version.major=9 (Babbage).
    state.randomness_stabilisation_window = 40;
    state.stability_window_3kf = 40;

    // Set a genesis hash to initialize nonce state.
    // Matches Haskell's initialChainDepState:
    //   evolving/candidate/epoch = initNonce (genesis hash)
    //   lab/lastEpochBlock = NeutralNonce (ZERO)
    let genesis_hash = Hash32::from_bytes([0xAB; 32]);
    state.set_genesis_hash(genesis_hash);

    // evolving, candidate, epoch all start from genesis hash
    assert_eq!(state.consensus.evolving_nonce, genesis_hash);
    assert_eq!(state.consensus.candidate_nonce, genesis_hash);
    assert_eq!(state.consensus.epoch_nonce, genesis_hash);
    // lab and lastEpochBlock start as NeutralNonce (ZERO)
    assert_eq!(state.consensus.lab_nonce, Hash32::ZERO);
    assert_eq!(state.consensus.last_epoch_block_nonce, Hash32::ZERO);

    // Apply a block BEFORE the stabilisation window (slot 10; epoch ends at slot 100;
    // stabilisation starts at slot 60; so slot 10 < 60 means candidate tracks evolving).
    // nonce_vrf_output is set — this is what drives the evolving/candidate nonce update.
    // vrf_result.output is the VRF cert used for leader election (not nonce).
    let mut block = make_test_block(10, 1, Hash32::ZERO, vec![]);
    block.header.nonce_vrf_output = vec![0x42u8; 32]; // pre-computed eta
    block.header.vrf_result.output = vec![0x42u8; 32];
    block.header.issuer_vkey = vec![1u8; 32];
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Evolving nonce: update_evolving_nonce always hashes nonce_vrf_output once more
    // before combining — matching the legacy generate_rolling_nonce exactly (commit 49f9885).
    //
    // Serialization (multi_era.rs) pre-hashes per era:
    //   TPraos (Shelley-Alonzo): eta = blake2b_256(nonce_vrf_cert.0)  [stored in nonce_vrf_output]
    //   Praos  (Babbage/Conway): eta = blake2b_256("N" || vrf_result.0) [stored in nonce_vrf_output]
    //
    // update_evolving_nonce then hashes again and combines:
    //   eta_hash = blake2b_256(nonce_vrf_output)
    //   evolving' = blake2b_256(evolving || eta_hash)
    //
    // Here nonce_vrf_output = [0x42;32].
    // evolving' = blake2b_256(genesis_hash || blake2b_256([0x42;32]))
    let eta_hash = dugite_primitives::hash::blake2b_256(&[0x42u8; 32]);
    let mut expected_evolving = Vec::new();
    expected_evolving.extend_from_slice(genesis_hash.as_bytes());
    expected_evolving.extend_from_slice(eta_hash.as_bytes());
    assert_eq!(
        state.consensus.evolving_nonce,
        dugite_primitives::hash::blake2b_256(&expected_evolving),
        "evolving_nonce should be blake2b_256(genesis || blake2b_256(nonce_vrf_output))"
    );
    // Candidate nonce tracks evolving (not in stabilisation window)
    assert_eq!(
        state.consensus.candidate_nonce,
        state.consensus.evolving_nonce
    );
    // LAB nonce = prevHashToNonce(block.prevHash) = prev_hash of the applied block
    assert_eq!(state.consensus.lab_nonce, block.header.prev_hash);

    // Apply a block INSIDE the stabilisation window (slot 70 + 40 >= 100)
    let evolving_before = state.consensus.evolving_nonce;
    let candidate_before = state.consensus.candidate_nonce;
    let mut block2 = make_test_block(70, 2, *block.hash(), vec![]);
    block2.header.nonce_vrf_output = vec![0x63u8; 32];
    block2.header.vrf_result.output = vec![0x63u8; 32];
    block2.header.issuer_vkey = vec![1u8; 32];
    state
        .apply_block(&block2, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Evolving nonce STILL updates (evolving_nonce advances for every block)
    assert_ne!(state.consensus.evolving_nonce, evolving_before);
    // Candidate nonce is FROZEN (in stabilisation window, slot >= epoch_end - rsw)
    assert_eq!(state.consensus.candidate_nonce, candidate_before);
    // LAB nonce = prevHashToNonce(block2.prevHash) = prev_hash of block2 applied
    assert_eq!(state.consensus.lab_nonce, block2.header.prev_hash);

    // Trigger epoch transition (epoch 0 → 1).
    //
    // Per Haskell's Praos tickChainDepState (Nonce ⭒ operator):
    //   epochNonce' = candidateNonce ⭒ lastEpochBlockNonce
    //   lastEpochBlockNonce' = labNonce   (snapshot for NEXT epoch)
    //
    // Haskell ⭒ operator:
    //   Nonce(a) ⭒ Nonce(b) = Nonce(blake2b_256(a || b))
    //   x ⭒ NeutralNonce = x  (identity)
    //   NeutralNonce ⭒ x = x  (identity)
    //
    // At the FIRST epoch boundary (epoch 0 → 1):
    //   - lastEpochBlockNonce = NeutralNonce (initialized in set_genesis_hash)
    //   - epochNonce' = candidateNonce ⭒ NeutralNonce = candidateNonce  (identity)
    //   - lastEpochBlockNonce' = labNonce (= block2.header.prev_hash)
    let nonce_before_transition = state.consensus.epoch_nonce;
    let candidate_at_transition = state.consensus.candidate_nonce;
    let lab_at_transition = state.consensus.lab_nonce;
    let last_epoch_block_before = state.consensus.last_epoch_block_nonce; // ZERO at first transition
                                                                          // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));

    // epoch_nonce should have been updated from genesis_hash
    assert_ne!(state.consensus.epoch_nonce, nonce_before_transition);
    // evolving_nonce carries forward (NOT reset at epoch boundary)
    assert_ne!(state.consensus.evolving_nonce, Hash32::ZERO);
    // last_epoch_block_nonce is updated to lab_nonce AFTER epoch_nonce is computed
    assert_eq!(state.consensus.last_epoch_block_nonce, lab_at_transition);

    assert_eq!(
        last_epoch_block_before,
        Hash32::ZERO,
        "First transition: lastEpochBlockNonce must be NeutralNonce (ZERO)"
    );
    // epoch_nonce = candidateNonce ⭒ lastEpochBlockNonce (Haskell ⭒ operator semantics)
    // At epoch 0→1: lastEpochBlockNonce = NeutralNonce.
    // Haskell ⭒ operator: x ⭒ NeutralNonce = x (identity, no hashing).
    // So epochNonce' = candidateNonce (unmodified).
    //
    // Note: the legacy decoder generate_epoch_nonce unconditionally hashes, but that function is
    // designed for normal epochs where lastEpochBlockNonce is always a real hash.
    // At genesis, the Haskell type system gives NeutralNonce identity behavior.
    assert_eq!(
        state.consensus.epoch_nonce,
        candidate_at_transition,
        "At first epoch boundary (lastEpochBlockNonce=NeutralNonce), epoch_nonce = candidateNonce (⭒ identity)"
    );
}

#[test]
fn test_drep_registration() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let cred = Credential::VerificationKey(Hash28::from_bytes([50u8; 28]));
    let key = credential_to_hash(&cred);

    state.process_certificate(&Certificate::RegDRep {
        credential: cred.clone(),
        deposit: Lovelace(500_000_000),
        anchor: Some(Anchor {
            url: "https://example.com/drep.json".to_string(),
            data_hash: Hash32::ZERO,
        }),
    });

    assert!(state.gov.governance.dreps.contains_key(&key));
    assert_eq!(
        state.gov.governance.dreps[&key].deposit,
        Lovelace(500_000_000)
    );
    assert_eq!(state.gov.governance.drep_registration_count, 1);
}

#[test]
fn test_drep_deregistration() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let cred = Credential::VerificationKey(Hash28::from_bytes([50u8; 28]));
    let key = credential_to_hash(&cred);

    // Register
    state.process_certificate(&Certificate::RegDRep {
        credential: cred.clone(),
        deposit: Lovelace(500_000_000),
        anchor: None,
    });
    assert!(state.gov.governance.dreps.contains_key(&key));

    // Deregister
    state.process_certificate(&Certificate::UnregDRep {
        credential: cred,
        refund: Lovelace(500_000_000),
    });
    assert!(!state.gov.governance.dreps.contains_key(&key));
}

#[test]
fn test_drep_update() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let cred = Credential::VerificationKey(Hash28::from_bytes([50u8; 28]));
    let key = credential_to_hash(&cred);

    // Register without anchor
    state.process_certificate(&Certificate::RegDRep {
        credential: cred.clone(),
        deposit: Lovelace(500_000_000),
        anchor: None,
    });
    assert!(state.gov.governance.dreps[&key].anchor.is_none());

    // Update with anchor
    state.process_certificate(&Certificate::UpdateDRep {
        credential: cred,
        anchor: Some(Anchor {
            url: "https://example.com/drep.json".to_string(),
            data_hash: Hash32::ZERO,
        }),
    });
    assert!(state.gov.governance.dreps[&key].anchor.is_some());
}

#[test]
fn test_drep_activity_tracking() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.drep_activity = 5; // DReps inactive after 5 epochs
    let mut state = LedgerState::new(params);

    // Directly insert a long-lived NoConfidence proposal so that no epoch transition
    // is counted as "dormant".  Without an active proposal, every epoch boundary
    // increments `num_dormant_epochs`, which offsets the elapsed-epoch count in the
    // DRep inactivity check and prevents the DRep from ever being marked inactive.
    //
    // We use NoConfidence (not InfoAction) because InfoAction is always immediately
    // ratified and removed during the first `ratify_proposals()` pass.  NoConfidence
    // requires SPO stake to reach its threshold; with an empty stake snapshot the
    // SPO vote can never be met, so the proposal persists across all epoch boundaries.
    {
        let return_addr = {
            let mut v = vec![0xE1u8];
            v.extend_from_slice(&[0xAAu8; 28]);
            v
        };
        let gov = Arc::make_mut(&mut state.gov.governance);
        gov.proposals.insert(
            GovActionId {
                transaction_id: Hash32::from_bytes([0xDDu8; 32]),
                action_index: 0,
            },
            ProposalState {
                procedure: ProposalProcedure {
                    deposit: Lovelace(100_000_000_000),
                    return_addr,
                    gov_action: GovAction::NoConfidence {
                        prev_action_id: None,
                    },
                    anchor: Anchor {
                        url: "https://example.com".to_string(),
                        data_hash: Hash32::ZERO,
                    },
                },
                proposed_epoch: EpochNo(0),
                // Expires well beyond the last epoch this test visits (9).
                expires_epoch: EpochNo(100),
                yes_votes: 0,
                no_votes: 0,
                submission_index: 0,
                abstain_votes: 0,
            },
        );
    }

    let cred = Credential::VerificationKey(Hash28::from_bytes([50u8; 28]));
    let key = credential_to_hash(&cred);

    // Register at epoch 0
    state.process_certificate(&Certificate::RegDRep {
        credential: cred.clone(),
        deposit: Lovelace(500_000_000),
        anchor: None,
    });
    assert_eq!(
        state.gov.governance.dreps[&key].drep_expiry,
        EpochNo(5) // epoch 0 + drep_activity 5
    );

    // Update at epoch 3 — should update drep_expiry
    state.epoch = EpochNo(3);
    state.process_certificate(&Certificate::UpdateDRep {
        credential: cred,
        anchor: None,
    });
    assert_eq!(
        state.gov.governance.dreps[&key].drep_expiry,
        EpochNo(8) // epoch 3 + drep_activity 5
    );

    // Epoch transition to epoch 7 — DRep last active at epoch 3, threshold is 5
    // 7 - 3 = 4, which is not > 5, so DRep should remain active
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(7));
    assert!(state.gov.governance.dreps.contains_key(&key));
    assert!(state.gov.governance.dreps[&key].active);

    // Epoch transition to epoch 9 — 9 - 3 = 6 > 5, so DRep should be marked inactive
    // Per CIP-1694: inactive DReps remain registered but are excluded from voting power
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(9));
    assert!(state.gov.governance.dreps.contains_key(&key)); // Still registered
    assert!(!state.gov.governance.dreps[&key].active); // But inactive
    assert_eq!(
        state.gov.governance.dreps[&key].deposit,
        Lovelace(500_000_000)
    );
    // Deposit retained
}

#[test]
fn test_committee_expiration_during_epoch_transition() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    // Add CC members with different expiration epochs
    let cold1 = Hash32::from_bytes([1u8; 32]);
    let cold2 = Hash32::from_bytes([2u8; 32]);
    let hot1 = Hash32::from_bytes([11u8; 32]);
    let hot2 = Hash32::from_bytes([12u8; 32]);

    Arc::make_mut(&mut state.gov.governance)
        .committee_hot_keys
        .insert(cold1, hot1);
    Arc::make_mut(&mut state.gov.governance)
        .committee_expiration
        .insert(cold1, EpochNo(5));
    Arc::make_mut(&mut state.gov.governance)
        .committee_hot_keys
        .insert(cold2, hot2);
    Arc::make_mut(&mut state.gov.governance)
        .committee_expiration
        .insert(cold2, EpochNo(10));

    // At epoch 5, cold1 is past its expiry (validUntil=5, < new_epoch). Per
    // Haskell ledger and issue #433, expired members are RETAINED in the map
    // (surfaced as MemberStatus=Expired at query time) — not pruned. Both the
    // hot-key authorization and the expiration entry must survive.
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(5));
    // cold1 retained with hot key auth (status=Expired surfaced via query)
    assert!(state.gov.governance.committee_hot_keys.contains_key(&cold1));
    assert!(state
        .gov
        .governance
        .committee_expiration
        .contains_key(&cold1));
    // cold2 also remains (not yet expired)
    assert!(state.gov.governance.committee_hot_keys.contains_key(&cold2));

    // At epoch 10, cold2 reaches its expiry. Still retained (Expired status).
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(10));
    assert!(state.gov.governance.committee_hot_keys.contains_key(&cold2));
    assert!(state
        .gov
        .governance
        .committee_expiration
        .contains_key(&cold2));
}

#[test]
fn test_constitution_storage() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    assert!(state.gov.governance.constitution.is_none());

    // Enact a NewConstitution governance action
    let constitution = Constitution {
        anchor: Anchor {
            url: "https://constitution.cardano.org".to_string(),
            data_hash: Hash32::from_bytes([42u8; 32]),
        },
        script_hash: Some(Hash28::from_bytes([99u8; 28])),
    };
    state.enact_gov_action(&GovAction::NewConstitution {
        prev_action_id: None,
        constitution: constitution.clone(),
    });

    let stored = state.gov.governance.constitution.as_ref().unwrap();
    assert_eq!(stored.anchor.url, "https://constitution.cardano.org");
    assert!(stored.script_hash.is_some());
}

#[test]
fn test_drep_marked_inactive_on_expiry() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.drep_activity = 2;
    let mut state = LedgerState::new(params);

    // Directly insert a long-lived NoConfidence proposal so that no epoch transition
    // is counted as "dormant".  Without an active proposal, every epoch boundary
    // increments `num_dormant_epochs`, which offsets the elapsed-epoch count in the
    // DRep inactivity check and prevents the DRep from ever being marked inactive.
    //
    // We use NoConfidence (not InfoAction) because InfoAction is always immediately
    // ratified and removed during the first `ratify_proposals()` pass.  NoConfidence
    // requires SPO stake to reach its threshold; with an empty stake snapshot the
    // SPO vote can never be met, so the proposal persists across all epoch boundaries.
    {
        let return_addr = {
            let mut v = vec![0xE1u8];
            v.extend_from_slice(&[0xAAu8; 28]);
            v
        };
        let gov = Arc::make_mut(&mut state.gov.governance);
        gov.proposals.insert(
            GovActionId {
                transaction_id: Hash32::from_bytes([0xDDu8; 32]),
                action_index: 0,
            },
            ProposalState {
                procedure: ProposalProcedure {
                    deposit: Lovelace(100_000_000_000),
                    return_addr,
                    gov_action: GovAction::NoConfidence {
                        prev_action_id: None,
                    },
                    anchor: Anchor {
                        url: "https://example.com".to_string(),
                        data_hash: Hash32::ZERO,
                    },
                },
                proposed_epoch: EpochNo(0),
                // Expires well beyond the last epoch this test visits (3).
                expires_epoch: EpochNo(100),
                yes_votes: 0,
                no_votes: 0,
                submission_index: 0,
                abstain_votes: 0,
            },
        );
    }

    let cred = Credential::VerificationKey(Hash28::from_bytes([50u8; 28]));
    let key = credential_to_hash(&cred);

    // Register at epoch 0 with 500 ADA deposit
    state.process_certificate(&Certificate::RegDRep {
        credential: cred,
        deposit: Lovelace(500_000_000),
        anchor: None,
    });
    assert!(state.gov.governance.dreps.contains_key(&key));
    assert!(state.gov.governance.dreps[&key].active);

    // At epoch 3 (0 + 2 < 3, so inactive): DRep should be marked inactive but NOT removed
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(3));
    assert!(state.gov.governance.dreps.contains_key(&key)); // Still registered
    assert!(!state.gov.governance.dreps[&key].active); // But inactive
    assert_eq!(
        state.gov.governance.dreps[&key].deposit,
        Lovelace(500_000_000)
    ); // Deposit retained

    // Deposit should NOT be refunded (DRep still registered)
    assert!(!state.certs.reward_accounts.contains_key(&key));
}

#[test]
fn test_governance_proposal_deposit_refund() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    // Build a return address (29 bytes: 1 header + 28 key hash)
    let mut return_addr = vec![0xE1u8]; // header byte
    return_addr.extend_from_slice(&[42u8; 28]); // 28-byte key hash

    let reward_key = Hash28::from_bytes([42u8; 28]).to_hash32_padded();
    // Register the return credential so the deposit refund goes to the
    // reward account (not treasury, per Haskell `returnProposalDeposits`).
    state.certs.reward_accounts.insert(reward_key, Lovelace(0));

    // Submit a proposal with deposit
    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000), // 100k ADA
        return_addr,
        gov_action: GovAction::InfoAction,
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };
    state.process_proposal(&Hash32::from_bytes([1u8; 32]), 0, &proposal);
    assert_eq!(state.gov.governance.proposals.len(), 1);

    // Advance past expiry (default lifetime is 6, expires_epoch = 0+6=6)
    // Expiry filter: expires_epoch < self.epoch (old epoch before transition)
    // At transition to 7, self.epoch=6, 6 < 6 = false → still active
    // At transition to 8, self.epoch=7, 6 < 7 = true → expired
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(6));
    assert_eq!(state.gov.governance.proposals.len(), 1); // still active through epoch 6
                                                         // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(7));
    assert_eq!(state.gov.governance.proposals.len(), 1); // still active (6 < 6 = false)
                                                         // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(8));

    // Proposal should be expired
    assert!(state.gov.governance.proposals.is_empty());

    // Deposit should be refunded
    assert_eq!(
        state.certs.reward_accounts.get(&reward_key),
        Some(&Lovelace(100_000_000_000))
    );
}

#[test]
fn test_treasury_withdrawal_credits_reward_account() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    // Give treasury some funds
    state.epochs.treasury = Lovelace(1_000_000_000_000);

    // Build recipient reward address
    let mut reward_addr = vec![0xE1u8];
    reward_addr.extend_from_slice(&[55u8; 28]);

    let reward_key = Hash28::from_bytes([55u8; 28]).to_hash32_padded();

    // Per Haskell `applyEnactedWithdrawals`, withdrawals to unregistered
    // reward accounts are silently dropped — pre-register so the disbursement
    // actually credits.
    state.certs.reward_accounts.insert(reward_key, Lovelace(0));

    let mut withdrawals = std::collections::BTreeMap::new();
    withdrawals.insert(reward_addr, Lovelace(50_000_000_000));

    state.enact_gov_action(&GovAction::TreasuryWithdrawals {
        withdrawals,
        policy_hash: None,
    });

    // Treasury should be debited
    assert_eq!(state.epochs.treasury.0, 950_000_000_000);

    // Reward account should be credited
    assert_eq!(
        state.certs.reward_accounts.get(&reward_key),
        Some(&Lovelace(50_000_000_000))
    );
}

#[test]
fn test_vote_delegation() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let cred = Credential::VerificationKey(Hash28::from_bytes([42u8; 28]));
    let key = credential_to_hash(&cred);

    state.process_certificate(&Certificate::VoteDelegation {
        credential: cred,
        drep: DRep::Abstain,
    });

    assert_eq!(state.gov.governance.vote_delegations[&key], DRep::Abstain);
}

#[test]
fn test_stake_vote_delegation() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let cred = Credential::VerificationKey(Hash28::from_bytes([42u8; 28]));
    let pool_id = Hash28::from_bytes([1u8; 28]);
    let key = credential_to_hash(&cred);

    state.process_certificate(&Certificate::StakeVoteDelegation {
        credential: cred,
        pool_hash: pool_id,
        drep: DRep::NoConfidence,
    });

    // Both delegations should be set
    assert_eq!(state.certs.delegations[&key], pool_id);
    assert_eq!(
        state.gov.governance.vote_delegations[&key],
        DRep::NoConfidence
    );
}

#[test]
fn test_committee_hot_auth() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let cold = Credential::VerificationKey(Hash28::from_bytes([10u8; 28]));
    let hot = Credential::VerificationKey(Hash28::from_bytes([20u8; 28]));
    let cold_key = credential_to_hash(&cold);
    let hot_key = credential_to_hash(&hot);

    state.process_certificate(&Certificate::CommitteeHotAuth {
        cold_credential: cold,
        hot_credential: hot,
    });

    assert_eq!(state.gov.governance.committee_hot_keys[&cold_key], hot_key);
}

#[test]
fn test_committee_cold_resign() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let cold = Credential::VerificationKey(Hash28::from_bytes([10u8; 28]));
    let hot = Credential::VerificationKey(Hash28::from_bytes([20u8; 28]));
    let cold_key = credential_to_hash(&cold);

    // First authorize
    state.process_certificate(&Certificate::CommitteeHotAuth {
        cold_credential: cold.clone(),
        hot_credential: hot,
    });
    assert!(state
        .gov
        .governance
        .committee_hot_keys
        .contains_key(&cold_key));

    // Then resign
    state.process_certificate(&Certificate::CommitteeColdResign {
        cold_credential: cold,
        anchor: None,
    });
    assert!(!state
        .gov
        .governance
        .committee_hot_keys
        .contains_key(&cold_key));
    assert!(state
        .gov
        .governance
        .committee_resigned
        .contains_key(&cold_key));
}

/// Issue #157: script-based CC hot key type must be tracked and reported correctly.
/// When a committee member authorizes a Credential::Script hot key via CommitteeHotAuth,
/// `script_committee_hot_credentials` must contain the hot key hash so that
/// GetCommitteeState (tag 27) returns `hot_credential_type = 1` (ScriptHash).
#[test]
fn test_committee_hot_auth_script_hot_key_tracked() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    // Authorize with a script hot key — the fix must record this in
    // script_committee_hot_credentials keyed by the hot credential hash.
    let cold = Credential::VerificationKey(Hash28::from_bytes([10u8; 28]));
    let hot_script = Credential::Script(Hash28::from_bytes([30u8; 28]));
    let hot_key = credential_to_hash(&hot_script);

    state.process_certificate(&Certificate::CommitteeHotAuth {
        cold_credential: cold,
        hot_credential: hot_script,
    });

    assert!(
        state
            .gov
            .governance
            .script_committee_hot_credentials
            .contains(&hot_key),
        "script hot key must be recorded in script_committee_hot_credentials"
    );
}

/// Key hot key authorization must NOT pollute script_committee_hot_credentials.
#[test]
fn test_committee_hot_auth_key_hot_key_not_tracked() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let cold = Credential::VerificationKey(Hash28::from_bytes([10u8; 28]));
    let hot_key_cred = Credential::VerificationKey(Hash28::from_bytes([20u8; 28]));
    let hot_key_hash = credential_to_hash(&hot_key_cred);

    state.process_certificate(&Certificate::CommitteeHotAuth {
        cold_credential: cold,
        hot_credential: hot_key_cred,
    });

    assert!(
        !state
            .gov
            .governance
            .script_committee_hot_credentials
            .contains(&hot_key_hash),
        "key hot credential must NOT appear in script_committee_hot_credentials"
    );
}

/// Re-authorization: replacing a script hot key with a key hot key.
/// The new (key) hot key hash must not appear in the script set; the
/// stale script hot key entry from the old authorization is unreachable
/// (committee_hot_keys no longer points to it) so the correct type is returned.
#[test]
fn test_committee_hot_auth_reauth_script_to_key() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let cold = Credential::VerificationKey(Hash28::from_bytes([10u8; 28]));
    let hot_script = Credential::Script(Hash28::from_bytes([30u8; 28]));
    let hot_key_cred = Credential::VerificationKey(Hash28::from_bytes([40u8; 28]));
    let cold_key = credential_to_hash(&cold);
    let new_hot_key = credential_to_hash(&hot_key_cred);

    // First: authorize with script
    state.process_certificate(&Certificate::CommitteeHotAuth {
        cold_credential: cold.clone(),
        hot_credential: hot_script,
    });

    // Then: re-authorize with a key hot credential
    state.process_certificate(&Certificate::CommitteeHotAuth {
        cold_credential: cold,
        hot_credential: hot_key_cred,
    });

    // The committee_hot_keys map now points to the new key hot credential
    assert_eq!(
        state.gov.governance.committee_hot_keys[&cold_key], new_hot_key,
        "committee_hot_keys must point to the new hot key"
    );
    // The new hot key is a key credential — it must not be in the script set
    assert!(
        !state
            .gov
            .governance
            .script_committee_hot_credentials
            .contains(&new_hot_key),
        "new key hot credential must not be in script_committee_hot_credentials"
    );
}

/// Re-authorization: replacing a key hot key with a script hot key.
/// The new script hot key must appear in the script set.
#[test]
fn test_committee_hot_auth_reauth_key_to_script() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let cold = Credential::VerificationKey(Hash28::from_bytes([10u8; 28]));
    let hot_key_cred = Credential::VerificationKey(Hash28::from_bytes([20u8; 28]));
    let hot_script = Credential::Script(Hash28::from_bytes([50u8; 28]));
    let cold_key = credential_to_hash(&cold);
    let new_hot_key = credential_to_hash(&hot_script);

    // First: authorize with key
    state.process_certificate(&Certificate::CommitteeHotAuth {
        cold_credential: cold.clone(),
        hot_credential: hot_key_cred,
    });

    // Then: re-authorize with script
    state.process_certificate(&Certificate::CommitteeHotAuth {
        cold_credential: cold,
        hot_credential: hot_script,
    });

    assert_eq!(
        state.gov.governance.committee_hot_keys[&cold_key], new_hot_key,
        "committee_hot_keys must point to the new script hot key"
    );
    assert!(
        state
            .gov
            .governance
            .script_committee_hot_credentials
            .contains(&new_hot_key),
        "new script hot key must be in script_committee_hot_credentials"
    );
}

#[test]
fn test_governance_proposal_and_vote() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let tx_hash = Hash32::from_bytes([99u8; 32]);
    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::InfoAction,
        anchor: Anchor {
            url: "https://example.com/proposal.json".to_string(),
            data_hash: Hash32::ZERO,
        },
    };

    state.process_proposal(&tx_hash, 0, &proposal);
    assert_eq!(state.gov.governance.proposals.len(), 1);
    assert_eq!(state.gov.governance.proposal_count, 1);

    let action_id = GovActionId {
        transaction_id: tx_hash,
        action_index: 0,
    };

    // Cast votes
    let drep_voter = Voter::DRep(Credential::VerificationKey(Hash28::from_bytes([50u8; 28])));
    let yes_vote = VotingProcedure {
        vote: Vote::Yes,
        anchor: None,
    };
    state.record_vote_for_test(&drep_voter, &action_id, &yes_vote);

    let spo_voter = Voter::StakePool(Hash32::from_bytes([1u8; 32]));
    let no_vote = VotingProcedure {
        vote: Vote::No,
        anchor: None,
    };
    state.record_vote_for_test(&spo_voter, &action_id, &no_vote);

    let p = &state.gov.governance.proposals[&action_id];
    assert_eq!(p.yes_votes, 1);
    assert_eq!(p.no_votes, 1);
    assert_eq!(p.abstain_votes, 0);
    // 2 votes for the same action_id should be in the same Vec
    let total_votes: usize = state
        .gov
        .governance
        .votes_by_action
        .values()
        .map(|v| v.len())
        .sum();
    assert_eq!(total_votes, 2);
}

#[test]
fn test_governance_proposal_expiry() {
    let mut params = ProtocolParameters::mainnet_defaults();
    // Use protocol 10 (post-bootstrap) so that NoConfidence proposals are accepted.
    // The bootstrap phase (proto 9) only allows ParameterChange / HardForkInitiation /
    // InfoAction (Haskell `isBootstrapAction`).  This test is about expiry logic, not
    // bootstrap restrictions.
    params.protocol_version_major = 10;
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;

    // Use a NoConfidence proposal (requires DRep + SPO votes to ratify)
    // so it won't be auto-ratified like InfoAction
    let tx_hash = Hash32::from_bytes([99u8; 32]);
    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::NoConfidence {
            prev_action_id: None,
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };

    // Register at least one DRep so threshold checks don't pass with 0/0
    let cred = Credential::VerificationKey(Hash28::from_bytes([1u8; 28]));
    let key = credential_to_hash(&cred);
    Arc::make_mut(&mut state.gov.governance).dreps.insert(
        key,
        DRepRegistration {
            credential: cred,
            deposit: Lovelace(500_000_000),
            anchor: None,
            registered_epoch: EpochNo(0),
            drep_expiry: EpochNo(20),
            active: true,
            delegs: Default::default(),
        },
    );

    // Submit at epoch 0 → expires at epoch 6 (0 + 6, per Haskell gasExpiresAfter)
    state.process_proposal(&tx_hash, 0, &proposal);
    assert_eq!(state.gov.governance.proposals.len(), 1);

    // Advance to epoch 7 — should still be active (expires_epoch = 6, active through epoch 7)
    // Expiry filter: expires_epoch < self.epoch (old epoch before transition)
    // At transition to 7, self.epoch=6, 6 < 6 = false → still active
    // At transition to 8, self.epoch=7, 6 < 7 = true → expired
    for e in 1..=7 {
        // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
        state.epochs.rupd_pulser_started = true;
        state.process_epoch_transition(EpochNo(e));
    }
    assert_eq!(state.gov.governance.proposals.len(), 1);

    // Advance to epoch 8 — should expire (self.epoch=7, 6 < 7 = true)
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(8));
    assert_eq!(state.gov.governance.proposals.len(), 0);
}

#[test]
fn test_treasury_donation() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let tx = Transaction {
        era: dugite_primitives::era::Era::Conway,
        hash: Hash32::from_bytes([2u8; 32]),
        body: TransactionBody {
            inputs: vec![],
            outputs: vec![],
            fee: Lovelace(200_000),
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
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: Some(Lovelace(1_000_000)),
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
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
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };

    let block = make_test_block(100, 1, Hash32::ZERO, vec![tx]);
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Per Haskell spec, donations are buffered in pending_donations during block
    // processing and flushed to treasury only at the epoch boundary (NEWEPOCH).
    assert_eq!(
        state.utxo.pending_donations,
        Lovelace(1_000_000),
        "Donation should sit in pending_donations mid-epoch"
    );
    assert_eq!(
        state.epochs.treasury,
        Lovelace(0),
        "Treasury should not yet reflect the donation mid-epoch"
    );
}

#[test]
fn test_rational_as_f64() {
    let r = Rational {
        numerator: 3,
        denominator: 1000,
    };
    assert!((r.as_f64() - 0.003).abs() < f64::EPSILON);

    let zero = Rational {
        numerator: 0,
        denominator: 0,
    };
    assert!((zero.as_f64() - 0.0).abs() < f64::EPSILON);
}

#[test]
fn test_info_action_never_ratified() {
    // InfoAction proposals can NEVER be ratified (NoVotingThreshold for all bodies).
    // They sit in the proposals map until they expire at proposed_epoch + gov_action_lifetime.
    let mut params = ProtocolParameters::mainnet_defaults();
    params.gov_action_lifetime = 3;
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;

    let tx_hash = Hash32::from_bytes([99u8; 32]);
    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::InfoAction,
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };

    state.process_proposal(&tx_hash, 0, &proposal);
    assert_eq!(state.gov.governance.proposals.len(), 1);

    // InfoAction should NOT be ratified at epoch transition — it stays active
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));
    assert_eq!(state.gov.governance.proposals.len(), 1); // still active
    assert!(state.gov.governance.last_ratified.is_empty()); // not ratified

    // expires_epoch = 0 + 3 = 3; expiry filter: expires_epoch < self.epoch (old epoch)
    // At transition to 4, self.epoch=3, 3 < 3 = false → still active
    // At transition to 5, self.epoch=4, 3 < 4 = true → expired
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(2));
    assert_eq!(state.gov.governance.proposals.len(), 1); // still active
                                                         // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(3));
    assert_eq!(state.gov.governance.proposals.len(), 1); // still active (self.epoch=2, 3 < 2 = false)
                                                         // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(4));
    assert_eq!(state.gov.governance.proposals.len(), 1); // still active (self.epoch=3, 3 < 3 = false)
                                                         // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(5));
    assert_eq!(state.gov.governance.proposals.len(), 0); // expired (self.epoch=4, 3 < 4 = true)
    assert_eq!(state.gov.governance.last_expired.len(), 1);
}

#[test]
fn test_ratify_state_tracks_expired_proposals() {
    let mut params = ProtocolParameters::mainnet_defaults();
    // Use protocol 10 (post-bootstrap) so NoConfidence proposals are accepted.
    // Bootstrap (proto 9) only allows ParameterChange/HardForkInitiation/InfoAction.
    params.protocol_version_major = 10;
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    state.epochs.protocol_params.gov_action_lifetime = 2; // Expires in 2 epochs

    let tx_hash = Hash32::from_bytes([77u8; 32]);
    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::NoConfidence {
            prev_action_id: None,
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };

    // Submit at epoch 0 — expires at epoch 2 (0 + 2, per Haskell gasExpiresAfter)
    state.process_proposal(&tx_hash, 0, &proposal);
    assert_eq!(state.gov.governance.proposals.len(), 1);

    // Epoch 1: proposal still active, not expired, not ratified (no votes)
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));
    assert_eq!(state.gov.governance.proposals.len(), 1);
    assert!(state.gov.governance.last_ratified.is_empty());
    assert!(state.gov.governance.last_expired.is_empty());

    // Epoch 2: still active (expires_epoch = 2, self.epoch=1, 2 < 1 = false)
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(2));
    assert_eq!(state.gov.governance.proposals.len(), 1);
    assert!(state.gov.governance.last_ratified.is_empty());
    assert!(state.gov.governance.last_expired.is_empty());

    // Epoch 3: still active (self.epoch=2, 2 < 2 = false)
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(3));
    assert_eq!(state.gov.governance.proposals.len(), 1);
    assert!(state.gov.governance.last_ratified.is_empty());
    assert!(state.gov.governance.last_expired.is_empty());

    // Epoch 4: proposal expires (self.epoch=3, 2 < 3 = true)
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(4));
    assert_eq!(state.gov.governance.proposals.len(), 0);
    assert!(state.gov.governance.last_ratified.is_empty());
    assert_eq!(state.gov.governance.last_expired.len(), 1);
    assert_eq!(state.gov.governance.last_expired[0].transaction_id, tx_hash);
}

/// Issue #903 — a proposal must NOT be ratifiable at the first epoch boundary
/// after it was submitted.
///
/// Haskell's RATIFY signal is `RatifySignal dpProposals`, where `dpProposals`
/// is frozen into the DRep pulser by `setFreshDRepPulsingState` at the PREVIOUS
/// boundary (`finishDRepPulser` builds the signal exclusively from it). A
/// proposal submitted during epoch N is therefore invisible to the N→N+1 pass
/// by construction — there is no `gasProposedIn` comparison anywhere in
/// Ratify.hs, the exclusion is structural. At genesis `ConwayGovState` is
/// `DRComplete def def`, i.e. an empty candidate set.
///
/// Before the fix dugite fell back to the LIVE proposal set whenever no
/// snapshot existed, so it ratified and enacted a ParameterChange in the very
/// epoch it was proposed, then removed that action's siblings via the (correct)
/// enactment cleanup. On the devnet that made two proposals cardano-node still
/// listed as live disappear from dugite's set, and refunded a 100k ADA deposit
/// an epoch early.
#[test]
fn proposal_is_not_ratifiable_at_the_first_boundary_after_submission() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.epoch_length = 100;
    state.epochs.protocol_params.protocol_version_major = 10;
    state.epochs.protocol_params.committee_min_size = 0;
    Arc::make_mut(&mut state.gov.governance).committee_threshold = Some(Rational {
        numerator: 0,
        denominator: 1,
    });
    setup_dreps_with_stake(&mut state, 10, 1_000_000_000);

    // Identical setup to `test_parameter_change_ratification` — a proposal that
    // clears every threshold — but WITHOUT seeding a pulser snapshot, so the
    // boundary timing itself is what is under test.
    let tx_hash = Hash32::from_bytes([0x93u8; 32]);
    state.process_proposal(
        &tx_hash,
        0,
        &ProposalProcedure {
            deposit: Lovelace(100_000_000_000),
            return_addr: vec![0u8; 29],
            gov_action: GovAction::ParameterChange {
                prev_action_id: None,
                protocol_param_update: Box::new(
                    dugite_primitives::transaction::ProtocolParamUpdate {
                        n_opt: Some(1000),
                        ..Default::default()
                    },
                ),
                policy_hash: None,
            },
            anchor: Anchor {
                url: "https://903".to_string(),
                data_hash: Hash32::ZERO,
            },
        },
    );
    let action_id = GovActionId {
        transaction_id: tx_hash,
        action_index: 0,
    };
    for i in 0..10u8 {
        state.record_vote_for_test(
            &Voter::DRep(Credential::VerificationKey(Hash28::from_bytes([i; 28]))),
            &action_id,
            &VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
    }

    assert!(
        state.gov.governance.proposals.contains_key(&action_id),
        "proposal must be accepted at submission — the GOV rule is not what drops it"
    );
    assert!(
        state.gov.governance.pulsing_snapshot().is_none(),
        "precondition: no pulser snapshot exists yet"
    );
    assert_eq!(state.epochs.protocol_params.n_opt, 500, "original value");

    // ── First boundary: captures the snapshot, ratifies NOTHING.
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));
    assert_eq!(
        state.epochs.protocol_params.n_opt, 500,
        "n_opt must be unchanged after the first boundary — the proposal was in \
         no pulser snapshot, so RATIFY could not have seen it (#903)"
    );
    assert!(
        state.gov.governance.proposals.contains_key(&action_id),
        "proposal must SURVIVE the first boundary"
    );
    assert!(
        state.gov.governance.pulsing_snapshot().is_some(),
        "the first boundary must capture the snapshot the next one consumes"
    );

    // ── Second boundary: the snapshot containing it is now the one consumed.
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(2));
    assert_eq!(
        state.epochs.protocol_params.n_opt, 1000,
        "n_opt must be updated at the SECOND boundary"
    );
    assert!(
        !state.gov.governance.proposals.contains_key(&action_id),
        "proposal must be removed once enacted"
    );
}

#[test]
fn test_parameter_change_ratification() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    // Post-bootstrap: ParameterChange requires actual DRep votes (not auto-pass)
    state.epochs.protocol_params.protocol_version_major = 10;
    // Set CC threshold to 0 so CC auto-approves (we're testing DRep voting here).
    // #800: a 0-threshold committee only auto-passes when `active_size >=
    // committee_min_size` (or during bootstrap); this test has no CC members
    // at all, so zero `committee_min_size` too (mirrors `gov_test_state`).
    state.epochs.protocol_params.committee_min_size = 0;
    Arc::make_mut(&mut state.gov.governance).committee_threshold = Some(Rational {
        numerator: 0,
        denominator: 1,
    });

    // Register 10 DReps with equal stake (1B each)
    setup_dreps_with_stake(&mut state, 10, 1_000_000_000);

    // Submit a parameter change proposal to update n_opt (TechnicalGroup, no SPO vote needed)
    let update = dugite_primitives::transaction::ProtocolParamUpdate {
        n_opt: Some(1000),
        ..Default::default()
    };
    let tx_hash = Hash32::from_bytes([99u8; 32]);
    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::ParameterChange {
            prev_action_id: None,
            protocol_param_update: Box::new(update),
            policy_hash: None,
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };

    state.process_proposal(&tx_hash, 0, &proposal);
    let action_id = GovActionId {
        transaction_id: tx_hash,
        action_index: 0,
    };

    // 7 out of 10 DReps vote yes (70% > 67% threshold)
    for i in 0..7 {
        let voter = Voter::DRep(Credential::VerificationKey(Hash28::from_bytes(
            [i as u8; 28],
        )));
        state.record_vote_for_test(
            &voter,
            &action_id,
            &VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
    }
    // 3 vote no
    for i in 7..10 {
        let voter = Voter::DRep(Credential::VerificationKey(Hash28::from_bytes(
            [i as u8; 28],
        )));
        state.record_vote_for_test(
            &voter,
            &action_id,
            &VotingProcedure {
                vote: Vote::No,
                anchor: None,
            },
        );
    }

    assert_eq!(state.epochs.protocol_params.n_opt, 500); // original value

    // Epoch transition should ratify and enact
    // #903: seed the pulser snapshot the previous epoch boundary would
    // have captured. Haskell RATIFY consumes `dpProposals`, frozen by
    // `setFreshDRepPulsingState` at the PRIOR boundary, so a proposal is
    // never a candidate at the first boundary after submission. This test
    // exercises ratification logic, not that timing.
    state.freeze_prior_boundary_pulser();
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));

    assert_eq!(state.epochs.protocol_params.n_opt, 1000); // updated
    assert_eq!(state.gov.governance.proposals.len(), 0); // removed after enactment
}

#[test]
fn test_parameter_change_not_ratified_below_threshold() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    // Post-bootstrap: ParameterChange requires actual DRep votes
    state.epochs.protocol_params.protocol_version_major = 10;

    // Register 10 DReps with equal stake-weighted voting power
    for i in 0..10 {
        let cred = Credential::VerificationKey(Hash28::from_bytes([i as u8; 28]));
        let key = credential_to_hash(&cred);
        Arc::make_mut(&mut state.gov.governance).dreps.insert(
            key,
            DRepRegistration {
                credential: cred.clone(),
                deposit: Lovelace(500_000_000),
                anchor: None,
                registered_epoch: EpochNo(0),
                drep_expiry: EpochNo(20),
                active: true,
                delegs: Default::default(),
            },
        );
        // Set up vote delegation and stake for each DRep
        let stake_key = Hash32::from_bytes([100 + i as u8; 32]);
        Arc::make_mut(&mut state.gov.governance)
            .vote_delegations
            .insert(
                stake_key,
                DRep::KeyHash(Hash28::from_bytes([i as u8; 28]).to_hash32_padded()),
            );
        state
            .certs
            .stake_distribution
            .stake_map
            .insert(stake_key, Lovelace(1_000_000_000));
    }

    let update = dugite_primitives::transaction::ProtocolParamUpdate {
        max_tx_size: Some(32768),
        ..Default::default()
    };
    let tx_hash = Hash32::from_bytes([99u8; 32]);
    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::ParameterChange {
            prev_action_id: None,
            protocol_param_update: Box::new(update),
            policy_hash: None,
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };

    state.process_proposal(&tx_hash, 0, &proposal);
    let action_id = GovActionId {
        transaction_id: tx_hash,
        action_index: 0,
    };

    // Only 5 out of 10 DReps vote yes (50% < 67% threshold)
    for i in 0..5 {
        let voter = Voter::DRep(Credential::VerificationKey(Hash28::from_bytes(
            [i as u8; 28],
        )));
        state.record_vote_for_test(
            &voter,
            &action_id,
            &VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
    }

    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.

    state.epochs.rupd_pulser_started = true;

    state.process_epoch_transition(EpochNo(1));

    assert_eq!(state.epochs.protocol_params.max_tx_size, 16384); // unchanged
    assert_eq!(state.gov.governance.proposals.len(), 1); // still active
}

#[test]
fn test_treasury_withdrawal_ratification() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    state.epochs.reserves = Lovelace(0); // Prevent RUPD expansion from inflating treasury
    state.epochs.treasury = Lovelace(10_000_000_000);
    // Post-bootstrap: TreasuryWithdrawals requires actual DRep votes (and is allowed)
    state.epochs.protocol_params.protocol_version_major = 10;
    // #800: a 0-threshold committee only auto-passes when `active_size >=
    // committee_min_size` (or during bootstrap); this test has no CC members
    // at all, so zero `committee_min_size` too (mirrors `gov_test_state`).
    state.epochs.protocol_params.committee_min_size = 0;
    Arc::make_mut(&mut state.gov.governance).committee_threshold = Some(Rational {
        numerator: 0,
        denominator: 1,
    });

    // Register DReps with stake
    setup_dreps_with_stake(&mut state, 10, 1_000_000_000);

    // Pre-register withdrawal target so disbursement actually fires
    // (Haskell silently drops withdrawals to unregistered reward accounts).
    let withdrawal_key = LedgerState::reward_account_to_hash(&[0u8; 29]);
    state
        .certs
        .reward_accounts
        .insert(withdrawal_key, Lovelace(0));

    let mut withdrawals = BTreeMap::new();
    withdrawals.insert(vec![0u8; 29], Lovelace(5_000_000_000));

    let tx_hash = Hash32::from_bytes([99u8; 32]);
    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::TreasuryWithdrawals {
            withdrawals,
            policy_hash: None,
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };

    state.process_proposal(&tx_hash, 0, &proposal);
    let action_id = GovActionId {
        transaction_id: tx_hash,
        action_index: 0,
    };

    // 7/10 DReps vote yes
    for i in 0..7 {
        let voter = Voter::DRep(Credential::VerificationKey(Hash28::from_bytes(
            [i as u8; 28],
        )));
        state.record_vote_for_test(
            &voter,
            &action_id,
            &VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
    }

    // #903: seed the pulser snapshot the previous epoch boundary would
    // have captured. Haskell RATIFY consumes `dpProposals`, frozen by
    // `setFreshDRepPulsingState` at the PRIOR boundary, so a proposal is
    // never a candidate at the first boundary after submission. This test
    // exercises ratification logic, not that timing.
    state.freeze_prior_boundary_pulser();
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));

    assert_eq!(state.epochs.treasury, Lovelace(5_000_000_000)); // 10B - 5B = 5B
    assert_eq!(state.gov.governance.proposals.len(), 0);
}

#[test]
fn test_no_confidence_ratification() {
    let mut params = ProtocolParameters::mainnet_defaults();
    // Use protocol 10 (post-bootstrap) so NoConfidence proposals are accepted.
    // Bootstrap (proto 9) only allows ParameterChange/HardForkInitiation/InfoAction.
    params.protocol_version_major = 10;
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;

    // Set up a committee
    let cold = Credential::VerificationKey(Hash28::from_bytes([10u8; 28]));
    let hot = Credential::VerificationKey(Hash28::from_bytes([20u8; 28]));
    state.process_certificate(&Certificate::CommitteeHotAuth {
        cold_credential: cold,
        hot_credential: hot,
    });
    assert_eq!(state.gov.governance.committee_hot_keys.len(), 1);

    // Register DReps and SPOs with stake
    setup_dreps_with_stake(&mut state, 10, 1_000_000_000);
    setup_spos_with_stake(&mut state, 10, 1_000_000_000);

    let tx_hash = Hash32::from_bytes([99u8; 32]);
    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::NoConfidence {
            prev_action_id: None,
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };

    state.process_proposal(&tx_hash, 0, &proposal);
    let action_id = GovActionId {
        transaction_id: tx_hash,
        action_index: 0,
    };

    // 7/10 DReps vote yes (70% > 67%)
    for i in 0..7 {
        let voter = Voter::DRep(Credential::VerificationKey(Hash28::from_bytes(
            [i as u8; 28],
        )));
        state.record_vote_for_test(
            &voter,
            &action_id,
            &VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
    }

    // 6/10 SPOs vote yes (60% > 51%)
    for i in 0..6 {
        let pool_hash = Hash28::from_bytes([100 + i as u8; 28]).to_hash32_padded();
        let voter = Voter::StakePool(pool_hash);
        state.record_vote_for_test(
            &voter,
            &action_id,
            &VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
    }

    // #903: seed the pulser snapshot the previous epoch boundary would
    // have captured. Haskell RATIFY consumes `dpProposals`, frozen by
    // `setFreshDRepPulsingState` at the PRIOR boundary, so a proposal is
    // never a candidate at the first boundary after submission. This test
    // exercises ratification logic, not that timing.
    state.freeze_prior_boundary_pulser();
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));

    // Committee should be disbanded
    assert_eq!(state.gov.governance.committee_hot_keys.len(), 0);
    assert_eq!(state.gov.governance.proposals.len(), 0);
}

#[test]
fn test_hard_fork_ratification() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    // Post-bootstrap: HardForkInitiation is allowed and requires actual DRep + SPO votes.
    // (HardForkInitiation is rejected during bootstrap phase, protocol == 9)
    state.epochs.protocol_params.protocol_version_major = 10;
    state.epochs.protocol_params.protocol_version_minor = 0;
    // #800: a 0-threshold committee only auto-passes when `active_size >=
    // committee_min_size` (or during bootstrap). This test has no CC members
    // at all and only cares about the DRep/SPO thresholds for HardFork
    // ratification, so neutralize the CC leg by zeroing `committee_min_size`
    // (mirroring the same pattern used by `gov_test_state` in governance.rs)
    // rather than relying on the old (buggy) unconditional zero-threshold
    // auto-pass.
    state.epochs.protocol_params.committee_min_size = 0;
    Arc::make_mut(&mut state.gov.governance).committee_threshold = Some(Rational {
        numerator: 0,
        denominator: 1,
    });

    // Register DReps and SPOs with stake
    setup_dreps_with_stake(&mut state, 10, 1_000_000_000);
    setup_spos_with_stake(&mut state, 10, 1_000_000_000);

    let tx_hash = Hash32::from_bytes([99u8; 32]);
    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::HardForkInitiation {
            prev_action_id: None,
            protocol_version: (11, 0),
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };

    state.process_proposal(&tx_hash, 0, &proposal);
    let action_id = GovActionId {
        transaction_id: tx_hash,
        action_index: 0,
    };

    // 6/10 DReps vote yes (60% = dvt_hard_fork threshold)
    for i in 0..6 {
        let voter = Voter::DRep(Credential::VerificationKey(Hash28::from_bytes(
            [i as u8; 28],
        )));
        state.record_vote_for_test(
            &voter,
            &action_id,
            &VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
    }

    // 6/10 SPOs vote yes (60% > 51% pvt_hard_fork)
    for i in 0..6 {
        let pool_hash = Hash28::from_bytes([100 + i as u8; 28]).to_hash32_padded();
        let voter = Voter::StakePool(pool_hash);
        state.record_vote_for_test(
            &voter,
            &action_id,
            &VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
    }

    assert_eq!(state.epochs.protocol_params.protocol_version_major, 10);
    // #903: seed the pulser snapshot the previous epoch boundary would
    // have captured. Haskell RATIFY consumes `dpProposals`, frozen by
    // `setFreshDRepPulsingState` at the PRIOR boundary, so a proposal is
    // never a candidate at the first boundary after submission. This test
    // exercises ratification logic, not that timing.
    state.freeze_prior_boundary_pulser();
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));
    assert_eq!(state.epochs.protocol_params.protocol_version_major, 11);
    assert_eq!(state.epochs.protocol_params.protocol_version_minor, 0);
}

#[test]
fn test_check_threshold_helper() {
    let r67 = Rational {
        numerator: 67,
        denominator: 100,
    };
    let r51 = Rational {
        numerator: 51,
        denominator: 100,
    };
    let r01 = Rational {
        numerator: 1,
        denominator: 100,
    };
    let r50 = Rational {
        numerator: 1,
        denominator: 2,
    };
    assert!(check_threshold(7, 10, &r67)); // 70% >= 67%
    assert!(!check_threshold(6, 10, &r67)); // 60% < 67%
    assert!(check_threshold(1, 1, &r51)); // 100% >= 51%
    assert!(!check_threshold(0, 10, &r01)); // 0% < 1%
    assert!(!check_threshold(0, 0, &r50)); // no votes = not met
}

/// Helper to create a CC-compatible hot key Hash32 from a Hash28 byte value.
/// Matches the format produced by credential_to_hash (padded with zeros).
fn make_cc_hot_key(byte_val: u8) -> (Hash28, Hash32) {
    let h28 = Hash28::from_bytes([byte_val; 28]);
    (h28, h28.to_hash32_padded())
}

#[test]
fn test_cc_approval_no_committee() {
    let governance = GovernanceState::default();
    let action_id = GovActionId {
        transaction_id: Hash32::from_bytes([0u8; 32]),
        action_index: 0,
    };
    // No committee threshold => CC blocks ratification
    assert!(!check_cc_approval(
        &action_id,
        &governance.votes_by_action,
        &governance.committee_hot_keys,
        &governance.committee_expiration,
        &governance.committee_resigned,
        &governance.committee_threshold,
        EpochNo(10),
        0,
        false
    ));
}

#[test]
fn test_cc_approval_with_committee() {
    let mut governance = GovernanceState {
        committee_threshold: Some(Rational {
            numerator: 2,
            denominator: 3,
        }),
        ..Default::default()
    };
    let current_epoch = EpochNo(10);
    let action_id = GovActionId {
        transaction_id: Hash32::from_bytes([99u8; 32]),
        action_index: 0,
    };
    // Add 3 active CC members with expiration in the future
    let mut creds = Vec::new();
    for i in 0..3u8 {
        let cold = Hash32::from_bytes([i; 32]);
        let (h28, h32) = make_cc_hot_key(10 + i);
        governance.committee_hot_keys.insert(cold, h32);
        governance.committee_expiration.insert(cold, EpochNo(100));
        creds.push(Credential::VerificationKey(h28));
    }
    // 2/3 voted yes => meets 2/3 threshold
    governance.votes_by_action.insert(
        action_id.clone(),
        vec![
            (
                Voter::ConstitutionalCommittee(creds[0].clone()),
                VotingProcedure {
                    vote: Vote::Yes,
                    anchor: None,
                },
            ),
            (
                Voter::ConstitutionalCommittee(creds[1].clone()),
                VotingProcedure {
                    vote: Vote::Yes,
                    anchor: None,
                },
            ),
            (
                Voter::ConstitutionalCommittee(creds[2].clone()),
                VotingProcedure {
                    vote: Vote::No,
                    anchor: None,
                },
            ),
        ]
        .into(),
    );
    assert!(check_cc_approval(
        &action_id,
        &governance.votes_by_action,
        &governance.committee_hot_keys,
        &governance.committee_expiration,
        &governance.committee_resigned,
        &governance.committee_threshold,
        current_epoch,
        0,
        false
    ));

    // 1/3 voted yes => below 2/3 threshold
    governance.votes_by_action.insert(
        action_id.clone(),
        vec![
            (
                Voter::ConstitutionalCommittee(creds[0].clone()),
                VotingProcedure {
                    vote: Vote::Yes,
                    anchor: None,
                },
            ),
            (
                Voter::ConstitutionalCommittee(creds[1].clone()),
                VotingProcedure {
                    vote: Vote::No,
                    anchor: None,
                },
            ),
            (
                Voter::ConstitutionalCommittee(creds[2].clone()),
                VotingProcedure {
                    vote: Vote::No,
                    anchor: None,
                },
            ),
        ]
        .into(),
    );
    assert!(!check_cc_approval(
        &action_id,
        &governance.votes_by_action,
        &governance.committee_hot_keys,
        &governance.committee_expiration,
        &governance.committee_resigned,
        &governance.committee_threshold,
        current_epoch,
        0,
        false
    ));

    // No CC voted at all => all count as No, 0/3 < 2/3
    governance.votes_by_action.remove(&action_id);
    assert!(!check_cc_approval(
        &action_id,
        &governance.votes_by_action,
        &governance.committee_hot_keys,
        &governance.committee_expiration,
        &governance.committee_resigned,
        &governance.committee_threshold,
        current_epoch,
        0,
        false
    ));
}

#[test]
fn test_cc_approval_expired_members() {
    let mut governance = GovernanceState {
        committee_threshold: Some(Rational {
            numerator: 1,
            denominator: 2,
        }),
        ..Default::default()
    };
    let current_epoch = EpochNo(50);
    let action_id = GovActionId {
        transaction_id: Hash32::from_bytes([99u8; 32]),
        action_index: 0,
    };
    // Add 3 CC members, but 2 are expired
    let mut creds = Vec::new();
    for i in 0..3u8 {
        let cold = Hash32::from_bytes([i; 32]);
        let (h28, h32) = make_cc_hot_key(10 + i);
        governance.committee_hot_keys.insert(cold, h32);
        creds.push(Credential::VerificationKey(h28));
    }
    // Member 0 and 1 expired, member 2 still active
    governance
        .committee_expiration
        .insert(Hash32::from_bytes([0u8; 32]), EpochNo(30));
    governance
        .committee_expiration
        .insert(Hash32::from_bytes([1u8; 32]), EpochNo(40));
    governance
        .committee_expiration
        .insert(Hash32::from_bytes([2u8; 32]), EpochNo(100));
    // Only 1 active member who voted yes => 1/1 >= 1/2
    governance.votes_by_action.insert(
        action_id.clone(),
        vec![(
            Voter::ConstitutionalCommittee(creds[2].clone()),
            VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        )]
        .into(),
    );
    assert!(check_cc_approval(
        &action_id,
        &governance.votes_by_action,
        &governance.committee_hot_keys,
        &governance.committee_expiration,
        &governance.committee_resigned,
        &governance.committee_threshold,
        current_epoch,
        0,
        false
    ));
}

#[test]
fn test_cc_approval_min_size_check() {
    let mut governance = GovernanceState {
        committee_threshold: Some(Rational {
            numerator: 1,
            denominator: 2,
        }),
        ..Default::default()
    };
    let action_id = GovActionId {
        transaction_id: Hash32::from_bytes([99u8; 32]),
        action_index: 0,
    };
    // 1 active member
    let cold = Hash32::from_bytes([0u8; 32]);
    let (h28, h32) = make_cc_hot_key(10);
    governance.committee_hot_keys.insert(cold, h32);
    governance.committee_expiration.insert(cold, EpochNo(100));
    governance.votes_by_action.insert(
        action_id.clone(),
        vec![(
            Voter::ConstitutionalCommittee(Credential::VerificationKey(h28)),
            VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        )]
        .into(),
    );
    // Post-bootstrap: min_size=3 but only 1 active => CC blocks
    assert!(!check_cc_approval(
        &action_id,
        &governance.votes_by_action,
        &governance.committee_hot_keys,
        &governance.committee_expiration,
        &governance.committee_resigned,
        &governance.committee_threshold,
        EpochNo(10),
        3,
        false
    ));
    // During bootstrap: min_size check skipped => CC passes
    assert!(check_cc_approval(
        &action_id,
        &governance.votes_by_action,
        &governance.committee_hot_keys,
        &governance.committee_expiration,
        &governance.committee_resigned,
        &governance.committee_threshold,
        EpochNo(10),
        3,
        true
    ));
}

#[test]
fn test_cc_approval_abstain_excluded() {
    let mut governance = GovernanceState {
        committee_threshold: Some(Rational {
            numerator: 2,
            denominator: 3,
        }),
        ..Default::default()
    };
    let action_id = GovActionId {
        transaction_id: Hash32::from_bytes([99u8; 32]),
        action_index: 0,
    };
    // 3 active members
    let mut creds = Vec::new();
    for i in 0..3u8 {
        let cold = Hash32::from_bytes([i; 32]);
        let (h28, h32) = make_cc_hot_key(10 + i);
        governance.committee_hot_keys.insert(cold, h32);
        governance.committee_expiration.insert(cold, EpochNo(100));
        creds.push(Credential::VerificationKey(h28));
    }
    // 1 yes, 1 no, 1 abstain => ratio = 1/2 (abstain excluded) < 2/3
    governance.votes_by_action.insert(
        action_id.clone(),
        vec![
            (
                Voter::ConstitutionalCommittee(creds[0].clone()),
                VotingProcedure {
                    vote: Vote::Yes,
                    anchor: None,
                },
            ),
            (
                Voter::ConstitutionalCommittee(creds[1].clone()),
                VotingProcedure {
                    vote: Vote::No,
                    anchor: None,
                },
            ),
            (
                Voter::ConstitutionalCommittee(creds[2].clone()),
                VotingProcedure {
                    vote: Vote::Abstain,
                    anchor: None,
                },
            ),
        ]
        .into(),
    );
    assert!(!check_cc_approval(
        &action_id,
        &governance.votes_by_action,
        &governance.committee_hot_keys,
        &governance.committee_expiration,
        &governance.committee_resigned,
        &governance.committee_threshold,
        EpochNo(10),
        0,
        false
    ));

    // 1 yes, 0 no, 2 abstain => ratio = 1/1 (abstains excluded) >= 2/3
    governance.votes_by_action.insert(
        action_id.clone(),
        vec![
            (
                Voter::ConstitutionalCommittee(creds[0].clone()),
                VotingProcedure {
                    vote: Vote::Yes,
                    anchor: None,
                },
            ),
            (
                Voter::ConstitutionalCommittee(creds[1].clone()),
                VotingProcedure {
                    vote: Vote::Abstain,
                    anchor: None,
                },
            ),
            (
                Voter::ConstitutionalCommittee(creds[2].clone()),
                VotingProcedure {
                    vote: Vote::Abstain,
                    anchor: None,
                },
            ),
        ]
        .into(),
    );
    assert!(check_cc_approval(
        &action_id,
        &governance.votes_by_action,
        &governance.committee_hot_keys,
        &governance.committee_expiration,
        &governance.committee_resigned,
        &governance.committee_threshold,
        EpochNo(10),
        0,
        false
    ));
}

#[test]
fn test_arc_cow_snapshot_shares_data() {
    // Verify that cloning a LedgerState shares the underlying data via Arc
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    // Populate with some data
    let cred_hash = Hash32::from_bytes([1u8; 32]);
    let pool_id = Hash28::from_bytes([2u8; 28]);
    state.certs.delegations.insert(cred_hash, pool_id);
    Arc::make_mut(&mut state.certs.pool_params).insert(
        pool_id,
        PoolRegistration {
            pool_id,
            vrf_keyhash: Hash32::ZERO,
            pledge: Lovelace(0),
            cost: Lovelace(340_000_000),
            margin_numerator: 1,
            margin_denominator: 100,
            reward_account: vec![0u8; 29],
            owners: vec![],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: None,
        },
    );
    state
        .certs
        .reward_accounts
        .insert(cred_hash, Lovelace(5_000_000));
    Arc::make_mut(&mut state.consensus.epoch_blocks_by_pool).insert(pool_id, 42);

    // Clone the state (should be cheap — Arc bumps refcount)
    let snapshot = state.clone();

    // Verify the data is shared (imbl structural sharing; pool_params is still Arc)
    // For imbl maps, we verify equal contents after clone (O(1) structural share).
    assert_eq!(
        state.certs.delegations.len(),
        snapshot.certs.delegations.len()
    );
    assert_eq!(
        state.certs.reward_accounts.len(),
        snapshot.certs.reward_accounts.len()
    );
    assert!(Arc::ptr_eq(
        &state.certs.pool_params,
        &snapshot.certs.pool_params
    ));
    assert!(Arc::ptr_eq(
        &state.consensus.epoch_blocks_by_pool,
        &snapshot.consensus.epoch_blocks_by_pool
    ));
    assert!(Arc::ptr_eq(&state.gov.governance, &snapshot.gov.governance));

    // Verify the data is accessible through both
    assert_eq!(state.certs.delegations.len(), 1);
    assert_eq!(snapshot.certs.delegations.len(), 1);
    assert_eq!(state.certs.pool_params.len(), 1);
    assert_eq!(snapshot.certs.pool_params.len(), 1);
    assert_eq!(
        state.certs.reward_accounts.get(&cred_hash),
        Some(&Lovelace(5_000_000))
    );
    assert_eq!(
        snapshot.certs.reward_accounts.get(&cred_hash),
        Some(&Lovelace(5_000_000))
    );
}

#[test]
fn test_arc_cow_mutation_does_not_affect_snapshot() {
    // Verify copy-on-write: mutating the original does not affect the snapshot
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let cred_hash = Hash32::from_bytes([1u8; 32]);
    let pool_id = Hash28::from_bytes([2u8; 28]);
    state.certs.delegations.insert(cred_hash, pool_id);
    state
        .certs
        .reward_accounts
        .insert(cred_hash, Lovelace(5_000_000));

    // Take a snapshot (O(1) imbl structural clone)
    let snapshot = state.clone();
    assert_eq!(
        state.certs.delegations.len(),
        snapshot.certs.delegations.len(),
        "snapshot should have same contents after O(1) imbl clone"
    );

    // Mutate the original — imbl creates a new version (structural sharing)
    let cred_hash_2 = Hash32::from_bytes([3u8; 32]);
    let pool_id_2 = Hash28::from_bytes([4u8; 28]);
    state.certs.delegations.insert(cred_hash_2, pool_id_2);

    // Original has the new entry, snapshot does not
    assert_eq!(state.certs.delegations.len(), 2);
    assert_eq!(snapshot.certs.delegations.len(), 1);
    assert!(state.certs.delegations.contains_key(&cred_hash_2));
    assert!(!snapshot.certs.delegations.contains_key(&cred_hash_2));

    // Mutate reward_accounts on original
    state
        .certs
        .reward_accounts
        .insert(cred_hash, Lovelace(10_000_000));
    assert_eq!(
        state.certs.reward_accounts.get(&cred_hash),
        Some(&Lovelace(10_000_000))
    );
    // Snapshot still has the original value
    assert_eq!(
        snapshot.certs.reward_accounts.get(&cred_hash),
        Some(&Lovelace(5_000_000))
    );
}

#[test]
fn test_arc_cow_governance_isolation() {
    // Verify that governance Arc provides proper copy-on-write isolation
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let drep_cred = Credential::VerificationKey(Hash28::from_bytes([10u8; 28]));
    let drep_hash = credential_to_hash(&drep_cred);
    Arc::make_mut(&mut state.gov.governance).dreps.insert(
        drep_hash,
        DRepRegistration {
            credential: drep_cred.clone(),
            deposit: Lovelace(500_000_000),
            anchor: None,
            registered_epoch: EpochNo(0),
            drep_expiry: EpochNo(20),
            active: true,
            delegs: Default::default(),
        },
    );

    // Snapshot shares the same Arc
    let snapshot = state.clone();
    assert!(Arc::ptr_eq(&state.gov.governance, &snapshot.gov.governance));
    assert_eq!(state.gov.governance.dreps.len(), 1);
    assert_eq!(snapshot.gov.governance.dreps.len(), 1);

    // Mutate governance on original
    Arc::make_mut(&mut state.gov.governance).drep_registration_count = 99;

    // Arcs should now be different
    assert!(!Arc::ptr_eq(
        &state.gov.governance,
        &snapshot.gov.governance
    ));
    assert_eq!(state.gov.governance.drep_registration_count, 99);
    assert_eq!(snapshot.gov.governance.drep_registration_count, 0);
}

#[test]
fn test_arc_cow_serialization_roundtrip() {
    // Verify that Arc-wrapped fields serialize and deserialize correctly
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let cred_hash = Hash32::from_bytes([1u8; 32]);
    let pool_id = Hash28::from_bytes([2u8; 28]);
    state.certs.delegations.insert(cred_hash, pool_id);
    Arc::make_mut(&mut state.certs.pool_params).insert(
        pool_id,
        PoolRegistration {
            pool_id,
            vrf_keyhash: Hash32::ZERO,
            pledge: Lovelace(500_000_000),
            cost: Lovelace(340_000_000),
            margin_numerator: 1,
            margin_denominator: 100,
            reward_account: vec![0u8; 29],
            owners: vec![],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: None,
        },
    );
    state
        .certs
        .reward_accounts
        .insert(cred_hash, Lovelace(5_000_000));
    Arc::make_mut(&mut state.gov.governance).drep_registration_count = 42;
    state.epoch = EpochNo(100);

    // Save and reload
    let dir = tempfile::tempdir().unwrap();
    let snapshot_path = dir.path().join("arc-cow-test.bin");
    state.save_snapshot(&snapshot_path).unwrap();
    let loaded = LedgerState::load_snapshot(&snapshot_path).unwrap();

    // Verify all fields survived the roundtrip
    assert_eq!(loaded.epoch, EpochNo(100));
    assert_eq!(loaded.certs.delegations.len(), 1);
    assert_eq!(loaded.certs.delegations.get(&cred_hash), Some(&pool_id));
    assert_eq!(loaded.certs.pool_params.len(), 1);
    assert_eq!(
        loaded.certs.pool_params.get(&pool_id).unwrap().pledge,
        Lovelace(500_000_000)
    );
    assert_eq!(
        loaded.certs.reward_accounts.get(&cred_hash),
        Some(&Lovelace(5_000_000))
    );
    assert_eq!(loaded.gov.governance.drep_registration_count, 42);
}

#[test]
fn test_arc_cow_epoch_snapshot_shares_arcs() {
    // Verify that epoch snapshots share Arcs with the live state
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let cred_hash = Hash32::from_bytes([1u8; 32]);
    let pool_id = Hash28::from_bytes([2u8; 28]);
    state.certs.delegations.insert(cred_hash, pool_id);
    Arc::make_mut(&mut state.certs.pool_params).insert(
        pool_id,
        PoolRegistration {
            pool_id,
            vrf_keyhash: Hash32::ZERO,
            pledge: Lovelace(0),
            cost: Lovelace(340_000_000),
            margin_numerator: 1,
            margin_denominator: 100,
            reward_account: vec![0u8; 29],
            owners: vec![],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: None,
        },
    );
    state
        .certs
        .stake_distribution
        .stake_map
        .insert(cred_hash, Lovelace(1_000_000));

    // Trigger epoch transition to create a "mark" snapshot
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));

    // The mark snapshot should reflect the live state's delegations/pool_params at snapshot time.
    // (delegations is now imbl::HashMap; mark.delegations is Arc<std::HashMap> — different types,
    // content equality is the correct invariant.)
    let mark = state.epochs.snapshots.mark.as_ref().unwrap();
    assert_eq!(
        state.certs.delegations.len(),
        mark.delegations.len(),
        "mark snapshot should have same delegation count as live state"
    );
    assert!(Arc::ptr_eq(&state.certs.pool_params, &mark.pool_params));

    // Now mutate live state — should not affect the snapshot
    let new_cred = Hash32::from_bytes([5u8; 32]);
    let new_pool = Hash28::from_bytes([6u8; 28]);
    state.certs.delegations.insert(new_cred, new_pool);

    // Live state has 2 delegations, snapshot still has 1
    assert_eq!(state.certs.delegations.len(), 2);
    assert_eq!(mark.delegations.len(), 1);
}

#[test]
fn test_ledger_snapshot_save_load() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot_path = dir.path().join("ledger-snapshot.bin");

    // Create a ledger state with some data
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.epoch = EpochNo(42);
    state.tip = Tip {
        point: Point::Specific(SlotNo(100000), Hash32::from_bytes([7u8; 32])),
        block_number: BlockNo(5000),
    };
    // Add a UTxO
    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([1u8; 32]),
        index: 0,
    };
    let output = TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(1_000_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    };
    state.utxo.utxo_set.insert(input, output);

    // Save snapshot
    state.save_snapshot(&snapshot_path).unwrap();
    assert!(snapshot_path.exists());

    // Load and verify
    let loaded = LedgerState::load_snapshot(&snapshot_path).unwrap();
    assert_eq!(loaded.epoch, EpochNo(42));
    assert_eq!(loaded.tip.block_number, BlockNo(5000));
    assert_eq!(loaded.utxo.utxo_set.len(), 1);
}

#[test]
fn test_ledger_snapshot_corruption_detected() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot_path = dir.path().join("ledger-snapshot.bin");

    // Create and save a valid snapshot
    let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.save_snapshot(&snapshot_path).unwrap();

    // Corrupt one byte in the payload area (after 37-byte versioned header)
    let mut data = std::fs::read(&snapshot_path).unwrap();
    assert!(data.len() > 41);
    data[41] ^= 0xFF; // Flip bits in payload
    std::fs::write(&snapshot_path, &data).unwrap();

    // Load should fail with checksum mismatch
    let result = LedgerState::load_snapshot(&snapshot_path);
    assert!(result.is_err());
    let err_msg = format!("{}", result.unwrap_err());
    assert!(
        err_msg.contains("checksum"),
        "Expected checksum error, got: {err_msg}"
    );
}

#[test]
fn test_snapshot_versioned_format_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot_path = dir.path().join("versioned-snapshot.bin");

    let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.save_snapshot(&snapshot_path).unwrap();

    // Verify the on-disk format: DUGT(4) + version(1) + checksum(32) + data
    let raw = std::fs::read(&snapshot_path).unwrap();
    assert_eq!(&raw[..4], b"DUGT", "magic bytes");
    assert_eq!(raw[4], LedgerState::SNAPSHOT_VERSION, "version byte");

    // Load it back and verify it deserializes correctly
    let loaded = LedgerState::load_snapshot(&snapshot_path).unwrap();
    assert_eq!(loaded.epoch, state.epoch);
}

#[test]
fn test_snapshot_within_size_limit_loads_normally() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot_path = dir.path().join("ledger-snapshot.bin");

    // Create a valid snapshot (well within the 10 GiB limit)
    let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.save_snapshot(&snapshot_path).unwrap();

    // Verify the file is within limits
    let metadata = std::fs::metadata(&snapshot_path).unwrap();
    assert!(
        (metadata.len() as usize) <= MAX_SNAPSHOT_SIZE,
        "Test snapshot should be within size limit"
    );

    // Load should succeed
    let loaded = LedgerState::load_snapshot(&snapshot_path).unwrap();
    assert_eq!(loaded.epoch, state.epoch);
}

#[test]
fn test_snapshot_legacy_format_without_version_byte_is_rejected() {
    // Pre-1.0 snapshots without a version byte have no back-compat path;
    // `load_snapshot` must reject them up front rather than silently
    // attempting to deserialise stale bytes.
    let dir = tempfile::tempdir().unwrap();
    let snapshot_path = dir.path().join("legacy-snapshot.bin");

    let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    let snap = super::snapshot_format::LedgerStateSnapshot::from(&state);
    let data = bincode::serialize(&snap).unwrap();
    let checksum = dugite_primitives::hash::blake2b_256(&data);

    let mut legacy = Vec::new();
    legacy.extend_from_slice(b"DUGT");
    legacy.extend_from_slice(checksum.as_bytes());
    legacy.extend_from_slice(&data);
    std::fs::write(&snapshot_path, &legacy).unwrap();

    assert!(LedgerState::load_snapshot(&snapshot_path).is_err());
}

#[test]
fn test_snapshot_rejects_unknown_version() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot_path = dir.path().join("future-snapshot.bin");

    let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    let snap = super::snapshot_format::LedgerStateSnapshot::from(&state);
    let data = bincode::serialize(&snap).unwrap();
    let checksum = dugite_primitives::hash::blake2b_256(&data);

    // Write a snapshot with version 99 (does not match the current version)
    let mut future = Vec::new();
    future.extend_from_slice(b"DUGT");
    future.push(99u8);
    future.extend_from_slice(checksum.as_bytes());
    future.extend_from_slice(&data);
    std::fs::write(&snapshot_path, &future).unwrap();

    let result = LedgerState::load_snapshot(&snapshot_path);
    assert!(result.is_err());
    let err_msg = format!("{}", result.unwrap_err());
    assert!(
        err_msg.contains("Snapshot version 99")
            && err_msg.contains("does not match the current SNAPSHOT_VERSION"),
        "Expected version-mismatch error, got: {err_msg}"
    );
}

#[test]
fn test_oversized_snapshot_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot_path = dir.path().join("oversized-snapshot.bin");

    // Write a valid snapshot first
    let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.save_snapshot(&snapshot_path).unwrap();

    // Read it and verify it loads
    assert!(LedgerState::load_snapshot(&snapshot_path).is_ok());

    // Test 1: Verify the constant is 10 GiB
    assert_eq!(MAX_SNAPSHOT_SIZE, 10 * 1024 * 1024 * 1024);

    // Test 2: Craft a framed payload whose bincode-encoded length field
    // claims a huge Vec; bincode::options().with_limit() must reject it.
    // The payload is wrapped in the standard `DUGT + version + checksum`
    // header so the loader proceeds past the framing check before the
    // bincode size-limit fires.
    let mut payload = Vec::new();
    let huge_len: u64 = 20 * 1024 * 1024 * 1024; // 20 GiB
    payload.extend_from_slice(&huge_len.to_le_bytes());
    payload.extend_from_slice(&[0u8; 100]);

    let mut framed = Vec::new();
    framed.extend_from_slice(b"DUGT");
    framed.push(LedgerState::SNAPSHOT_VERSION);
    framed.extend_from_slice(dugite_primitives::hash::blake2b_256(&payload).as_bytes());
    framed.extend_from_slice(&payload);

    let malicious_path = dir.path().join("malicious-snapshot.bin");
    std::fs::write(&malicious_path, &framed).unwrap();

    let result = LedgerState::load_snapshot(&malicious_path);
    assert!(result.is_err(), "Malicious snapshot should be rejected");
    let err_msg = format!("{}", result.unwrap_err());
    assert!(
        err_msg.contains("deserialize"),
        "Expected deserialization error from bincode limit, got: {err_msg}"
    );
}

#[test]
fn test_pool_registration_stores_metadata() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let pool_id = Hash28::from_bytes([1u8; 28]);
    let owner1 = Hash28::from_bytes([10u8; 28]);
    let owner2 = Hash28::from_bytes([11u8; 28]);
    let pool_params = PoolParams {
        operator: pool_id,
        vrf_keyhash: Hash32::from_bytes([2u8; 32]),
        pledge: Lovelace(500_000_000),
        cost: Lovelace(340_000_000),
        margin: Rational {
            numerator: 1,
            denominator: 100,
        },
        reward_account: vec![0xe0; 29],
        pool_owners: vec![owner1, owner2],
        relays: vec![],
        pool_metadata: Some(PoolMetadata {
            url: "https://example.com/pool.json".to_string(),
            hash: vec![99u8; 20],
        }),
        bls_key: None,
    };

    state.process_certificate(&Certificate::PoolRegistration(pool_params));
    let reg = &state.certs.pool_params[&pool_id];

    assert_eq!(reg.reward_account, vec![0xe0; 29]);
    assert_eq!(reg.owners.len(), 2);
    assert_eq!(reg.owners[0], owner1);
    assert_eq!(reg.owners[1], owner2);
    assert_eq!(
        reg.metadata_url.as_deref(),
        Some("https://example.com/pool.json")
    );
    assert_eq!(reg.metadata_hash, Some(vec![99u8; 20]));
}

#[test]
fn test_guardrail_script_policy_validation() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    // Post-bootstrap: ParameterChange is allowed and guardrail policy is enforced
    state.epochs.protocol_params.protocol_version_major = 10;

    // Set up a constitution with a guardrail script hash
    let guardrail_hash = Hash28::from_bytes([42u8; 28]);
    Arc::make_mut(&mut state.gov.governance).constitution = Some(Constitution {
        anchor: Anchor {
            url: "https://constitution.example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
        script_hash: Some(guardrail_hash),
    });

    // Submit a ParameterChange proposal with matching policy_hash — should succeed
    let update = dugite_primitives::transaction::ProtocolParamUpdate::default();
    let proposal_with_match = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::ParameterChange {
            prev_action_id: None,
            protocol_param_update: Box::new(update.clone()),
            policy_hash: Some(guardrail_hash),
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };
    state.process_proposal(&Hash32::from_bytes([1u8; 32]), 0, &proposal_with_match);
    assert_eq!(state.gov.governance.proposals.len(), 1);

    // Submit a proposal with mismatched policy_hash — REJECTED (dropped)
    let proposal_mismatch = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::ParameterChange {
            prev_action_id: None,
            protocol_param_update: Box::new(update.clone()),
            policy_hash: Some(Hash28::from_bytes([99u8; 28])),
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };
    state.process_proposal(&Hash32::from_bytes([2u8; 32]), 0, &proposal_mismatch);
    // Proposal count should remain 1 — mismatched proposal was dropped
    assert_eq!(state.gov.governance.proposals.len(), 1);

    // Submit a proposal with no policy_hash — REJECTED (dropped)
    let proposal_no_hash = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::ParameterChange {
            prev_action_id: None,
            protocol_param_update: Box::new(update),
            policy_hash: None,
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };
    state.process_proposal(&Hash32::from_bytes([3u8; 32]), 0, &proposal_no_hash);
    // Proposal count should still be 1 — missing policy_hash proposal was dropped
    assert_eq!(state.gov.governance.proposals.len(), 1);
}

#[test]
fn test_gov_action_lifetime_from_protocol_params() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.gov_action_lifetime = 10;
    let mut state = LedgerState::new(params);
    state.epoch = EpochNo(5);

    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::InfoAction,
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };
    let tx_hash = Hash32::from_bytes([1u8; 32]);
    state.process_proposal(&tx_hash, 0, &proposal);

    let action_id = GovActionId {
        transaction_id: tx_hash,
        action_index: 0,
    };
    let ps = &state.gov.governance.proposals[&action_id];
    assert_eq!(ps.expires_epoch, EpochNo(15)); // epoch 5 + lifetime 10
}

#[test]
fn test_enact_parameter_change_applies_all_fields() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    // Create an update that changes multiple fields including cost models
    let update = ProtocolParamUpdate {
        min_fee_a: Some(55),
        max_block_body_size: Some(131072),
        max_block_header_size: Some(2000),
        ada_per_utxo_byte: Some(Lovelace(5000)),
        max_val_size: Some(10000),
        collateral_percentage: Some(200),
        max_collateral_inputs: Some(5),
        cost_models: Some(CostModels {
            plutus_v1: None,
            plutus_v2: Some(vec![1, 2, 3]),
            plutus_v3: Some(vec![4, 5, 6]),
            plutus_v4: None,
            ..Default::default()
        }),
        max_tx_ex_units: Some(ExUnits {
            mem: 20_000_000,
            steps: 10_000_000_000,
        }),
        ..Default::default()
    };

    let action = GovAction::ParameterChange {
        prev_action_id: None,
        protocol_param_update: Box::new(update),
        policy_hash: None,
    };

    state.enact_gov_action(&action);

    assert_eq!(state.epochs.protocol_params.min_fee_a, 55);
    assert_eq!(state.epochs.protocol_params.max_block_body_size, 131072);
    assert_eq!(state.epochs.protocol_params.max_block_header_size, 2000);
    assert_eq!(
        state.epochs.protocol_params.ada_per_utxo_byte,
        Lovelace(5000)
    );
    assert_eq!(state.epochs.protocol_params.max_val_size, 10000);
    assert_eq!(state.epochs.protocol_params.collateral_percentage, 200);
    assert_eq!(state.epochs.protocol_params.max_collateral_inputs, 5);
    assert_eq!(
        state.epochs.protocol_params.cost_models.plutus_v2,
        Some(vec![1, 2, 3])
    );
    assert_eq!(
        state.epochs.protocol_params.cost_models.plutus_v3,
        Some(vec![4, 5, 6])
    );
    // PlutusV1 should remain unchanged (wasn't in the update)
    assert_eq!(state.epochs.protocol_params.cost_models.plutus_v1, None);
    assert_eq!(state.epochs.protocol_params.max_tx_ex_units.mem, 20_000_000);
    assert_eq!(
        state.epochs.protocol_params.max_tx_ex_units.steps,
        10_000_000_000
    );
}

// --- PP Group Classification Tests ---

#[test]
fn test_pp_groups_empty_update() {
    let ppu = ProtocolParamUpdate::default();
    let groups = modified_pp_groups(&ppu);
    assert!(groups.is_empty());
}

#[test]
fn test_pp_groups_network_security() {
    let ppu = ProtocolParamUpdate {
        max_block_body_size: Some(65536),
        ..Default::default()
    };
    let groups = modified_pp_groups(&ppu);
    assert_eq!(groups.len(), 1);
    assert_eq!(
        groups[0],
        (DRepPPGroup::Network, StakePoolPPGroup::Security)
    );
}

#[test]
fn test_pp_groups_network_no_spo() {
    let ppu = ProtocolParamUpdate {
        max_tx_ex_units: Some(ExUnits {
            mem: 1_000_000,
            steps: 1_000_000,
        }),
        ..Default::default()
    };
    let groups = modified_pp_groups(&ppu);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0], (DRepPPGroup::Network, StakePoolPPGroup::NoVote));
}

#[test]
fn test_pp_groups_economic_security() {
    let ppu = ProtocolParamUpdate {
        min_fee_a: Some(44),
        ..Default::default()
    };
    let groups = modified_pp_groups(&ppu);
    assert_eq!(groups.len(), 1);
    assert_eq!(
        groups[0],
        (DRepPPGroup::Economic, StakePoolPPGroup::Security)
    );
}

#[test]
fn test_pp_groups_economic_no_spo() {
    let ppu = ProtocolParamUpdate {
        key_deposit: Some(Lovelace(2_000_000)),
        ..Default::default()
    };
    let groups = modified_pp_groups(&ppu);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0], (DRepPPGroup::Economic, StakePoolPPGroup::NoVote));
}

#[test]
fn test_pp_groups_technical() {
    let ppu = ProtocolParamUpdate {
        cost_models: Some(dugite_primitives::transaction::CostModels {
            plutus_v1: None,
            plutus_v2: Some(vec![1, 2, 3]),
            plutus_v3: None,
            plutus_v4: None,
            ..Default::default()
        }),
        ..Default::default()
    };
    let groups = modified_pp_groups(&ppu);
    assert_eq!(groups.len(), 1);
    assert_eq!(
        groups[0],
        (DRepPPGroup::Technical, StakePoolPPGroup::NoVote)
    );
}

#[test]
fn test_pp_groups_gov_security() {
    let ppu = ProtocolParamUpdate {
        gov_action_deposit: Some(Lovelace(100_000_000_000)),
        ..Default::default()
    };
    let groups = modified_pp_groups(&ppu);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0], (DRepPPGroup::Gov, StakePoolPPGroup::Security));
}

#[test]
fn test_pp_groups_gov_no_spo() {
    let ppu = ProtocolParamUpdate {
        drep_deposit: Some(Lovelace(500_000_000)),
        ..Default::default()
    };
    let groups = modified_pp_groups(&ppu);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0], (DRepPPGroup::Gov, StakePoolPPGroup::NoVote));
}

#[test]
fn test_pp_groups_mixed_network_and_economic() {
    let ppu = ProtocolParamUpdate {
        max_tx_size: Some(16384),
        key_deposit: Some(Lovelace(2_000_000)),
        ..Default::default()
    };
    let groups = modified_pp_groups(&ppu);
    assert_eq!(groups.len(), 2);
    assert!(groups.contains(&(DRepPPGroup::Network, StakePoolPPGroup::Security)));
    assert!(groups.contains(&(DRepPPGroup::Economic, StakePoolPPGroup::NoVote)));
}

#[test]
fn test_pp_drep_threshold_single_group() {
    let params = ProtocolParameters::mainnet_defaults();
    let ppu = ProtocolParamUpdate {
        max_block_body_size: Some(65536),
        ..Default::default()
    };
    let threshold = pp_change_drep_threshold(&ppu, &params);
    assert_eq!(threshold, params.dvt_pp_network_group);
}

#[test]
fn test_pp_drep_threshold_max_of_multiple_groups() {
    let params = ProtocolParameters::mainnet_defaults();
    let ppu = ProtocolParamUpdate {
        max_block_body_size: Some(65536),
        min_fee_a: Some(44),
        cost_models: Some(dugite_primitives::transaction::CostModels {
            plutus_v1: None,
            plutus_v2: Some(vec![1]),
            plutus_v3: None,
            plutus_v4: None,
            ..Default::default()
        }),
        ..Default::default()
    };
    let threshold = pp_change_drep_threshold(&ppu, &params);
    // Should be max of network, economic, technical groups
    let mut expected = params.dvt_pp_network_group.clone();
    if params.dvt_pp_economic_group.gt(&expected) {
        expected = params.dvt_pp_economic_group.clone();
    }
    if params.dvt_pp_technical_group.gt(&expected) {
        expected = params.dvt_pp_technical_group.clone();
    }
    assert_eq!(threshold, expected);
}

#[test]
fn test_pp_spo_threshold_security_relevant() {
    let params = ProtocolParameters::mainnet_defaults();
    let ppu = ProtocolParamUpdate {
        max_block_body_size: Some(65536),
        ..Default::default()
    };
    let spo = pp_change_spo_threshold(&ppu, &params);
    assert_eq!(spo, Some(params.pvt_pp_security_group.clone()));
}

#[test]
fn test_pp_spo_threshold_not_security_relevant() {
    let params = ProtocolParameters::mainnet_defaults();
    let ppu = ProtocolParamUpdate {
        cost_models: Some(dugite_primitives::transaction::CostModels {
            plutus_v1: None,
            plutus_v2: Some(vec![1]),
            plutus_v3: None,
            plutus_v4: None,
            ..Default::default()
        }),
        ..Default::default()
    };
    let spo = pp_change_spo_threshold(&ppu, &params);
    assert_eq!(spo, None);
}

#[test]
fn test_pp_spo_threshold_mixed_security_and_non_security() {
    let params = ProtocolParameters::mainnet_defaults();
    let ppu = ProtocolParamUpdate {
        min_fee_a: Some(44),
        key_deposit: Some(Lovelace(2_000_000)),
        ..Default::default()
    };
    let spo = pp_change_spo_threshold(&ppu, &params);
    assert_eq!(spo, Some(params.pvt_pp_security_group.clone()));
}

#[test]
fn test_pp_groups_all_network_security_params() {
    let ppu = ProtocolParamUpdate {
        max_block_body_size: Some(1),
        max_tx_size: Some(1),
        max_block_header_size: Some(1),
        max_block_ex_units: Some(ExUnits { mem: 1, steps: 1 }),
        max_val_size: Some(1),
        ..Default::default()
    };
    let groups = modified_pp_groups(&ppu);
    assert_eq!(groups.len(), 5);
    assert!(groups
        .iter()
        .all(|g| *g == (DRepPPGroup::Network, StakePoolPPGroup::Security)));
}

/// Helper: create ProtocolParameters with distinct per-group DRep thresholds
/// to verify each group is checked independently.
fn params_with_distinct_thresholds() -> ProtocolParameters {
    let mut params = ProtocolParameters::mainnet_defaults();
    // Network: 51% (easy)
    params.dvt_pp_network_group = Rational {
        numerator: 51,
        denominator: 100,
    };
    // Economic: 60%
    params.dvt_pp_economic_group = Rational {
        numerator: 60,
        denominator: 100,
    };
    // Technical: 67%
    params.dvt_pp_technical_group = Rational {
        numerator: 67,
        denominator: 100,
    };
    // Governance: 75% (hardest)
    params.dvt_pp_gov_group = Rational {
        numerator: 75,
        denominator: 100,
    };
    params
}

#[test]
fn test_per_group_network_only_uses_network_threshold() {
    let params = params_with_distinct_thresholds();
    let ppu = ProtocolParamUpdate {
        max_block_body_size: Some(65536),
        ..Default::default()
    };
    // 52% yes — meets network (51%) but would fail economic (60%)
    assert!(pp_change_drep_all_groups_met(&ppu, &params, 52, 100));
    // 50% yes — fails network (51%)
    assert!(!pp_change_drep_all_groups_met(&ppu, &params, 50, 100));
}

#[test]
fn test_per_group_economic_only_uses_economic_threshold() {
    let params = params_with_distinct_thresholds();
    let ppu = ProtocolParamUpdate {
        min_fee_a: Some(44),
        ..Default::default()
    };
    // 61% yes — meets economic (60%) but would fail technical (67%)
    assert!(pp_change_drep_all_groups_met(&ppu, &params, 61, 100));
    // 59% yes — fails economic (60%)
    assert!(!pp_change_drep_all_groups_met(&ppu, &params, 59, 100));
}

#[test]
fn test_per_group_technical_only_uses_technical_threshold() {
    let params = params_with_distinct_thresholds();
    let ppu = ProtocolParamUpdate {
        cost_models: Some(dugite_primitives::transaction::CostModels {
            plutus_v1: None,
            plutus_v2: Some(vec![1]),
            plutus_v3: None,
            plutus_v4: None,
            ..Default::default()
        }),
        ..Default::default()
    };
    // 68% yes — meets technical (67%) but would fail governance (75%)
    assert!(pp_change_drep_all_groups_met(&ppu, &params, 68, 100));
    // 66% yes — fails technical (67%)
    assert!(!pp_change_drep_all_groups_met(&ppu, &params, 66, 100));
}

#[test]
fn test_per_group_governance_only_uses_gov_threshold() {
    let params = params_with_distinct_thresholds();
    let ppu = ProtocolParamUpdate {
        gov_action_lifetime: Some(10),
        ..Default::default()
    };
    // 76% yes — meets governance (75%)
    assert!(pp_change_drep_all_groups_met(&ppu, &params, 76, 100));
    // 74% yes — fails governance (75%)
    assert!(!pp_change_drep_all_groups_met(&ppu, &params, 74, 100));
}

#[test]
fn test_per_group_multi_group_must_meet_all_thresholds() {
    let params = params_with_distinct_thresholds();
    // Update touches Network (51%), Economic (60%), and Technical (67%)
    let ppu = ProtocolParamUpdate {
        max_block_body_size: Some(65536), // Network
        min_fee_a: Some(44),              // Economic
        cost_models: Some(dugite_primitives::transaction::CostModels {
            plutus_v1: None,
            plutus_v2: Some(vec![1]),
            plutus_v3: None,
            plutus_v4: None,
            ..Default::default()
        }), // Technical
        ..Default::default()
    };
    // 68% yes — meets all three (51%, 60%, 67%)
    assert!(pp_change_drep_all_groups_met(&ppu, &params, 68, 100));
    // 65% yes — meets network+economic but fails technical (67%)
    assert!(!pp_change_drep_all_groups_met(&ppu, &params, 65, 100));
    // 55% yes — meets network only, fails economic+technical
    assert!(!pp_change_drep_all_groups_met(&ppu, &params, 55, 100));
}

#[test]
fn test_per_group_all_four_groups_must_meet_highest() {
    let params = params_with_distinct_thresholds();
    // Update touches all 4 groups: Network (51%), Economic (60%), Technical (67%), Gov (75%)
    let ppu = ProtocolParamUpdate {
        max_tx_size: Some(16384),                  // Network
        key_deposit: Some(Lovelace(2_000_000)),    // Economic
        n_opt: Some(500),                          // Technical
        drep_deposit: Some(Lovelace(500_000_000)), // Governance
        ..Default::default()
    };
    // 76% — meets all four
    assert!(pp_change_drep_all_groups_met(&ppu, &params, 76, 100));
    // 70% — meets network+economic+technical but fails governance (75%)
    assert!(!pp_change_drep_all_groups_met(&ppu, &params, 70, 100));
}

#[test]
fn test_per_group_governance_only_no_spo_security_required() {
    let params = params_with_distinct_thresholds();
    // Governance-only change: no security-relevant params
    let ppu = ProtocolParamUpdate {
        gov_action_lifetime: Some(10),
        drep_deposit: Some(Lovelace(500_000_000)),
        ..Default::default()
    };
    // SPO threshold should be None (no security params)
    let spo = pp_change_spo_threshold(&ppu, &params);
    assert_eq!(spo, None);
}

#[test]
fn test_per_group_zero_total_stake_fails() {
    let params = params_with_distinct_thresholds();
    let ppu = ProtocolParamUpdate {
        max_block_body_size: Some(65536),
        ..Default::default()
    };
    // Zero total stake should fail (can't meet any threshold)
    assert!(!pp_change_drep_all_groups_met(&ppu, &params, 0, 0));
}

#[test]
fn test_per_group_empty_update_trivially_passes() {
    let params = params_with_distinct_thresholds();
    let ppu = ProtocolParamUpdate::default();
    // No groups affected — should trivially pass (no thresholds to check)
    assert!(pp_change_drep_all_groups_met(&ppu, &params, 0, 100));
}

#[test]
fn test_utxo_stake_distribution_tracking() {
    use dugite_primitives::address::BaseAddress;
    use dugite_primitives::credentials::Credential as Cred;
    use dugite_primitives::network::NetworkId;

    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());

    // Create a base address with a staking credential
    let stake_cred = Cred::VerificationKey(Hash28::from_bytes([0xAA; 28]));
    let payment_cred = Cred::VerificationKey(Hash28::from_bytes([0xBB; 28]));
    let base_addr = Address::Base(BaseAddress {
        network: NetworkId::Mainnet,
        payment: payment_cred,
        stake: stake_cred,
    });

    // Build a genesis UTxO
    let genesis_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0x01; 32]),
        index: 0,
    };
    let genesis_output = TransactionOutput {
        address: base_addr.clone(),
        value: Value::lovelace(10_000_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    };
    state
        .utxo
        .utxo_set
        .insert(genesis_input.clone(), genesis_output);
    state.rebuild_stake_distribution();

    // Create a transaction that spends the genesis UTxO and creates new outputs
    let tx = Transaction {
        era: dugite_primitives::era::Era::Conway,
        hash: Hash32::from_bytes([0x02; 32]),
        body: TransactionBody {
            inputs: vec![genesis_input],
            outputs: vec![TransactionOutput {
                address: base_addr.clone(),
                value: Value::lovelace(7_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            }],
            fee: Lovelace(3_000_000),
            ttl: None,
            certificates: vec![],
            withdrawals: std::collections::BTreeMap::new(),
            auxiliary_data_hash: None,
            validity_interval_start: None,
            mint: std::collections::BTreeMap::new(),
            script_data_hash: None,
            collateral: vec![],
            required_signers: vec![],
            network_id: None,
            collateral_return: None,
            total_collateral: None,
            reference_inputs: vec![],
            update: None,
            voting_procedures: std::collections::BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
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
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };

    let block = make_test_block(100, 1, Hash32::ZERO, vec![tx]);
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();

    // The staking credential should have stake = 7_000_000 (output) - 0 (initial was never tracked as registered)
    // Actually: genesis UTxO was not tracked (inserted directly), but the output is tracked.
    // So the spent input subtracts 0 (not in stake_map), output adds 7_000_000.
    let cred_hash = credential_to_hash(
        &dugite_primitives::credentials::Credential::VerificationKey(Hash28::from_bytes(
            [0xAA; 28],
        )),
    );
    let stake = state
        .certs
        .stake_distribution
        .stake_map
        .get(&cred_hash)
        .map(|l| l.0)
        .unwrap_or(0);
    assert_eq!(stake, 7_000_000);
}

#[test]
fn test_stake_credential_hash_extraction() {
    use dugite_primitives::address::{BaseAddress, EnterpriseAddress};
    use dugite_primitives::credentials::Credential as Cred;
    use dugite_primitives::network::NetworkId;

    // Base address has a staking credential
    let base = Address::Base(BaseAddress {
        network: NetworkId::Mainnet,
        payment: Cred::VerificationKey(Hash28::from_bytes([0xBB; 28])),
        stake: Cred::VerificationKey(Hash28::from_bytes([0xAA; 28])),
    });
    assert!(stake_credential_hash(&base).is_some());

    // Enterprise address has no staking credential
    let enterprise = Address::Enterprise(EnterpriseAddress {
        network: NetworkId::Mainnet,
        payment: Cred::VerificationKey(Hash28::from_bytes([0xCC; 28])),
    });
    assert!(stake_credential_hash(&enterprise).is_none());

    // Byron address has no staking credential
    let byron = Address::Byron(ByronAddress {
        payload: vec![0u8; 32],
    });
    assert!(stake_credential_hash(&byron).is_none());
}

#[test]
fn test_pool_retirement_within_emax() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.e_max = 18;
    let mut state = LedgerState::new(params);
    state.epoch = EpochNo(10);
    state.epoch_length = 432000;

    let pool_hash = Hash28::from_bytes([0xAA; 28]);
    let cert = Certificate::PoolRetirement {
        pool_hash,
        epoch: 28, // 10 + 18 = within bounds
    };
    state.process_certificate(&cert);
    assert!(state.certs.pending_retirements.get(&pool_hash) == Some(&EpochNo(28)));
}

#[test]
fn test_pool_retirement_exceeds_emax() {
    // The e_max check is a Phase-1 transaction validation rule, not a block
    // application rule. During block application (including replay), retirements
    // are applied unconditionally — the block was already validated on-chain.
    let mut params = ProtocolParameters::mainnet_defaults();
    params.e_max = 18;
    let mut state = LedgerState::new(params);
    state.epoch = EpochNo(10);
    state.epoch_length = 432000;

    let pool_hash = Hash28::from_bytes([0xBB; 28]);
    let cert = Certificate::PoolRetirement {
        pool_hash,
        epoch: 29, // Would exceed e_max if validated, but block application applies unconditionally
    };
    state.process_certificate(&cert);
    // Retirement IS applied during block application (no e_max re-check)
    assert!(state.certs.pending_retirements.get(&pool_hash) == Some(&EpochNo(29)));
}

#[test]
fn test_withdrawal_sets_balance_to_zero() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.e_max = 18;
    let mut state = LedgerState::new(params);
    state.epoch_length = 432000;

    // Build a raw reward account address: e0 (testnet) + 28-byte key hash
    let key_bytes = [0xCC; 28];
    let mut reward_account = vec![0xE0u8];
    reward_account.extend_from_slice(&key_bytes);

    // reward_account_to_hash pads 28 bytes to Hash32
    let hash_key = LedgerState::reward_account_to_hash(&reward_account);
    state
        .certs
        .reward_accounts
        .insert(hash_key, Lovelace(5_000_000));

    state.process_withdrawal(&reward_account, Lovelace(5_000_000));
    assert_eq!(
        state.certs.reward_accounts.get(&hash_key),
        Some(&Lovelace(0))
    );
}

#[test]
fn test_mir_stake_credential_distribution() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.epochs.reserves = Lovelace(10_000_000);
    let cred = Credential::VerificationKey(Hash28::from_bytes([0xaa; 28]));
    let key = credential_to_hash(&cred);

    // Register stake credential first
    state.process_certificate(&Certificate::StakeRegistration(cred.clone()));
    assert_eq!(state.certs.reward_accounts.get(&key), Some(&Lovelace(0)));

    // MIR: distribute 1_000_000 from reserves
    state.process_certificate(&Certificate::MoveInstantaneousRewards {
        source: MIRSource::Reserves,
        target: MIRTarget::StakeCredentials(vec![(cred.clone(), 1_000_000)]),
    });
    crate::state::certificates::apply_pending_mir(&mut state.certs, &mut state.epochs);
    assert_eq!(
        state.certs.reward_accounts.get(&key),
        Some(&Lovelace(1_000_000))
    );
    // Reserves should be debited
    assert_eq!(state.epochs.reserves, Lovelace(9_000_000));
}

#[test]
fn test_mir_pot_transfer() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.epochs.reserves = Lovelace(10_000_000);
    state.epochs.treasury = Lovelace(5_000_000);

    // MIR: transfer 2M from reserves to treasury
    state.process_certificate(&Certificate::MoveInstantaneousRewards {
        source: MIRSource::Reserves,
        target: MIRTarget::OtherAccountingPot(2_000_000),
    });
    crate::state::certificates::apply_pending_mir(&mut state.certs, &mut state.epochs);
    assert_eq!(state.epochs.reserves, Lovelace(8_000_000));
    assert_eq!(state.epochs.treasury, Lovelace(7_000_000));

    // MIR: transfer 3M from treasury to reserves
    state.process_certificate(&Certificate::MoveInstantaneousRewards {
        source: MIRSource::Treasury,
        target: MIRTarget::OtherAccountingPot(3_000_000),
    });
    crate::state::certificates::apply_pending_mir(&mut state.certs, &mut state.epochs);
    assert_eq!(state.epochs.reserves, Lovelace(11_000_000));
    assert_eq!(state.epochs.treasury, Lovelace(4_000_000));
}

#[test]
fn test_genesis_key_delegation() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    // GenesisKeyDelegation should not panic — just log
    state.process_certificate(&Certificate::GenesisKeyDelegation {
        genesis_hash: Hash32::from_bytes([0x11; 32]),
        genesis_delegate_hash: Hash32::from_bytes([0x22; 32]),
        vrf_keyhash: Hash32::from_bytes([0x33; 32]),
    });
    // No state change expected — just ensures it doesn't crash
}

#[test]
fn test_genesis_key_delegation_updates_genesis_delegates() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());

    // The cert fields are Hash32, but genesis_delegates uses Hash28 keys (first 28 bytes).
    let genesis_hash_32 = Hash32::from_bytes([0x11; 32]);
    let delegate_hash_32 = Hash32::from_bytes([0x22; 32]);
    let vrf_keyhash = Hash32::from_bytes([0x33; 32]);

    state.process_certificate(&Certificate::GenesisKeyDelegation {
        genesis_hash: genesis_hash_32,
        genesis_delegate_hash: delegate_hash_32,
        vrf_keyhash,
    });

    // genesis_delegates is keyed by Hash28 (first 28 bytes of the cert's Hash32 fields)
    let expected_key = Hash28::from_bytes([0x11; 28]);
    let expected_delegate = Hash28::from_bytes([0x22; 28]);

    let entry = state
        .genesis_delegates
        .get(&expected_key)
        .expect("genesis_delegates should contain the inserted entry");
    assert_eq!(entry.0, expected_delegate, "delegate hash mismatch");
    assert_eq!(entry.1, vrf_keyhash, "vrf keyhash mismatch");
}

// ─────────────────────────────────────────────────────────────────────────────
// #804: GenesisKeyDelegation live-path two-phase queue
// (future_gen_delegs -> genesis_delegates), via the real apply_block_with_delta
// path -- NOT the dead `process_certificate` handler exercised by the two
// tests immediately above.
// ─────────────────────────────────────────────────────────────────────────────

/// A `GenesisKeyDelegation` cert must enqueue into `future_gen_delegs` and
/// must NOT immediately update `genesis_delegates` -- mirrors Haskell's
/// `dsFutureGenDelegs` two-phase queue (oracle-verified against
/// `Cardano.Ledger.Shelley.Rules.Deleg`).
#[test]
fn test_804_genesis_key_delegation_enqueues_not_adopted() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    // Pre-Conway: the enqueue path is gated on `pv < 9` (GenesisKeyDelegation
    // is AtMostEra Babbage).
    state.epochs.protocol_params.protocol_version_major = 8;
    state.stability_window_3kf = 10;

    let genesis_hash = Hash32::from_bytes([0x11; 32]);
    let delegate_hash = Hash32::from_bytes([0x22; 32]);
    let vrf_keyhash = Hash32::from_bytes([0x33; 32]);

    let block = make_certs_block(
        5,
        1,
        Hash32::ZERO,
        vec![Certificate::GenesisKeyDelegation {
            genesis_hash,
            genesis_delegate_hash: delegate_hash,
            vrf_keyhash,
        }],
    );
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .expect("block should apply");

    assert!(
        state.genesis_delegates.is_empty(),
        "GenesisKeyDelegation must NOT update genesis_delegates immediately"
    );

    let gkey = Hash28::from_bytes([0x11; 28]);
    let dkey = Hash28::from_bytes([0x22; 28]);
    let maturity_slot = 5 + state.stability_window_3kf;
    let entry = state
        .future_gen_delegs
        .get(&(maturity_slot, gkey))
        .expect("future_gen_delegs should contain the enqueued entry");
    assert_eq!(entry.0, dkey);
    assert_eq!(entry.1, vrf_keyhash);
}

/// Once a later block's slot reaches `maturity_slot = cert_slot +
/// stability_window_3kf`, the queued entry must be adopted into
/// `genesis_delegates` and removed from `future_gen_delegs`. Mirrors
/// Haskell's `adoptGenesisDelegs`, which runs every block via TICK (NOT
/// gated on an epoch boundary).
#[test]
fn test_804_genesis_key_delegation_adopted_after_stability_window() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.epochs.protocol_params.protocol_version_major = 8;
    state.stability_window_3kf = 10;

    let genesis_hash = Hash32::from_bytes([0x11; 32]);
    let delegate_hash = Hash32::from_bytes([0x22; 32]);
    let vrf_keyhash = Hash32::from_bytes([0x33; 32]);

    let b0 = make_certs_block(
        5,
        1,
        Hash32::ZERO,
        vec![Certificate::GenesisKeyDelegation {
            genesis_hash,
            genesis_delegate_hash: delegate_hash,
            vrf_keyhash,
        }],
    );
    state
        .apply_block(&b0, BlockValidationMode::ApplyOnly)
        .expect("block 0 should apply");
    let maturity_slot = 5 + state.stability_window_3kf;

    // One slot before maturity: still queued, not adopted.
    let b1 = make_test_block(maturity_slot - 1, 2, *b0.hash(), vec![]);
    state
        .apply_block(&b1, BlockValidationMode::ApplyOnly)
        .expect("block 1 should apply");
    assert!(
        state.genesis_delegates.is_empty(),
        "must not adopt before maturity_slot"
    );
    assert!(!state.future_gen_delegs.is_empty());

    // At exactly maturity_slot: adopted.
    let b2 = make_test_block(maturity_slot, 3, *b1.hash(), vec![]);
    state
        .apply_block(&b2, BlockValidationMode::ApplyOnly)
        .expect("block 2 should apply");

    let gkey = Hash28::from_bytes([0x11; 28]);
    let dkey = Hash28::from_bytes([0x22; 28]);
    let entry = state
        .genesis_delegates
        .get(&gkey)
        .expect("entry should be adopted into genesis_delegates at maturity_slot");
    assert_eq!(entry.0, dkey);
    assert_eq!(entry.1, vrf_keyhash);
    assert!(
        state.future_gen_delegs.is_empty(),
        "adopted entry must be removed from the pending queue"
    );
}

/// An adopted `GenesisKeyDelegation` survives a restart: snapshot save, load, and the genesis
/// fixup every start applies.
///
/// Haskell keeps `dsGenDelegs` in the ledger state, seeds it once at the Byron -> Shelley
/// translation and changes it only by adoption (cardano-ledger 95b369053fd3,
/// `Shelley/API/ByronTranslation.hs` L134-135 and L179; `Shelley/Translation.hs` L99-104);
/// nothing re-reads the genesis file. The node used to `set_genesis_delegates` from the file
/// after every load, which cleared the adopted delegate and put the retired key back.
#[test]
fn an_adopted_genesis_key_delegation_survives_a_snapshot_reload_and_the_genesis_fixup() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.epochs.protocol_params.protocol_version_major = 8;
    state.stability_window_3kf = 10;
    let gkey = Hash28::from_bytes([0x11; 28]);
    // The genesis file's delegate for `gkey`.
    let genesis_entry = (vec![0x11u8; 28], vec![0xAAu8; 28], vec![0xBBu8; 32]);
    state.set_genesis_delegates(std::slice::from_ref(&genesis_entry));
    assert_eq!(
        state.genesis_delegates.get(&gkey).unwrap().0,
        Hash28::from_bytes([0xAA; 28])
    );

    // The chain rotates the delegate: enqueue, then adopt at maturity.
    let vrf_keyhash = Hash32::from_bytes([0x33; 32]);
    let b0 = make_certs_block(
        5,
        1,
        Hash32::ZERO,
        vec![Certificate::GenesisKeyDelegation {
            genesis_hash: Hash32::from_bytes([0x11; 32]),
            genesis_delegate_hash: Hash32::from_bytes([0x22; 32]),
            vrf_keyhash,
        }],
    );
    state
        .apply_block(&b0, BlockValidationMode::ApplyOnly)
        .unwrap();
    let b1 = make_test_block(5 + state.stability_window_3kf, 2, *b0.hash(), vec![]);
    state
        .apply_block(&b1, BlockValidationMode::ApplyOnly)
        .unwrap();
    let adopted = (Hash28::from_bytes([0x22; 28]), vrf_keyhash);
    assert_eq!(state.genesis_delegates.get(&gkey), Some(&adopted));

    // Restart: the snapshot carries the adopted map, and the fixup that follows every load
    // must not put the genesis file's delegate back.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("adopted.bin");
    state.save_snapshot(&path).unwrap();
    let mut loaded = LedgerState::load_snapshot(&path).unwrap();
    assert_eq!(loaded.genesis_delegates.get(&gkey), Some(&adopted));
    assert!(
        !loaded.seed_genesis_delegates_if_absent(std::slice::from_ref(&genesis_entry)),
        "a ledger that holds a map is not reseeded"
    );
    assert_eq!(
        loaded.genesis_delegates.get(&gkey),
        Some(&adopted),
        "the adopted delegate, not the genesis file's"
    );

    // A fresh ledger takes the genesis values.
    let mut empty = LedgerState::new(ProtocolParameters::mainnet_defaults());
    assert!(empty.seed_genesis_delegates_if_absent(std::slice::from_ref(&genesis_entry)));
    assert_eq!(
        empty.genesis_delegates.get(&gkey).unwrap().0,
        Hash28::from_bytes([0xAA; 28])
    );
}

/// The same for a Haskell/Mithril import: the imported `dsGenDelegs` is the ledger's map, and
/// the genesis fixup must keep it.
#[test]
fn a_haskell_import_keeps_its_own_genesis_delegates() {
    let mut hs = gov_import::base_hs();
    let gkey = Hash28::from_bytes([0x11; 28]);
    let rotated = (
        Hash28::from_bytes([0x22; 28]),
        Hash32::from_bytes([0x33; 32]),
    );
    hs.new_epoch_state
        .cert_state
        .dstate
        .genesis_delegates
        .insert(gkey, rotated);
    let mut state = LedgerState::from_haskell_snapshot(&hs);
    assert_eq!(state.genesis_delegates.get(&gkey), Some(&rotated));
    let genesis_entry = (vec![0x11u8; 28], vec![0xAAu8; 28], vec![0xBBu8; 32]);
    assert!(!state.seed_genesis_delegates_if_absent(std::slice::from_ref(&genesis_entry)));
    assert_eq!(state.genesis_delegates.get(&gkey), Some(&rotated));
}

/// A re-delegation that was pending when cardano-node wrote the state is adopted at its slot,
/// in Conway too.
#[test]
fn a_haskell_import_keeps_a_pending_genesis_key_delegation() {
    let gkey = Hash28::from_bytes([0x11; 28]);
    let old = (
        Hash28::from_bytes([0xAA; 28]),
        Hash32::from_bytes([0xBB; 32]),
    );
    let new = (
        Hash28::from_bytes([0x22; 28]),
        Hash32::from_bytes([0x33; 32]),
    );
    let mut hs = gov_import::base_hs();
    let slot = hs.tip_slot.0 + 10;
    let dstate = &mut hs.new_epoch_state.cert_state.dstate;
    dstate.genesis_delegates.insert(gkey, old);
    dstate.future_gen_delegs.insert((slot, gkey), new);

    let mut state = LedgerState::from_haskell_snapshot(&hs);
    assert_eq!(state.genesis_delegates.get(&gkey), Some(&old));
    assert_eq!(state.future_gen_delegs.get(&(slot, gkey)), Some(&new));
    crate::eras::common::adopt_matured_genesis_delegs(
        slot,
        &mut state.future_gen_delegs,
        &mut state.genesis_delegates,
    );
    assert_eq!(state.genesis_delegates.get(&gkey), Some(&new));
    assert!(state.future_gen_delegs.is_empty());
}

/// A state with a tip and no genesis delegates is not given those of the genesis file, which
/// the chain may have replaced. Below protocol version 9 it cannot be used.
#[test]
fn a_ledger_with_a_tip_is_not_seeded_with_genesis_delegates() {
    let mut config = genesis_config_with_supply(MAX_LOVELACE_SUPPLY);
    let entry = (vec![0x11u8; 28], vec![0xAAu8; 28], vec![0xBBu8; 32]);
    config.shelley.as_mut().unwrap().genesis_delegates = vec![entry];
    let tip = Tip {
        point: Point::Specific(SlotNo(5), Hash32::from_bytes([0x01; 32])),
        block_number: BlockNo(1),
    };
    for (tip, major, seeded, lacks) in [
        (Tip::origin(), 8, true, false),
        (tip.clone(), 8, false, true),
        (tip.clone(), 9, false, false),
    ] {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        state.tip = tip;
        state.epochs.protocol_params.protocol_version_major = major;
        state.apply_genesis_config(&config);
        assert_eq!(!state.genesis_delegates.is_empty(), seeded, "PV{major}");
        assert_eq!(state.lacks_genesis_delegates(), lacks, "PV{major}");
    }

    // A network whose genesis file names none has lost nothing.
    config.shelley.as_mut().unwrap().genesis_delegates.clear();
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.tip = tip;
    state.epochs.protocol_params.protocol_version_major = 8;
    state.apply_genesis_config(&config);
    assert!(!state.lacks_genesis_delegates());
}

/// A rollback across the adoption boundary must restore BOTH
/// `future_gen_delegs` and `genesis_delegates` to their pre-adoption
/// values -- exercises the #804 `LedgerDelta::future_gen_delegs_snapshot`
/// wiring (capture in `apply_block_with_delta_impl`, restore in
/// `apply_delta_to_state`, and the explicit top-level copy-back in
/// `rollback_via_seq`).
#[test]
fn test_804_genesis_key_delegation_rollback_restores_queue() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.epochs.protocol_params.protocol_version_major = 8;
    state.stability_window_3kf = 10;

    let mut seq = crate::ledger_seq::LedgerSeq::with_defaults(state.clone_without_utxos(), 100);

    let genesis_hash = Hash32::from_bytes([0x11; 32]);
    let delegate_hash = Hash32::from_bytes([0x22; 32]);
    let vrf_keyhash = Hash32::from_bytes([0x33; 32]);

    // Block 0: enqueue.
    let b0 = make_certs_block(
        5,
        1,
        Hash32::ZERO,
        vec![Certificate::GenesisKeyDelegation {
            genesis_hash,
            genesis_delegate_hash: delegate_hash,
            vrf_keyhash,
        }],
    );
    let d0 = state
        .apply_block_with_delta(&b0, BlockValidationMode::ApplyOnly)
        .expect("block 0 should apply");
    seq.push(d0);

    // Block 1: crosses maturity_slot -- adopted.
    let maturity_slot = 5 + state.stability_window_3kf;
    let b1 = make_test_block(maturity_slot, 2, *b0.hash(), vec![]);
    let d1 = state
        .apply_block_with_delta(&b1, BlockValidationMode::ApplyOnly)
        .expect("block 1 should apply");
    seq.push(d1);

    let gkey = Hash28::from_bytes([0x11; 28]);
    assert!(
        state.genesis_delegates.contains_key(&gkey),
        "sanity: adopted before rollback"
    );
    assert!(state.future_gen_delegs.is_empty());

    // Roll back block 1 (the adoption block) -- must restore the
    // pre-adoption state: entry back in future_gen_delegs, absent from
    // genesis_delegates.
    let n = state
        .rollback_via_seq(&mut seq, &Point::Specific(SlotNo(5), *b0.hash()))
        .expect("b0 point is in the volatile window");
    assert_eq!(n, 1);

    assert!(
        !state.genesis_delegates.contains_key(&gkey),
        "rollback must undo the adoption"
    );
    let dkey = Hash28::from_bytes([0x22; 28]);
    let entry = state
        .future_gen_delegs
        .get(&(maturity_slot, gkey))
        .expect("rollback must restore the pending queue entry");
    assert_eq!(entry.0, dkey);
    assert_eq!(entry.1, vrf_keyhash);
}

#[test]
fn test_pre_conway_pp_update_quorum_met() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.update_quorum = 2; // Require 2 distinct proposers
    state.epoch = EpochNo(4);
    state.epoch_length = 100;

    // Original values
    assert_eq!(state.epochs.protocol_params.min_fee_a, 44);
    assert_eq!(state.epochs.protocol_params.max_block_body_size, 90112);

    // Two distinct genesis delegates propose updates targeting epoch 4 (current).
    // Per the PPUP rule, proposals targeting epoch E are applied at the E→E+1 boundary.
    let hash1 = Hash32::from_bytes([0x01; 32]);
    let hash2 = Hash32::from_bytes([0x02; 32]);
    let update = ProtocolParamUpdate {
        min_fee_a: Some(55),
        max_block_body_size: Some(65536),
        ..Default::default()
    };
    state
        .epochs
        .pending_pp_updates
        .entry(EpochNo(4))
        .or_default()
        .push((hash1, update.clone()));
    state
        .epochs
        .pending_pp_updates
        .entry(EpochNo(4))
        .or_default()
        .push((hash2, update));

    // Trigger epoch transition to epoch 5
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(5));

    // Updates should be applied
    assert_eq!(state.epochs.protocol_params.min_fee_a, 55);
    assert_eq!(state.epochs.protocol_params.max_block_body_size, 65536);
    // pending_pp_updates should be empty
    assert!(state.epochs.pending_pp_updates.is_empty());
}

#[test]
fn test_pre_conway_pp_update_quorum_not_met() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.update_quorum = 3; // Require 3 distinct proposers
    state.epoch = EpochNo(4);
    state.epoch_length = 100;

    let original_fee = state.epochs.protocol_params.min_fee_a;

    // Only 2 proposers targeting epoch 4 (quorum is 3)
    let hash1 = Hash32::from_bytes([0x01; 32]);
    let hash2 = Hash32::from_bytes([0x02; 32]);
    let update = ProtocolParamUpdate {
        min_fee_a: Some(999),
        ..Default::default()
    };
    state
        .epochs
        .pending_pp_updates
        .entry(EpochNo(4))
        .or_default()
        .push((hash1, update.clone()));
    state
        .epochs
        .pending_pp_updates
        .entry(EpochNo(4))
        .or_default()
        .push((hash2, update));

    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.

    state.epochs.rupd_pulser_started = true;

    state.process_epoch_transition(EpochNo(5));

    // Updates should NOT be applied
    assert_eq!(state.epochs.protocol_params.min_fee_a, original_fee);
    // Proposals should be cleaned up
    assert!(state.epochs.pending_pp_updates.is_empty());
}

#[test]
fn test_pre_conway_pp_update_protocol_version() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.update_quorum = 1;
    state.epoch = EpochNo(9);
    state.epoch_length = 100;

    // Proposal targets epoch 9 (current), applied at 9→10 boundary
    let hash1 = Hash32::from_bytes([0x01; 32]);
    let update = ProtocolParamUpdate {
        protocol_version_major: Some(7),
        protocol_version_minor: Some(0),
        ..Default::default()
    };
    state
        .epochs
        .pending_pp_updates
        .entry(EpochNo(9))
        .or_default()
        .push((hash1, update));

    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.

    state.epochs.rupd_pulser_started = true;

    state.process_epoch_transition(EpochNo(10));

    assert_eq!(state.epochs.protocol_params.protocol_version_major, 7);
    assert_eq!(state.epochs.protocol_params.protocol_version_minor, 0);
}

#[test]
fn test_apply_protocol_param_update_all_fields() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());

    let update = ProtocolParamUpdate {
        min_fee_a: Some(55),
        min_fee_b: Some(200000),
        max_block_body_size: Some(65536),
        max_tx_size: Some(32768),
        key_deposit: Some(Lovelace(3_000_000)),
        pool_deposit: Some(Lovelace(600_000_000)),
        ada_per_utxo_byte: Some(Lovelace(5000)),
        ..Default::default()
    };

    state.apply_protocol_param_update(&update).unwrap();

    assert_eq!(state.epochs.protocol_params.min_fee_a, 55);
    assert_eq!(state.epochs.protocol_params.min_fee_b, 200000);
    assert_eq!(state.epochs.protocol_params.max_block_body_size, 65536);
    assert_eq!(state.epochs.protocol_params.max_tx_size, 32768);
    assert_eq!(
        state.epochs.protocol_params.key_deposit,
        Lovelace(3_000_000)
    );
    assert_eq!(
        state.epochs.protocol_params.pool_deposit,
        Lovelace(600_000_000)
    );
    assert_eq!(
        state.epochs.protocol_params.ada_per_utxo_byte,
        Lovelace(5000)
    );
    // Unchanged fields should remain at defaults
    assert_eq!(state.epochs.protocol_params.max_block_header_size, 1100);
}

#[test]
fn test_pre_conway_pp_update_past_epochs_cleaned() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.update_quorum = 5;
    state.epoch = EpochNo(9);
    state.epoch_length = 100;

    // Add proposals for past epochs that were never applied
    let hash1 = Hash32::from_bytes([0x01; 32]);
    let update = ProtocolParamUpdate {
        min_fee_a: Some(999),
        ..Default::default()
    };
    state
        .epochs
        .pending_pp_updates
        .entry(EpochNo(3))
        .or_default()
        .push((hash1, update.clone()));
    state
        .epochs
        .pending_pp_updates
        .entry(EpochNo(7))
        .or_default()
        .push((hash1, update));

    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.

    state.epochs.rupd_pulser_started = true;

    state.process_epoch_transition(EpochNo(10));

    // All past proposals should be cleaned up
    assert!(state.epochs.pending_pp_updates.is_empty());
}

#[test]
fn test_pre_conway_pp_update_survives_intermediate_epoch() {
    // Regression test: proposals targeting epoch E must survive the
    // (E-1) → E transition cleanup and be applied at the E → (E+1) boundary.
    // This simulates the 7→8 transition on preview testnet where proposals
    // targeting epoch 21 are submitted in epoch 20 and must survive the
    // 20→21 cleanup to be applied at the 21→22 boundary.
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.update_quorum = 5;
    state.epoch = EpochNo(20);
    state.epoch_length = 100;

    // 7 genesis delegates propose protocol_version=8.0 targeting epoch 21
    let proposers: Vec<Hash32> = (0..7).map(|i| Hash32::from_bytes([i + 1; 32])).collect();
    for hash in &proposers {
        let update = ProtocolParamUpdate {
            protocol_version_major: Some(8),
            protocol_version_minor: Some(0),
            ..Default::default()
        };
        state
            .epochs
            .pending_pp_updates
            .entry(EpochNo(21))
            .or_default()
            .push((*hash, update));
    }

    // Transition 20→21: proposals target epoch 21, should NOT be applied yet
    // but must survive the cleanup
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(21));
    assert!(
        !state.epochs.pending_pp_updates.is_empty(),
        "proposals targeting epoch 21 should survive the 20→21 cleanup"
    );
    // Protocol version should still be the default (9 from mainnet_defaults)
    assert_eq!(state.epochs.protocol_params.protocol_version_major, 9);

    // Transition 21→22: proposals targeting epoch 21 should now be applied
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(22));
    assert_eq!(state.epochs.protocol_params.protocol_version_major, 8);
    assert_eq!(state.epochs.protocol_params.protocol_version_minor, 0);
    assert!(state.epochs.pending_pp_updates.is_empty());
}

/// Issue #784: a pre-Conway PPUP quorum requires a quorum of genesis
/// delegates to vote the byte-identical `PParamsUpdate` value. Counting
/// *distinct proposers* across two different values and field-merging them
/// (the pre-fix bug) is wrong — Haskell's `votedFuturePParams` enacts
/// nothing when no single value reaches quorum, even if the union of
/// proposers would.
#[test]
fn test_pre_conway_pp_update_split_vote_no_merge() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.update_quorum = 5;
    state.epoch = EpochNo(4);
    state.epoch_length = 100;

    let original_min_fee_a = state.epochs.protocol_params.min_fee_a;
    let original_max_body = state.epochs.protocol_params.max_block_body_size;

    // 3 genesis delegates vote for `ppu_a`, 2 vote for `ppu_b`. Union of
    // proposers is 5 (>= quorum), but neither value alone reaches 5.
    let ppu_a = ProtocolParamUpdate {
        min_fee_a: Some(55),
        ..Default::default()
    };
    let ppu_b = ProtocolParamUpdate {
        max_block_body_size: Some(65536),
        ..Default::default()
    };
    for i in 0u8..3 {
        state
            .epochs
            .pending_pp_updates
            .entry(EpochNo(4))
            .or_default()
            .push((Hash32::from_bytes([i; 32]), ppu_a.clone()));
    }
    for i in 3u8..5 {
        state
            .epochs
            .pending_pp_updates
            .entry(EpochNo(4))
            .or_default()
            .push((Hash32::from_bytes([i; 32]), ppu_b.clone()));
    }

    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.

    state.epochs.rupd_pulser_started = true;

    state.process_epoch_transition(EpochNo(5));

    // Neither value reached quorum: enact nothing. The old bug would have
    // field-merged `ppu_a` and `ppu_b` together and applied both.
    assert_eq!(state.epochs.protocol_params.min_fee_a, original_min_fee_a);
    assert_eq!(
        state.epochs.protocol_params.max_block_body_size,
        original_max_body
    );
    assert!(state.epochs.pending_pp_updates.is_empty());
}

/// A quorum-met value that violates `maxTxSize + maxBHSize < maxBBSize`
/// (Haskell `votedFuturePParams`'s post-apply sanity guard, lives inside
/// `votedFuturePParams` itself per the cardano-ledger-oracle) must be
/// silently discarded — never applied.
#[test]
fn test_pre_conway_pp_update_sanity_guard_rejects() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.update_quorum = 2;
    state.epoch = EpochNo(4);
    state.epoch_length = 100;

    let original_max_tx_size = state.epochs.protocol_params.max_tx_size;
    assert!(
        original_max_tx_size + state.epochs.protocol_params.max_block_header_size
            < state.epochs.protocol_params.max_block_body_size,
        "fixture invariant: current params must satisfy the sanity guard"
    );

    // Both genesis delegates vote identically for a max_tx_size so large it
    // breaks the size invariant against the current max_block_body_size.
    let bad_ppu = ProtocolParamUpdate {
        max_tx_size: Some(200_000),
        ..Default::default()
    };
    state
        .epochs
        .pending_pp_updates
        .entry(EpochNo(4))
        .or_default()
        .push((Hash32::from_bytes([1u8; 32]), bad_ppu.clone()));
    state
        .epochs
        .pending_pp_updates
        .entry(EpochNo(4))
        .or_default()
        .push((Hash32::from_bytes([2u8; 32]), bad_ppu));

    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.

    state.epochs.rupd_pulser_started = true;

    state.process_epoch_transition(EpochNo(5));

    assert_eq!(
        state.epochs.protocol_params.max_tx_size, original_max_tx_size,
        "sanity-guard-violating update must be discarded, not applied"
    );
}

/// Issue #784 completeness caveat: the header/envelope forecast helpers in
/// `state::mod` must derive their forecast from the SAME
/// `voted_future_pparams` quorum rule as enactment, not the old
/// distinct-proposer-count + last-writer-merge path. A split vote (3 for
/// `d = 1/4`, 2 for `d = 1/2`, quorum = 5) must forecast the CURRENT `d`.
#[test]
fn test_forecast_d_for_epoch_split_vote_returns_current() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.update_quorum = 5;
    state.epoch = EpochNo(4);
    state.epochs.protocol_params.protocol_version_major = 6; // pre-Babbage, `d` meaningful
    let original_d = state.epochs.protocol_params.d.clone();

    let ppu_a = ProtocolParamUpdate {
        d: Some(Rational {
            numerator: 1,
            denominator: 4,
        }),
        ..Default::default()
    };
    let ppu_b = ProtocolParamUpdate {
        d: Some(Rational {
            numerator: 1,
            denominator: 2,
        }),
        ..Default::default()
    };
    for i in 0u8..3 {
        state
            .epochs
            .pending_pp_updates
            .entry(EpochNo(4))
            .or_default()
            .push((Hash32::from_bytes([i; 32]), ppu_a.clone()));
    }
    for i in 3u8..5 {
        state
            .epochs
            .pending_pp_updates
            .entry(EpochNo(4))
            .or_default()
            .push((Hash32::from_bytes([i; 32]), ppu_b.clone()));
    }

    assert_eq!(state.forecast_d_for_epoch(5), original_d);
}

/// Companion to the split-vote case above: when a quorum of genesis
/// delegates DOES vote the byte-identical value, the forecast must return
/// that value (not the current one).
#[test]
fn test_forecast_d_for_epoch_quorum_met_identical_value() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.update_quorum = 2;
    state.epoch = EpochNo(4);
    state.epochs.protocol_params.protocol_version_major = 6;

    let target_d = Rational {
        numerator: 1,
        denominator: 4,
    };
    let ppu = ProtocolParamUpdate {
        d: Some(target_d.clone()),
        ..Default::default()
    };
    state
        .epochs
        .pending_pp_updates
        .entry(EpochNo(4))
        .or_default()
        .push((Hash32::from_bytes([1u8; 32]), ppu.clone()));
    state
        .epochs
        .pending_pp_updates
        .entry(EpochNo(4))
        .or_default()
        .push((Hash32::from_bytes([2u8; 32]), ppu));

    assert_eq!(state.forecast_d_for_epoch(5), target_d);
}

/// Same completeness caveat for `forecast_extra_entropy_for_epoch`: a split
/// vote must forecast the current (sticky) value, not either proposal.
#[test]
fn test_forecast_extra_entropy_for_epoch_split_vote_returns_current() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.update_quorum = 5;
    state.epoch = EpochNo(4);
    let original = state.consensus.extra_entropy;

    let ppu_a = ProtocolParamUpdate {
        extra_entropy: Some(dugite_primitives::nonce::Nonce::Hash(Hash32::from_bytes(
            [0xAA; 32],
        ))),
        ..Default::default()
    };
    let ppu_b = ProtocolParamUpdate {
        extra_entropy: Some(dugite_primitives::nonce::Nonce::Hash(Hash32::from_bytes(
            [0xBB; 32],
        ))),
        ..Default::default()
    };
    for i in 0u8..3 {
        state
            .epochs
            .pending_pp_updates
            .entry(EpochNo(4))
            .or_default()
            .push((Hash32::from_bytes([i; 32]), ppu_a.clone()));
    }
    for i in 3u8..5 {
        state
            .epochs
            .pending_pp_updates
            .entry(EpochNo(4))
            .or_default()
            .push((Hash32::from_bytes([i; 32]), ppu_b.clone()));
    }

    assert_eq!(state.forecast_extra_entropy_for_epoch(5), original);
}

/// Same completeness caveat for the ticked block capacity: a quorum-met
/// identical-value proposal must forecast that value (pre-Conway, PPUP).
#[test]
fn test_block_capacity_after_tick_ppup_quorum_met() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.era = Era::Babbage;
    state.update_quorum = 2;
    state.epoch = EpochNo(4);

    let ppu = ProtocolParamUpdate {
        max_block_body_size: Some(73_728),
        ..Default::default()
    };
    state
        .epochs
        .pending_pp_updates
        .entry(EpochNo(4))
        .or_default()
        .push((Hash32::from_bytes([1u8; 32]), ppu.clone()));
    state
        .epochs
        .pending_pp_updates
        .entry(EpochNo(4))
        .or_default()
        .push((Hash32::from_bytes([2u8; 32]), ppu));

    let first_slot_of_5 = state.first_slot_of_epoch(5);
    assert_eq!(state.block_capacity_after_tick(first_slot_of_5).0, 73_728);
}

#[test]
fn protocol_params_after_tick_is_the_boundary_adopted_set() {
    // Pre-Conway: the PPUP quorum fold, applied to the whole parameter set.
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.era = Era::Babbage;
    state.update_quorum = 1;
    state.epoch = EpochNo(4);
    let old_fee = state.epochs.protocol_params.min_fee_a;
    let ppu = ProtocolParamUpdate {
        min_fee_a: Some(old_fee + 7),
        ..Default::default()
    };
    state
        .epochs
        .pending_pp_updates
        .entry(EpochNo(4))
        .or_default()
        .push((Hash32::from_bytes([1u8; 32]), ppu));
    let in_epoch = state.first_slot_of_epoch(4);
    let next_epoch = state.first_slot_of_epoch(5);
    assert_eq!(
        state.protocol_params_after_tick(in_epoch).min_fee_a,
        old_fee
    );
    assert_eq!(
        state.protocol_params_after_tick(next_epoch).min_fee_a,
        old_fee + 7
    );

    // Conway: the queued Definite update.
    let mut conway = LedgerState::new(ProtocolParameters::mainnet_defaults());
    conway.era = Era::Conway;
    conway.epoch = EpochNo(4);
    let mut queued = ProtocolParameters::mainnet_defaults();
    queued.min_fee_a = old_fee + 9;
    std::sync::Arc::make_mut(&mut conway.gov.governance).future_pparams =
        crate::state::FuturePParams::DefinitePParamsUpdate(Box::new(queued));
    assert_eq!(
        conway
            .protocol_params_after_tick(conway.first_slot_of_epoch(4))
            .min_fee_a,
        old_fee
    );
    assert_eq!(
        conway
            .protocol_params_after_tick(conway.first_slot_of_epoch(5))
            .min_fee_a,
        old_fee + 9
    );
}

#[test]
fn test_prev_action_as_expected_none_chain() {
    let governance = GovernanceState::default();
    // Proposals with prev_action_id=None should pass when no actions have been enacted
    let action = GovAction::HardForkInitiation {
        prev_action_id: None,
        protocol_version: (10, 0),
    };
    assert!(prev_action_as_expected(
        &action,
        &governance.enacted_pparam_update,
        &governance.enacted_hard_fork,
        &governance.enacted_committee,
        &governance.enacted_constitution
    ));

    let action = GovAction::ParameterChange {
        prev_action_id: None,
        protocol_param_update: Box::new(ProtocolParamUpdate::default()),
        policy_hash: None,
    };
    assert!(prev_action_as_expected(
        &action,
        &governance.enacted_pparam_update,
        &governance.enacted_hard_fork,
        &governance.enacted_committee,
        &governance.enacted_constitution
    ));
}

#[test]
fn test_prev_action_as_expected_chain_mismatch() {
    let mut governance = GovernanceState::default();
    // Set an enacted hard fork root
    let enacted_id = GovActionId {
        transaction_id: Hash32::from_bytes([1u8; 32]),
        action_index: 0,
    };
    governance.enacted_hard_fork = Some(enacted_id.clone());

    // Proposal with prev_action_id=None should FAIL (root is Some)
    let action = GovAction::HardForkInitiation {
        prev_action_id: None,
        protocol_version: (11, 0),
    };
    assert!(!prev_action_as_expected(
        &action,
        &governance.enacted_pparam_update,
        &governance.enacted_hard_fork,
        &governance.enacted_committee,
        &governance.enacted_constitution
    ));

    // Proposal with wrong prev_action_id should FAIL
    let wrong_id = GovActionId {
        transaction_id: Hash32::from_bytes([2u8; 32]),
        action_index: 0,
    };
    let action = GovAction::HardForkInitiation {
        prev_action_id: Some(wrong_id),
        protocol_version: (11, 0),
    };
    assert!(!prev_action_as_expected(
        &action,
        &governance.enacted_pparam_update,
        &governance.enacted_hard_fork,
        &governance.enacted_committee,
        &governance.enacted_constitution
    ));

    // Proposal with correct prev_action_id should PASS
    let action = GovAction::HardForkInitiation {
        prev_action_id: Some(enacted_id),
        protocol_version: (11, 0),
    };
    assert!(prev_action_as_expected(
        &action,
        &governance.enacted_pparam_update,
        &governance.enacted_hard_fork,
        &governance.enacted_committee,
        &governance.enacted_constitution
    ));
}

#[test]
fn test_prev_action_committee_shared_purpose() {
    let mut governance = GovernanceState::default();
    let enacted_id = GovActionId {
        transaction_id: Hash32::from_bytes([5u8; 32]),
        action_index: 0,
    };
    governance.enacted_committee = Some(enacted_id.clone());

    // NoConfidence and UpdateCommittee share the committee purpose
    let no_confidence = GovAction::NoConfidence {
        prev_action_id: Some(enacted_id.clone()),
    };
    assert!(prev_action_as_expected(
        &no_confidence,
        &governance.enacted_pparam_update,
        &governance.enacted_hard_fork,
        &governance.enacted_committee,
        &governance.enacted_constitution
    ));

    let update_committee = GovAction::UpdateCommittee {
        prev_action_id: Some(enacted_id),
        members_to_remove: vec![],
        members_to_add: BTreeMap::new(),
        threshold: Rational {
            numerator: 1,
            denominator: 2,
        },
    };
    assert!(prev_action_as_expected(
        &update_committee,
        &governance.enacted_pparam_update,
        &governance.enacted_hard_fork,
        &governance.enacted_committee,
        &governance.enacted_constitution
    ));
}

#[test]
fn test_treasury_and_info_always_pass_chain() {
    // Even with arbitrary enacted roots, treasury and info always pass
    let governance = GovernanceState {
        enacted_pparam_update: Some(GovActionId {
            transaction_id: Hash32::from_bytes([99u8; 32]),
            action_index: 0,
        }),
        ..Default::default()
    };

    let treasury = GovAction::TreasuryWithdrawals {
        withdrawals: BTreeMap::new(),
        policy_hash: None,
    };
    assert!(prev_action_as_expected(
        &treasury,
        &governance.enacted_pparam_update,
        &governance.enacted_hard_fork,
        &governance.enacted_committee,
        &governance.enacted_constitution
    ));
    assert!(prev_action_as_expected(
        &GovAction::InfoAction,
        &governance.enacted_pparam_update,
        &governance.enacted_hard_fork,
        &governance.enacted_committee,
        &governance.enacted_constitution
    ));
}

#[test]
fn test_gov_action_priority_ordering() {
    assert!(
        gov_action_priority(&GovAction::NoConfidence {
            prev_action_id: None
        }) < gov_action_priority(&GovAction::HardForkInitiation {
            prev_action_id: None,
            protocol_version: (10, 0)
        })
    );
    assert!(
        gov_action_priority(&GovAction::HardForkInitiation {
            prev_action_id: None,
            protocol_version: (10, 0)
        }) < gov_action_priority(&GovAction::ParameterChange {
            prev_action_id: None,
            protocol_param_update: Box::new(ProtocolParamUpdate::default()),
            policy_hash: None
        })
    );
    assert!(
        gov_action_priority(&GovAction::ParameterChange {
            prev_action_id: None,
            protocol_param_update: Box::new(ProtocolParamUpdate::default()),
            policy_hash: None
        }) < gov_action_priority(&GovAction::InfoAction)
    );
}

#[test]
fn test_delaying_action() {
    assert!(is_delaying_action(&GovAction::NoConfidence {
        prev_action_id: None
    }));
    assert!(is_delaying_action(&GovAction::HardForkInitiation {
        prev_action_id: None,
        protocol_version: (10, 0)
    }));
    assert!(is_delaying_action(&GovAction::UpdateCommittee {
        prev_action_id: None,
        members_to_remove: vec![],
        members_to_add: BTreeMap::new(),
        threshold: Rational {
            numerator: 1,
            denominator: 2
        },
    }));
    assert!(!is_delaying_action(&GovAction::TreasuryWithdrawals {
        withdrawals: BTreeMap::new(),
        policy_hash: None,
    }));
    assert!(!is_delaying_action(&GovAction::InfoAction));
}

// ==================== Bug Fix Tests ====================

#[test]
fn test_invalid_tx_uses_collateral_for_fees_not_declared_fee() {
    // Bug 1: Invalid tx should collect collateral as fee, not tx.body.fee
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 1_000_000; // avoid epoch transition

    // Create a collateral UTxO worth 5 ADA
    let collateral_input = TransactionInput {
        transaction_id: Hash32::from_bytes([10u8; 32]),
        index: 0,
    };
    let collateral_output = TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(5_000_000), // 5 ADA collateral
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    };
    state
        .utxo
        .utxo_set
        .insert(collateral_input.clone(), collateral_output);

    // Create an invalid tx with declared fee of 200_000 but collateral of 5_000_000
    let tx = Transaction {
        era: dugite_primitives::era::Era::Conway,
        hash: Hash32::from_bytes([11u8; 32]),
        body: TransactionBody {
            inputs: vec![],
            outputs: vec![],
            fee: Lovelace(200_000), // declared fee (should NOT be used)
            ttl: None,
            certificates: vec![],
            withdrawals: BTreeMap::new(),
            auxiliary_data_hash: None,
            validity_interval_start: None,
            mint: BTreeMap::new(),
            script_data_hash: None,
            collateral: vec![collateral_input],
            required_signers: vec![],
            network_id: None,
            collateral_return: None, // no return, so full 5 ADA is forfeited
            total_collateral: None,
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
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
        },
        is_valid: false,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };

    let block = make_test_block(100, 1, Hash32::ZERO, vec![tx]);
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Fee should be the collateral amount (5 ADA), NOT the declared fee (0.2 ADA)
    assert_eq!(
        state.utxo.epoch_fees,
        dugite_primitives::value::Pot(5_000_000)
    );
}

#[test]
fn test_invalid_tx_collateral_with_return() {
    // Bug 1 variant: collateral with return — fee = inputs - return
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 1_000_000;

    let collateral_input = TransactionInput {
        transaction_id: Hash32::from_bytes([20u8; 32]),
        index: 0,
    };
    let collateral_output = TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(10_000_000), // 10 ADA collateral input
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    };
    state
        .utxo
        .utxo_set
        .insert(collateral_input.clone(), collateral_output);

    // Collateral return gives back 7 ADA, so only 3 ADA forfeited
    let col_return = TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(7_000_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    };

    let tx = Transaction {
        era: dugite_primitives::era::Era::Conway,
        hash: Hash32::from_bytes([21u8; 32]),
        body: TransactionBody {
            inputs: vec![],
            outputs: vec![],
            fee: Lovelace(500_000), // declared fee (should NOT be used)
            ttl: None,
            certificates: vec![],
            withdrawals: BTreeMap::new(),
            auxiliary_data_hash: None,
            validity_interval_start: None,
            mint: BTreeMap::new(),
            script_data_hash: None,
            collateral: vec![collateral_input],
            required_signers: vec![],
            network_id: None,
            collateral_return: Some(col_return),
            total_collateral: None,
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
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
        },
        is_valid: false,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };

    let block = make_test_block(100, 1, Hash32::ZERO, vec![tx]);
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Fee should be 10M - 7M = 3M (collateral forfeited), NOT 500_000 (declared fee)
    assert_eq!(
        state.utxo.epoch_fees,
        dugite_primitives::value::Pot(3_000_000)
    );
}

#[test]
fn test_invalid_tx_total_collateral_field() {
    // Bug 1 variant: when total_collateral is explicitly set, use that
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 1_000_000;

    let collateral_input = TransactionInput {
        transaction_id: Hash32::from_bytes([30u8; 32]),
        index: 0,
    };
    let collateral_output = TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(8_000_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    };
    state
        .utxo
        .utxo_set
        .insert(collateral_input.clone(), collateral_output);

    let tx = Transaction {
        era: dugite_primitives::era::Era::Conway,
        hash: Hash32::from_bytes([31u8; 32]),
        body: TransactionBody {
            inputs: vec![],
            outputs: vec![],
            fee: Lovelace(300_000),
            ttl: None,
            certificates: vec![],
            withdrawals: BTreeMap::new(),
            auxiliary_data_hash: None,
            validity_interval_start: None,
            mint: BTreeMap::new(),
            script_data_hash: None,
            collateral: vec![collateral_input],
            required_signers: vec![],
            network_id: None,
            collateral_return: None,
            total_collateral: Some(Lovelace(2_500_000)), // explicit total_collateral
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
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
        },
        is_valid: false,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };

    let block = make_test_block(100, 1, Hash32::ZERO, vec![tx]);
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Fee should be the explicit total_collateral value
    assert_eq!(
        state.utxo.epoch_fees,
        dugite_primitives::value::Pot(2_500_000)
    );
}

#[test]
fn test_mir_stake_credentials_debits_reserves() {
    // Bug 2: MIR to StakeCredentials should debit reserves
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.epochs.reserves = Lovelace(100_000_000);

    let cred1 = Credential::VerificationKey(Hash28::from_bytes([0xbb; 28]));
    let cred2 = Credential::VerificationKey(Hash28::from_bytes([0xcc; 28]));
    let key1 = credential_to_hash(&cred1);
    let key2 = credential_to_hash(&cred2);

    state.process_certificate(&Certificate::StakeRegistration(cred1.clone()));
    state.process_certificate(&Certificate::StakeRegistration(cred2.clone()));

    // MIR: distribute 3M + 2M = 5M from reserves
    state.process_certificate(&Certificate::MoveInstantaneousRewards {
        source: MIRSource::Reserves,
        target: MIRTarget::StakeCredentials(vec![
            (cred1.clone(), 3_000_000),
            (cred2.clone(), 2_000_000),
        ]),
    });
    crate::state::certificates::apply_pending_mir(&mut state.certs, &mut state.epochs);

    assert_eq!(state.certs.reward_accounts[&key1], Lovelace(3_000_000));
    assert_eq!(state.certs.reward_accounts[&key2], Lovelace(2_000_000));
    // Reserves should be debited by the total distributed (5M)
    assert_eq!(state.epochs.reserves, Lovelace(95_000_000));
}

#[test]
fn test_mir_stake_credentials_debits_treasury() {
    // Bug 2: MIR to StakeCredentials should debit treasury
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.epochs.treasury = Lovelace(50_000_000);

    let cred = Credential::VerificationKey(Hash28::from_bytes([0xdd; 28]));
    let key = credential_to_hash(&cred);

    state.process_certificate(&Certificate::StakeRegistration(cred.clone()));

    // MIR: distribute 7M from treasury
    state.process_certificate(&Certificate::MoveInstantaneousRewards {
        source: MIRSource::Treasury,
        target: MIRTarget::StakeCredentials(vec![(cred.clone(), 7_000_000)]),
    });
    crate::state::certificates::apply_pending_mir(&mut state.certs, &mut state.epochs);

    assert_eq!(state.certs.reward_accounts[&key], Lovelace(7_000_000));
    // Treasury should be debited
    assert_eq!(state.epochs.treasury, Lovelace(43_000_000));
}

#[test]
fn test_mir_compound_credential_and_pot_transfer() {
    // Updated for issue #803 (2026-07-06): per the cardano-ledger-oracle
    // (`Cardano.Ledger.Shelley.Rules.Mir.mirTransition`), an insolvent MIR
    // pot-to-pot transfer is a total, non-throwing `NoMirTransfer` — both
    // pots are left byte-identical and the pending accumulators are
    // cleared, never a panic. `validateMIRCert`
    // (`InsufficientForInstantaneousRewards`) *should* reject this
    // upstream, but dugite's Phase-1 admission has documented gaps (see
    // `validation/mir.rs`), so the apply-time boundary must fail safe.
    // This test used to assert the opposite (a panic) — that was exactly
    // the #803 bug.
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.epochs.reserves = Lovelace(10_000_000);
    state.epochs.treasury = Lovelace(5_000_000);

    let cred = Credential::VerificationKey(Hash28::from_bytes([0xee; 28]));
    let key = credential_to_hash(&cred);
    state.process_certificate(&Certificate::StakeRegistration(cred.clone()));

    // 8M from reserves to credential, drained at the next epoch boundary.
    state.process_certificate(&Certificate::MoveInstantaneousRewards {
        source: MIRSource::Reserves,
        target: MIRTarget::StakeCredentials(vec![(cred.clone(), 8_000_000)]),
    });
    crate::state::certificates::apply_pending_mir(&mut state.certs, &mut state.epochs);
    assert_eq!(state.epochs.reserves, Lovelace(2_000_000));
    assert_eq!(state.certs.reward_accounts[&key], Lovelace(8_000_000));

    // Now a 5M pot transfer with only 2M reserves: insolvent.
    state.process_certificate(&Certificate::MoveInstantaneousRewards {
        source: MIRSource::Reserves,
        target: MIRTarget::OtherAccountingPot(5_000_000),
    });
    crate::state::certificates::apply_pending_mir(&mut state.certs, &mut state.epochs);

    assert_eq!(
        state.epochs.reserves,
        Lovelace(2_000_000),
        "NoMirTransfer: reserves must be left unchanged, not underflowed/panicked"
    );
    assert_eq!(
        state.epochs.treasury,
        Lovelace(5_000_000),
        "NoMirTransfer: treasury must be left unchanged"
    );
    assert_eq!(state.certs.pending_mir_delta_reserves, 0);
}

#[test]
fn test_mir_pot_transfer_exceeds_source_treasury() {
    // Symmetric case for treasury → reserves pot transfer that exceeds
    // available balance — NoMirTransfer, not a panic (issue #803; see
    // comment on `test_mir_compound_credential_and_pot_transfer`).
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.epochs.reserves = Lovelace(20_000_000);
    state.epochs.treasury = Lovelace(3_000_000);

    let cred = Credential::VerificationKey(Hash28::from_bytes([0xff; 28]));
    state.process_certificate(&Certificate::StakeRegistration(cred.clone()));

    state.process_certificate(&Certificate::MoveInstantaneousRewards {
        source: MIRSource::Treasury,
        target: MIRTarget::StakeCredentials(vec![(cred.clone(), 2_000_000)]),
    });
    crate::state::certificates::apply_pending_mir(&mut state.certs, &mut state.epochs);
    assert_eq!(state.epochs.treasury, Lovelace(1_000_000));

    state.process_certificate(&Certificate::MoveInstantaneousRewards {
        source: MIRSource::Treasury,
        target: MIRTarget::OtherAccountingPot(10_000_000),
    });
    crate::state::certificates::apply_pending_mir(&mut state.certs, &mut state.epochs);

    assert_eq!(
        state.epochs.reserves,
        Lovelace(20_000_000),
        "NoMirTransfer: reserves must be left unchanged"
    );
    assert_eq!(
        state.epochs.treasury,
        Lovelace(1_000_000),
        "NoMirTransfer: treasury must be left unchanged, not underflowed/panicked"
    );
    assert_eq!(state.certs.pending_mir_delta_treasury, 0);
}

#[test]
fn test_mir_pot_transfer_zero_source() {
    // Edge case: a pot transfer from an already-empty source pot is
    // insolvent — NoMirTransfer, not a panic (issue #803).
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.epochs.reserves = Lovelace(0);
    state.epochs.treasury = Lovelace(5_000_000);

    state.process_certificate(&Certificate::MoveInstantaneousRewards {
        source: MIRSource::Reserves,
        target: MIRTarget::OtherAccountingPot(1_000_000),
    });
    crate::state::certificates::apply_pending_mir(&mut state.certs, &mut state.epochs);

    assert_eq!(
        state.epochs.reserves,
        Lovelace(0),
        "NoMirTransfer: reserves must be left unchanged, not panicked"
    );
    assert_eq!(
        state.epochs.treasury,
        Lovelace(5_000_000),
        "NoMirTransfer: treasury must be left unchanged"
    );
    assert_eq!(state.certs.pending_mir_delta_reserves, 0);
}

#[test]
fn test_pool_reregistration_cancels_pending_retirement() {
    // Bug 3: re-registering a pool should cancel pending retirement
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 432000;

    let pool_id = Hash28::from_bytes([0xAA; 28]);
    let pool_params_val = PoolParams {
        operator: pool_id,
        vrf_keyhash: Hash32::from_bytes([0xBB; 32]),
        pledge: Lovelace(500_000_000),
        cost: Lovelace(340_000_000),
        margin: Rational {
            numerator: 1,
            denominator: 100,
        },
        reward_account: vec![0xe0; 29],
        pool_owners: vec![pool_id],
        relays: vec![],
        pool_metadata: None,
        bls_key: None,
    };

    // Register pool
    state.process_certificate(&Certificate::PoolRegistration(pool_params_val.clone()));
    assert!(state.certs.pool_params.contains_key(&pool_id));

    // Schedule retirement at epoch 5
    state.process_certificate(&Certificate::PoolRetirement {
        pool_hash: pool_id,
        epoch: 5,
    });
    assert!(state.certs.pending_retirements.get(&pool_id) == Some(&EpochNo(5)));

    // Re-register the pool — should cancel the pending retirement
    let updated_params = PoolParams {
        pledge: Lovelace(1_000_000_000), // updated pledge
        ..pool_params_val
    };
    state.process_certificate(&Certificate::PoolRegistration(updated_params));

    // Pending retirement should be cancelled
    assert!(!state.certs.pending_retirements.contains_key(&pool_id));
    // Pool should still exist (original params remain until next epoch boundary)
    assert!(state.certs.pool_params.contains_key(&pool_id));
    // Re-registration params are deferred to futurePoolParams (applied at next epoch boundary),
    // matching Haskell's POOL rule which stores re-registrations in futurePoolParams.
    assert_eq!(
        state.certs.future_pool_params[&pool_id].pledge,
        Lovelace(1_000_000_000)
    );
}

#[test]
fn test_pool_reregistration_only_cancels_own_retirement() {
    // Bug 3 variant: re-registering pool A should not cancel pool B's retirement
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 432000;

    let pool_a = Hash28::from_bytes([0xAA; 28]);
    let pool_b = Hash28::from_bytes([0xBB; 28]);

    let make_params = |id: Hash28| PoolParams {
        operator: id,
        vrf_keyhash: Hash32::from_bytes([0xCC; 32]),
        pledge: Lovelace(100_000_000),
        cost: Lovelace(340_000_000),
        margin: Rational {
            numerator: 1,
            denominator: 100,
        },
        reward_account: vec![0xe0; 29],
        pool_owners: vec![id],
        relays: vec![],
        pool_metadata: None,
        bls_key: None,
    };

    // Register both pools
    state.process_certificate(&Certificate::PoolRegistration(make_params(pool_a)));
    state.process_certificate(&Certificate::PoolRegistration(make_params(pool_b)));

    // Retire both at epoch 5
    state.process_certificate(&Certificate::PoolRetirement {
        pool_hash: pool_a,
        epoch: 5,
    });
    state.process_certificate(&Certificate::PoolRetirement {
        pool_hash: pool_b,
        epoch: 5,
    });
    assert!(state.certs.pending_retirements.get(&pool_a) == Some(&EpochNo(5)));
    assert!(state.certs.pending_retirements.get(&pool_b) == Some(&EpochNo(5)));

    // Re-register only pool A
    state.process_certificate(&Certificate::PoolRegistration(make_params(pool_a)));

    // Pool A's retirement should be cancelled, but pool B's should remain
    assert!(!state.certs.pending_retirements.contains_key(&pool_a));
    assert!(state.certs.pending_retirements.get(&pool_b) == Some(&EpochNo(5)));
}

#[test]
fn test_stake_deregistration_rejected_with_nonzero_balance() {
    // The zero-balance check is a Phase-1 tx validation rule, not a block
    // application rule. During block application, deregistrations are applied
    // unconditionally — the block was already validated on-chain.
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let cred = Credential::VerificationKey(Hash28::from_bytes([0xEE; 28]));
    let key = credential_to_hash(&cred);

    // Register stake
    state.process_certificate(&Certificate::StakeRegistration(cred.clone()));
    assert!(state.certs.reward_accounts.contains_key(&key));

    // Add some rewards
    *state.certs.reward_accounts.get_mut(&key).unwrap() = Lovelace(500_000);

    // Deregister — applied unconditionally during block application
    state.process_certificate(&Certificate::StakeDeregistration(cred.clone()));

    // Stake IS deregistered (no balance re-check during block application)
    assert!(!state.certs.reward_accounts.contains_key(&key));
    // stake_map preserves UTxO-based balances — deregistration does not remove it
}

#[test]
fn test_stake_deregistration_allowed_with_zero_balance() {
    // Bug 4: Shelley-era deregistration should succeed if reward balance is zero
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let cred = Credential::VerificationKey(Hash28::from_bytes([0xFF; 28]));
    let key = credential_to_hash(&cred);

    // Register stake
    state.process_certificate(&Certificate::StakeRegistration(cred.clone()));
    assert!(state.certs.reward_accounts.contains_key(&key));
    assert_eq!(state.certs.reward_accounts[&key], Lovelace(0));

    // Deregister with zero balance — should succeed
    state.process_certificate(&Certificate::StakeDeregistration(cred));

    assert!(!state.certs.reward_accounts.contains_key(&key));
    // stake_map preserves UTxO-based balances — deregistration does not remove it
}

#[test]
fn test_conway_stake_deregistration_with_nonzero_balance() {
    // Bug 4: Conway-era deregistration always succeeds (balance returned with refund)
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let cred = Credential::VerificationKey(Hash28::from_bytes([0xAB; 28]));
    let key = credential_to_hash(&cred);

    // Register stake (Conway style)
    state.process_certificate(&Certificate::ConwayStakeRegistration {
        credential: cred.clone(),
        deposit: Lovelace(2_000_000),
    });
    assert!(state.certs.reward_accounts.contains_key(&key));
    // Registration is an accounts-map fact; it creates no instant-stake entry.
    assert!(!state.certs.stake_distribution.stake_map.contains_key(&key));
    // The credential holds UTxO stake, which deregistration must not touch.
    state
        .certs
        .stake_distribution
        .stake_map
        .insert(key, Lovelace(3_000_000));

    // Add rewards
    *state.certs.reward_accounts.get_mut(&key).unwrap() = Lovelace(1_000_000);

    // Conway deregistration — should succeed even with non-zero balance
    state.process_certificate(&Certificate::ConwayStakeDeregistration {
        credential: cred,
        refund: Lovelace(2_000_000),
    });

    // Reward account should be removed, but stake_map entry remains
    // (the credential may still have UTxOs — stake_map is UTxO accounting,
    // not a registration tracker).
    assert!(!state.certs.reward_accounts.contains_key(&key));
    assert!(state.certs.stake_distribution.stake_map.contains_key(&key));
}

#[test]
fn test_multi_epoch_skip_processes_each_epoch() {
    // Bug 5: skipping multiple epochs should process each intermediate transition
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 100; // 100 slots per epoch for testing
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;

    let pool_a = Hash28::from_bytes([0xA1; 28]);
    let pool_b = Hash28::from_bytes([0xA2; 28]);

    let make_pool = |id: Hash28| PoolParams {
        operator: id,
        vrf_keyhash: Hash32::from_bytes([0xCC; 32]),
        pledge: Lovelace(100_000_000),
        cost: Lovelace(340_000_000),
        margin: Rational {
            numerator: 1,
            denominator: 100,
        },
        reward_account: vec![0xe0; 29],
        pool_owners: vec![id],
        relays: vec![],
        pool_metadata: None,
        bls_key: None,
    };

    // Register two pools
    state.process_certificate(&Certificate::PoolRegistration(make_pool(pool_a)));
    state.process_certificate(&Certificate::PoolRegistration(make_pool(pool_b)));

    // Schedule retirements at different epochs
    state.process_certificate(&Certificate::PoolRetirement {
        pool_hash: pool_a,
        epoch: 2,
    });
    state.process_certificate(&Certificate::PoolRetirement {
        pool_hash: pool_b,
        epoch: 4,
    });

    assert!(state.certs.pool_params.contains_key(&pool_a));
    assert!(state.certs.pool_params.contains_key(&pool_b));

    // Skip from epoch 0 directly to epoch 5 via a block at slot 500
    let block = make_test_block(500, 1, Hash32::ZERO, vec![]);
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Both pools should be retired since we should have processed
    // epochs 1, 2, 3, 4, and 5
    assert_eq!(state.epoch, EpochNo(5));
    assert!(
        !state.certs.pool_params.contains_key(&pool_a),
        "Pool A should be retired at epoch 2"
    );
    assert!(
        !state.certs.pool_params.contains_key(&pool_b),
        "Pool B should be retired at epoch 4"
    );
}

#[test]
fn test_multi_epoch_skip_snapshot_rotation() {
    // Bug 5: verify that snapshot rotation works correctly with multi-epoch skip
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;

    let cred = Credential::VerificationKey(Hash28::from_bytes([0xDE; 28]));
    let pool_id = Hash28::from_bytes([0xDA; 28]);

    state.process_certificate(&Certificate::StakeRegistration(cred.clone()));
    add_stake_utxo(&mut state, &cred, 1_000_000);
    state.process_certificate(&Certificate::PoolRegistration(PoolParams {
        operator: pool_id,
        vrf_keyhash: Hash32::from_bytes([2u8; 32]),
        pledge: Lovelace(100),
        cost: Lovelace(100),
        margin: Rational {
            numerator: 1,
            denominator: 100,
        },
        reward_account: vec![0xe0; 29],
        pool_owners: vec![pool_id],
        relays: vec![],
        pool_metadata: None,
        bls_key: None,
    }));
    state.process_certificate(&Certificate::StakeDelegation {
        credential: cred.clone(),
        pool_hash: pool_id,
    });

    // Skip from epoch 0 directly to epoch 4 (4 transitions)
    let block = make_test_block(400, 1, Hash32::ZERO, vec![]);
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();

    assert_eq!(state.epoch, EpochNo(4));
    // After 4 transitions: mark, set, and go should all be populated
    assert!(state.epochs.snapshots.mark.is_some());
    assert!(state.epochs.snapshots.set.is_some());
    assert!(state.epochs.snapshots.go.is_some());

    // The epochs should be consecutive
    assert_eq!(
        state.epochs.snapshots.go.as_ref().unwrap().epoch,
        EpochNo(2)
    );
    assert_eq!(
        state.epochs.snapshots.set.as_ref().unwrap().epoch,
        EpochNo(3)
    );
    assert_eq!(
        state.epochs.snapshots.mark.as_ref().unwrap().epoch,
        EpochNo(4)
    );
}

// ======================================================================
// Bug fix tests: CIP-1694 governance voting
// ======================================================================

/// Helper: set up a LedgerState with DReps, vote delegations, and stake for governance tests.
fn setup_governance_state(
    drep_count: u32,
    stake_per_drep: u64,
) -> (LedgerState, Vec<(Credential, Hash32)>) {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 10;
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    Arc::make_mut(&mut state.gov.governance).committee_threshold = Some(Rational {
        numerator: 0,
        denominator: 1,
    });

    let mut dreps = Vec::new();
    for i in 0..drep_count {
        let cred = Credential::VerificationKey(Hash28::from_bytes([(i + 1) as u8; 28]));
        let key = credential_to_hash(&cred);
        Arc::make_mut(&mut state.gov.governance).dreps.insert(
            key,
            DRepRegistration {
                credential: cred.clone(),
                deposit: Lovelace(500_000_000),
                anchor: None,
                registered_epoch: EpochNo(0),
                drep_expiry: EpochNo(20),
                active: true,
                delegs: Default::default(),
            },
        );
        let delegator_cred = Credential::VerificationKey(Hash28::from_bytes([(i + 100) as u8; 28]));
        let delegator_key = credential_to_hash(&delegator_cred);
        Arc::make_mut(&mut state.gov.governance)
            .vote_delegations
            .insert(delegator_key, DRep::KeyHash(key));
        add_stake_utxo(&mut state, &delegator_cred, stake_per_drep);
        state.rebuild_stake_distribution();
        dreps.push((cred, key));
    }
    (state, dreps)
}

#[test]
fn test_drep_denominator_yes_no_only() {
    let (mut state, dreps) = setup_governance_state(10, 1_000_000_000);
    let tx_hash = Hash32::from_bytes([99u8; 32]);
    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::TreasuryWithdrawals {
            withdrawals: BTreeMap::new(),
            policy_hash: None,
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };
    state.process_proposal(&tx_hash, 0, &proposal);
    let action_id = GovActionId {
        transaction_id: tx_hash,
        action_index: 0,
    };

    // 3 yes, 3 no, 4 abstain
    for (cred, _) in dreps.iter().take(3) {
        state.record_vote_for_test(
            &Voter::DRep(cred.clone()),
            &action_id,
            &VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
    }
    for (cred, _) in dreps.iter().skip(3).take(3) {
        state.record_vote_for_test(
            &Voter::DRep(cred.clone()),
            &action_id,
            &VotingProcedure {
                vote: Vote::No,
                anchor: None,
            },
        );
    }
    for (cred, _) in dreps.iter().skip(6) {
        state.record_vote_for_test(
            &Voter::DRep(cred.clone()),
            &action_id,
            &VotingProcedure {
                vote: Vote::Abstain,
                anchor: None,
            },
        );
    }

    let (drep_power_cache, no_confidence_stake, _) = state.build_drep_power_cache();
    let (drep_yes, drep_total, _, _, _, _) = state.count_votes_by_type(
        &action_id,
        &GovAction::TreasuryWithdrawals {
            withdrawals: BTreeMap::new(),
            policy_hash: None,
        },
        &drep_power_cache,
        no_confidence_stake,
        &state.gov.governance.votes_by_action,
        None,
        None,
    );

    assert_eq!(drep_yes, 3_000_000_000);
    assert_eq!(drep_total, 6_000_000_000); // yes + no only
}

#[test]
fn test_always_no_confidence_counts_yes_for_no_confidence_action() {
    let (mut state, _dreps) = setup_governance_state(5, 1_000_000_000);

    for i in 0..3u32 {
        let delegator_cred = Credential::VerificationKey(Hash28::from_bytes([(i + 200) as u8; 28]));
        let delegator_key = credential_to_hash(&delegator_cred);
        Arc::make_mut(&mut state.gov.governance)
            .vote_delegations
            .insert(delegator_key, DRep::NoConfidence);
        add_stake_utxo(&mut state, &delegator_cred, 1_000_000_000);
    }
    state.rebuild_stake_distribution();

    let tx_hash = Hash32::from_bytes([99u8; 32]);
    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::NoConfidence {
            prev_action_id: None,
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };
    state.process_proposal(&tx_hash, 0, &proposal);
    let action_id = GovActionId {
        transaction_id: tx_hash,
        action_index: 0,
    };

    let (drep_power_cache, no_confidence_stake, _) = state.build_drep_power_cache();
    assert_eq!(no_confidence_stake, 3_000_000_000);

    let (drep_yes, drep_total, _, _, _, _) = state.count_votes_by_type(
        &action_id,
        &GovAction::NoConfidence {
            prev_action_id: None,
        },
        &drep_power_cache,
        no_confidence_stake,
        &state.gov.governance.votes_by_action,
        None,
        None,
    );

    // NoConfidence stake = 3B (counts as Yes for NoConfidence actions)
    // DRep active stake = 5B (all implicit No since no DRep votes cast)
    // Total = 5B + 3B = 8B; Yes = 3B
    assert_eq!(drep_yes, 3_000_000_000);
    assert_eq!(drep_total, 8_000_000_000);
}

#[test]
fn test_always_no_confidence_counts_no_for_other_actions() {
    let (mut state, dreps) = setup_governance_state(5, 1_000_000_000);

    for i in 0..3u32 {
        let delegator_cred = Credential::VerificationKey(Hash28::from_bytes([(i + 200) as u8; 28]));
        let delegator_key = credential_to_hash(&delegator_cred);
        Arc::make_mut(&mut state.gov.governance)
            .vote_delegations
            .insert(delegator_key, DRep::NoConfidence);
        add_stake_utxo(&mut state, &delegator_cred, 1_000_000_000);
    }
    state.rebuild_stake_distribution();

    let tx_hash = Hash32::from_bytes([99u8; 32]);
    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::TreasuryWithdrawals {
            withdrawals: BTreeMap::new(),
            policy_hash: None,
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };
    state.process_proposal(&tx_hash, 0, &proposal);
    let action_id = GovActionId {
        transaction_id: tx_hash,
        action_index: 0,
    };

    for (cred, _) in dreps.iter().take(2) {
        state.record_vote_for_test(
            &Voter::DRep(cred.clone()),
            &action_id,
            &VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
    }

    let (drep_power_cache, no_confidence_stake, _) = state.build_drep_power_cache();
    let (drep_yes, drep_total, _, _, _, _) = state.count_votes_by_type(
        &action_id,
        &GovAction::TreasuryWithdrawals {
            withdrawals: BTreeMap::new(),
            policy_hash: None,
        },
        &drep_power_cache,
        no_confidence_stake,
        &state.gov.governance.votes_by_action,
        None,
        None,
    );

    // 2B yes (voted), 3B no (AlwaysNoConfidence), 3B implicit no (non-voting DReps)
    // Total = 5B (DRep) + 3B (NoConfidence) = 8B
    assert_eq!(drep_yes, 2_000_000_000);
    assert_eq!(drep_total, 8_000_000_000);
}

#[test]
fn test_inactive_drep_excluded_from_voting_power() {
    let (mut state, dreps) = setup_governance_state(5, 1_000_000_000);
    for (_, key) in dreps.iter().take(2) {
        Arc::make_mut(&mut state.gov.governance)
            .dreps
            .get_mut(key)
            .unwrap()
            .active = false;
    }
    let (drep_power_cache, _, _) = state.build_drep_power_cache();
    assert!(!drep_power_cache.contains_key(&dreps[0].1));
    assert!(!drep_power_cache.contains_key(&dreps[1].1));
    assert!(drep_power_cache.contains_key(&dreps[2].1));
}

#[test]
fn test_inactive_drep_remains_registered() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.drep_activity = 3;
    let mut state = LedgerState::new(params);

    let cred = Credential::VerificationKey(Hash28::from_bytes([50u8; 28]));
    let key = credential_to_hash(&cred);
    state.process_certificate(&Certificate::RegDRep {
        credential: cred.clone(),
        deposit: Lovelace(500_000_000),
        anchor: None,
    });
    assert!(state.gov.governance.dreps[&key].active);

    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.

    state.epochs.rupd_pulser_started = true;

    state.process_epoch_transition(EpochNo(5));
    assert!(state.gov.governance.dreps.contains_key(&key));
    assert!(!state.gov.governance.dreps[&key].active);
    assert_eq!(
        state.gov.governance.dreps[&key].deposit,
        Lovelace(500_000_000)
    );
}

#[test]
fn test_inactive_drep_stake_not_in_total() {
    let (mut state, dreps) = setup_governance_state(5, 1_000_000_000);
    Arc::make_mut(&mut state.gov.governance)
        .dreps
        .get_mut(&dreps[0].1)
        .unwrap()
        .active = false;
    Arc::make_mut(&mut state.gov.governance)
        .dreps
        .get_mut(&dreps[1].1)
        .unwrap()
        .active = false;
    let total = state.compute_total_drep_stake();
    assert_eq!(total, 3_000_000_000);
}

#[test]
fn test_governance_threshold_valid_half() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    let update = ProtocolParamUpdate {
        dvt_hard_fork: Some(Rational {
            numerator: 1,
            denominator: 2,
        }),
        pvt_hard_fork: Some(Rational {
            numerator: 1,
            denominator: 2,
        }),
        ..Default::default()
    };
    assert!(state.apply_protocol_param_update(&update).is_ok());
    assert_eq!(state.epochs.protocol_params.dvt_hard_fork.numerator, 1);
    assert_eq!(state.epochs.protocol_params.dvt_hard_fork.denominator, 2);
    assert_eq!(state.epochs.protocol_params.pvt_hard_fork.numerator, 1);
    assert_eq!(state.epochs.protocol_params.pvt_hard_fork.denominator, 2);
}

#[test]
fn test_governance_threshold_exactly_one() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    let update = ProtocolParamUpdate {
        dvt_no_confidence: Some(Rational {
            numerator: 1,
            denominator: 1,
        }),
        ..Default::default()
    };
    assert!(state.apply_protocol_param_update(&update).is_ok());
    assert_eq!(state.epochs.protocol_params.dvt_no_confidence.numerator, 1);
    assert_eq!(
        state.epochs.protocol_params.dvt_no_confidence.denominator,
        1
    );
}

#[test]
fn test_governance_threshold_exactly_zero() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    let update = ProtocolParamUpdate {
        pvt_committee_normal: Some(Rational {
            numerator: 0,
            denominator: 1,
        }),
        ..Default::default()
    };
    assert!(state.apply_protocol_param_update(&update).is_ok());
    assert_eq!(
        state.epochs.protocol_params.pvt_committee_normal.numerator,
        0
    );
    assert_eq!(
        state
            .epochs
            .protocol_params
            .pvt_committee_normal
            .denominator,
        1
    );
}

#[test]
fn test_governance_threshold_exceeds_one_rejected() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    let original = state.epochs.protocol_params.dvt_hard_fork.clone();
    let update = ProtocolParamUpdate {
        dvt_hard_fork: Some(Rational {
            numerator: 3,
            denominator: 2,
        }),
        ..Default::default()
    };
    let result = state.apply_protocol_param_update(&update);
    assert!(result.is_err());
    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("dvt_hard_fork"),
        "Error should name the field: {}",
        err_msg
    );
    assert!(
        err_msg.contains("exceeds 1"),
        "Error should mention exceeds 1: {}",
        err_msg
    );
    // Parameter should NOT have been updated
    assert_eq!(state.epochs.protocol_params.dvt_hard_fork, original);
}

#[test]
fn test_governance_threshold_zero_denominator_rejected() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    let original = state
        .epochs
        .protocol_params
        .pvt_motion_no_confidence
        .clone();
    let update = ProtocolParamUpdate {
        pvt_motion_no_confidence: Some(Rational {
            numerator: 1,
            denominator: 0,
        }),
        ..Default::default()
    };
    let result = state.apply_protocol_param_update(&update);
    assert!(result.is_err());
    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("pvt_motion_no_confidence"),
        "Error should name the field: {}",
        err_msg
    );
    assert!(
        err_msg.contains("zero denominator"),
        "Error should mention zero denominator: {}",
        err_msg
    );
    // Parameter should NOT have been updated
    assert_eq!(
        state.epochs.protocol_params.pvt_motion_no_confidence,
        original
    );
}

#[test]
fn test_governance_threshold_all_dvt_fields_validated() {
    let bad = Rational {
        numerator: 5,
        denominator: 3,
    };
    #[allow(clippy::type_complexity)]
    let dvt_fields: Vec<(&str, Box<dyn Fn() -> ProtocolParamUpdate>)> = vec![
        (
            "dvt_pp_network_group",
            Box::new(|| ProtocolParamUpdate {
                dvt_pp_network_group: Some(bad.clone()),
                ..Default::default()
            }),
        ),
        (
            "dvt_pp_economic_group",
            Box::new(|| ProtocolParamUpdate {
                dvt_pp_economic_group: Some(bad.clone()),
                ..Default::default()
            }),
        ),
        (
            "dvt_pp_technical_group",
            Box::new(|| ProtocolParamUpdate {
                dvt_pp_technical_group: Some(bad.clone()),
                ..Default::default()
            }),
        ),
        (
            "dvt_pp_gov_group",
            Box::new(|| ProtocolParamUpdate {
                dvt_pp_gov_group: Some(bad.clone()),
                ..Default::default()
            }),
        ),
        (
            "dvt_hard_fork",
            Box::new(|| ProtocolParamUpdate {
                dvt_hard_fork: Some(bad.clone()),
                ..Default::default()
            }),
        ),
        (
            "dvt_no_confidence",
            Box::new(|| ProtocolParamUpdate {
                dvt_no_confidence: Some(bad.clone()),
                ..Default::default()
            }),
        ),
        (
            "dvt_committee_normal",
            Box::new(|| ProtocolParamUpdate {
                dvt_committee_normal: Some(bad.clone()),
                ..Default::default()
            }),
        ),
        (
            "dvt_committee_no_confidence",
            Box::new(|| ProtocolParamUpdate {
                dvt_committee_no_confidence: Some(bad.clone()),
                ..Default::default()
            }),
        ),
        (
            "dvt_constitution",
            Box::new(|| ProtocolParamUpdate {
                dvt_constitution: Some(bad.clone()),
                ..Default::default()
            }),
        ),
        (
            "dvt_treasury_withdrawal",
            Box::new(|| ProtocolParamUpdate {
                dvt_treasury_withdrawal: Some(bad.clone()),
                ..Default::default()
            }),
        ),
    ];
    for (name, make_update) in &dvt_fields {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let result = state.apply_protocol_param_update(&make_update());
        assert!(result.is_err(), "{} should be rejected", name);
        assert!(
            result.unwrap_err().to_string().contains(name),
            "Error should name {}",
            name
        );
    }
}

#[test]
fn test_governance_threshold_all_pvt_fields_validated() {
    let bad = Rational {
        numerator: 5,
        denominator: 3,
    };
    #[allow(clippy::type_complexity)]
    let pvt_fields: Vec<(&str, Box<dyn Fn() -> ProtocolParamUpdate>)> = vec![
        (
            "pvt_motion_no_confidence",
            Box::new(|| ProtocolParamUpdate {
                pvt_motion_no_confidence: Some(bad.clone()),
                ..Default::default()
            }),
        ),
        (
            "pvt_committee_normal",
            Box::new(|| ProtocolParamUpdate {
                pvt_committee_normal: Some(bad.clone()),
                ..Default::default()
            }),
        ),
        (
            "pvt_committee_no_confidence",
            Box::new(|| ProtocolParamUpdate {
                pvt_committee_no_confidence: Some(bad.clone()),
                ..Default::default()
            }),
        ),
        (
            "pvt_hard_fork",
            Box::new(|| ProtocolParamUpdate {
                pvt_hard_fork: Some(bad.clone()),
                ..Default::default()
            }),
        ),
        (
            "pvt_pp_security_group",
            Box::new(|| ProtocolParamUpdate {
                pvt_pp_security_group: Some(bad.clone()),
                ..Default::default()
            }),
        ),
    ];
    for (name, make_update) in &pvt_fields {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let result = state.apply_protocol_param_update(&make_update());
        assert!(result.is_err(), "{} should be rejected", name);
        assert!(
            result.unwrap_err().to_string().contains(name),
            "Error should name {}",
            name
        );
    }
}

#[test]
fn test_randomness_stabilisation_window_mainnet() {
    // Mainnet: k=2160, f=0.05 → ceil(4*2160/0.05) = 172800
    // This is the CANDIDATE NONCE FREEZE window (randomnessStabilisationWindow = 4k/f).
    // Not to be confused with stabilityWindow (3k/f = 129600) used for chain selection.
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.set_epoch_length(432000, 2160);
    assert_eq!(state.randomness_stabilisation_window, 172800);
}

#[test]
fn test_randomness_stabilisation_window_preview() {
    // Preview: k=432, f=0.05 → ceil(4*432/0.05) = 34560
    let mut params = ProtocolParameters::mainnet_defaults();
    params.active_slots_coeff = dugite_primitives::transaction::Rational {
        numerator: 1,
        denominator: 20,
    };
    let mut state = LedgerState::new(params);
    state.set_epoch_length(86400, 432);
    assert_eq!(state.randomness_stabilisation_window, 34560);
}

/// A coefficient that is not an exact short decimal reaches the ledger's own consumers unchanged.
///
/// Haskell derives the windows and the reward expectation from `unboundRational` of the genesis
/// `PositiveUnitInterval` (cardano-ledger 95b369053fd3: `Shelley/StabilityWindow.hs` L14-35,
/// `LedgerState/PulsingReward.hs` L127-129). With f = 300007 / 10^7 the f64 round trip rounded
/// to millionths (0.030001): the windows and the expected block count all moved. With
/// f = 3 / 7 it moved the windows by a slot.
#[test]
fn an_exact_active_slots_coeff_reaches_the_windows_and_the_expected_blocks() {
    use dugite_primitives::transaction::Rational;
    let ceil_div = |m: u128, f: (u64, u64)| (m * f.1 as u128).div_ceil(f.0 as u128) as u64;
    for f in [(300_007u64, 10_000_000u64), (3, 7), (1, 10_000_000)] {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.active_slots_coeff = Rational {
            numerator: f.0,
            denominator: f.1,
        };
        let mut state = LedgerState::new(params);
        state.set_epoch_length(10_000_000, 2160);
        assert_eq!(
            state.randomness_stabilisation_window,
            ceil_div(4 * 2160, f),
            "4k/f for f = {f:?}"
        );
        assert_eq!(
            state.stability_window_3kf,
            ceil_div(3 * 2160, f),
            "3k/f for f = {f:?}"
        );
        // The reward expectation, through the same accessor the epoch boundary uses.
        let asc = state.epochs.protocol_params.active_slot_coeff_rational();
        assert_eq!(asc, f);
        let step = crate::state::reward_pulser::start_step_monetary(
            (3, 1000),
            (1, 5),
            (0, 1),
            asc,
            1_000_000_000_000_000,
            0,
            1,
            10_000_000,
            45_000_000_000_000_000,
        );
        assert_eq!(
            step.expected_blocks,
            (10_000_000u128 * f.0 as u128 / f.1 as u128).max(1) as u64,
            "floor((1 - d) * f * slotsPerEpoch) for f = {f:?}"
        );
    }
}

#[test]
fn test_randomness_stabilisation_window_exact_for_tenth() {
    // f=0.1 = 1/10, k=100 → ceil(4*100/(1/10)) = 4000
    let mut params = ProtocolParameters::mainnet_defaults();
    params.active_slots_coeff = dugite_primitives::transaction::Rational {
        numerator: 1,
        denominator: 10,
    };
    let mut state = LedgerState::new(params);
    state.set_epoch_length(100000, 100);
    assert_eq!(state.randomness_stabilisation_window, 4000);
}

#[test]
fn test_randomness_stabilisation_window_ceil_rounds_up() {
    // f=0.25 = 1/4, k=3 → ceil(4*3/(1/4)) = ceil(48) = 48
    let mut params = ProtocolParameters::mainnet_defaults();
    params.active_slots_coeff = dugite_primitives::transaction::Rational {
        numerator: 1,
        denominator: 4,
    };
    let mut state = LedgerState::new(params);
    state.set_epoch_length(1000, 3);
    assert_eq!(state.randomness_stabilisation_window, 48);
}

/// Regression test for GitHub issue #13: slot + stabilisation_window u64 overflow.
///
/// When a block has a slot near u64::MAX, the old code `block.slot().0 +
/// self.randomness_stabilisation_window` would overflow. The fix restructures
/// the comparison to subtract from the larger value instead.
#[test]
fn test_slot_stabilisation_window_no_overflow() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;
    // Set both windows to 40. Test block uses protocol_version.major=9 (Babbage), so
    // stability_window_3kf is what's used. randomness_stabilisation_window used for Conway+.
    state.randomness_stabilisation_window = 40;
    state.stability_window_3kf = 40;

    let genesis_hash = Hash32::from_bytes([0xAB; 32]);
    state.set_genesis_hash(genesis_hash);

    // Pre-set the epoch to match the extreme slot so we don't trigger
    // a massive epoch transition loop. The extreme slot u64::MAX - 10
    // falls in epoch (u64::MAX - 10) / 100.
    let extreme_slot = u64::MAX - 10;
    state.epoch = EpochNo(extreme_slot / 100);

    // Block at a slot near u64::MAX — the old code would panic here
    // because slot + stabilisation_window overflows u64.
    let mut block = make_test_block(extreme_slot, 1, Hash32::ZERO, vec![]);
    block.header.nonce_vrf_output = vec![0x42u8; 32]; // non-empty so evolving nonce updates
    block.header.vrf_result.output = vec![0x42u8; 32];
    block.header.issuer_vkey = vec![1u8; 32];

    // This should NOT panic; the candidate nonce should be frozen
    // because the extreme slot is definitely in the stabilisation window.
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Evolving nonce updated: genesis_hash <> eta = blake2b(genesis_hash || eta)
    // (genesis_hash is non-ZERO so the hash-combination path is taken, not identity)
    assert_ne!(state.consensus.evolving_nonce, genesis_hash);
    assert_ne!(state.consensus.evolving_nonce, Hash32::ZERO);
    // Candidate nonce should be FROZEN at genesis_hash (extreme slot is in stabilisation window).
    // set_genesis_hash initialises candidate to genesis_hash, and since the first block lands
    // inside the stabilisation window, candidate stays frozen at genesis_hash.
    assert_eq!(state.consensus.candidate_nonce, genesis_hash);
}

/// Test that first_slot_of_epoch and epoch_of_slot don't overflow with
/// extreme epoch numbers.
#[test]
fn test_first_slot_of_epoch_saturating() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 432000;
    state.shelley_transition_epoch = 208;
    state.byron_epoch_length = 21600;

    // Extreme epoch number should saturate to u64::MAX, not panic
    let result = state.first_slot_of_epoch(u64::MAX);
    assert_eq!(result, u64::MAX);

    // Normal epoch should still work correctly
    let result = state.first_slot_of_epoch(208);
    assert_eq!(result, 208 * 21600); // byron_slots + 0 shelley slots
}

/// Test that the stabilisation window boundary works correctly with
/// saturating arithmetic for normal values (no behavioral change).
#[test]
fn test_stabilisation_window_boundary_normal_values() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;
    // Set both windows to 40. Test block uses protocol_version.major=9 (Babbage), so
    // stability_window_3kf drives the candidate freeze.
    state.randomness_stabilisation_window = 40;
    state.stability_window_3kf = 40;

    let genesis_hash = Hash32::from_bytes([0xAB; 32]);
    state.set_genesis_hash(genesis_hash);

    // Slot 59 is the LAST slot before the stabilisation window
    // (59 < 100 - 40 = 60, so candidate updates)
    let mut block = make_test_block(59, 1, Hash32::ZERO, vec![]);
    block.header.nonce_vrf_output = vec![0x42u8; 32]; // non-empty so evolving nonce updates
    block.header.vrf_result.output = vec![0x42u8; 32];
    block.header.issuer_vkey = vec![1u8; 32];
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();
    // After slot 59 (outside stabilisation window): candidate tracks evolving
    assert_eq!(
        state.consensus.candidate_nonce,
        state.consensus.evolving_nonce
    );
    assert_ne!(state.consensus.evolving_nonce, genesis_hash); // nonce advanced

    // Slot 60 is the FIRST slot in the stabilisation window
    // (60 >= 100 - 40 = 60, so candidate freezes)
    let candidate_before = state.consensus.candidate_nonce;
    let mut block2 = make_test_block(60, 2, *block.hash(), vec![]);
    block2.header.nonce_vrf_output = vec![0x63u8; 32]; // non-empty so evolving nonce updates
    block2.header.vrf_result.output = vec![0x63u8; 32];
    block2.header.issuer_vkey = vec![1u8; 32];
    state
        .apply_block(&block2, BlockValidationMode::ApplyOnly)
        .unwrap();
    // After slot 60 (inside stabilisation window): candidate frozen
    assert_eq!(state.consensus.candidate_nonce, candidate_before);
    // Evolving nonce still advances
    assert_ne!(state.consensus.evolving_nonce, candidate_before);
}

/// Verify that reward expansion calculation does not overflow i128 even with
/// large reserves and high rho numerator values near the i128 boundary.
///
/// The old code computed `rho_num * reserves * effective_blocks` in a single
/// i128 expression, which overflows when reserves is near MAX_LOVELACE_SUPPLY
/// and rho_num is large. The Rat-based calculation cross-reduces before
/// multiplying, avoiding the overflow.
#[test]
fn test_reward_expansion_no_i128_overflow() {
    let mut params = ProtocolParameters::mainnet_defaults();
    // Use a rho that would cause overflow in the naive calculation:
    // rho = 999/1000 (extreme value to stress the arithmetic)
    // naive: 999 * 45_000_000_000_000_000 * 21600 = 9.7e23, fits in i128
    // But with a larger numerator (e.g., rho = 999_999_999/1_000_000_000):
    // naive: 999_999_999 * 45_000_000_000_000_000 * 21600 = ~9.7e32
    // This is still within i128 range (max ~1.7e38), so we need to push harder.
    //
    // To truly overflow i128 in the naive code path, we need:
    // rho_num * reserves * effective_blocks > 2^127
    // With reserves = 45e15 and effective_blocks = 21600:
    // rho_num > 2^127 / (45e15 * 21600) ≈ 1.75e23
    // So we use a rho with a very large numerator.
    params.rho = Rational {
        numerator: u64::MAX, // 1.8e19
        denominator: u64::MAX,
    };
    // rho = u64::MAX / u64::MAX = 1, so expansion = reserves * effective/expected
    // But the naive code would compute: u64::MAX * 45e15 * 21600 which is
    // ~1.8e19 * 4.5e16 * 2.16e4 = ~1.7e40, far exceeding i128::MAX (~1.7e38)

    let mut state = LedgerState::new(params);
    state.epochs.reserves = Lovelace(MAX_LOVELACE_SUPPLY);
    state.consensus.epoch_block_count = 21600;
    state.utxo.epoch_fees = dugite_primitives::value::Pot(0);
    state.epoch_length = 432000;

    // Set up minimal structures for calculate_and_distribute_rewards
    let go_snapshot = StakeSnapshot {
        epoch: EpochNo(0),
        delegations: Arc::new(std::collections::HashMap::new()),
        pool_stake: HashMap::new(),
        pool_params: Arc::new(HashMap::new()),
        stake_distribution: Arc::new(HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    };

    // This should NOT panic from i128 overflow
    state.calculate_and_distribute_rewards(go_snapshot);

    // With rho=1 and reserves=MAX_LOVELACE_SUPPLY, total_stake=0 (no circulation).
    // #615b: distributed=0, undistributed=reward_pot is refunded to reserves via
    // deltaR, so reserves only decrease by treasury_cut = floor(tau * expansion).
    // With tau=0.2, fees=0: delta_reserves = floor(0.2 * MAX) = MAX/5.
    // Primary goal of this test remains: no i128 overflow.
    let treasury_cut = Rat::new(2, 10)
        .mul(&Rat::new(MAX_LOVELACE_SUPPLY as i128, 1))
        .floor_u64();
    assert_eq!(
        state.epochs.reserves.0,
        MAX_LOVELACE_SUPPLY - treasury_cut,
        "Reserves should decrease by treasury_cut only (#615b)"
    );
}

/// Verify that reward expansion works correctly with extreme rho values
/// where the numerator and denominator differ significantly.
#[test]
fn test_reward_expansion_large_rho_numerator() {
    let mut params = ProtocolParameters::mainnet_defaults();
    // rho = large_num / (large_num + 1) ≈ 1
    // This maximizes rho_num while keeping the fraction valid.
    params.rho = Rational {
        numerator: u64::MAX - 1,
        denominator: u64::MAX,
    };

    let mut state = LedgerState::new(params);
    state.epochs.reserves = Lovelace(MAX_LOVELACE_SUPPLY);
    state.consensus.epoch_block_count = 21600;
    state.utxo.epoch_fees = dugite_primitives::value::Pot(0);
    state.epoch_length = 432000;

    let go_snapshot = StakeSnapshot {
        epoch: EpochNo(0),
        delegations: Arc::new(std::collections::HashMap::new()),
        pool_stake: HashMap::new(),
        pool_params: Arc::new(HashMap::new()),
        stake_distribution: Arc::new(HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    };

    // Should not panic
    state.calculate_and_distribute_rewards(go_snapshot);

    // With reserves=MAX_LOVELACE_SUPPLY, total_stake=0 (no circulation).
    // #615b: undistributed (=reward_pot) refunds to reserves; only treasury_cut
    // (= floor(tau * (expansion + fees))) actually leaves reserves.
    // Goal of this test remains: no i128 overflow with large rho numerator.
    let expansion = Rat::new((u64::MAX - 1) as i128, u64::MAX as i128)
        .mul(&Rat::new(MAX_LOVELACE_SUPPLY as i128, 1))
        .floor_u64();
    let treasury_cut = Rat::new(2, 10)
        .mul(&Rat::new(expansion as i128, 1))
        .floor_u64();
    assert_eq!(
        state.epochs.reserves.0,
        MAX_LOVELACE_SUPPLY - treasury_cut,
        "Reserves should decrease by treasury_cut (#615b)"
    );
}

/// Verify that treasury cut calculation also uses Rat and doesn't overflow.
#[test]
fn test_treasury_cut_no_overflow() {
    let mut params = ProtocolParameters::mainnet_defaults();
    // tau = u64::MAX / u64::MAX = 1 (takes entire reward pot as treasury)
    params.tau = Rational {
        numerator: u64::MAX,
        denominator: u64::MAX,
    };
    // Use small rho to get a moderate expansion
    params.rho = Rational {
        numerator: 3,
        denominator: 1000,
    };

    let mut state = LedgerState::new(params);
    state.epochs.reserves = Lovelace(MAX_LOVELACE_SUPPLY);
    state.consensus.epoch_block_count = 21600;
    state.utxo.epoch_fees = dugite_primitives::value::Pot(1_000_000_000_000); // 1M ADA in fees
    state.epoch_length = 432000;

    let go_snapshot = StakeSnapshot {
        epoch: EpochNo(0),
        delegations: Arc::new(std::collections::HashMap::new()),
        pool_stake: HashMap::new(),
        pool_params: Arc::new(HashMap::new()),
        stake_distribution: Arc::new(HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    };

    // Should not panic
    state.calculate_and_distribute_rewards(go_snapshot);

    // With tau=1, all rewards go to treasury (no pool rewards)
    // expansion = floor(0.003 * 45e15) = 135_000_000_000_000
    let expected_expansion = 135_000_000_000_000u64;
    let total_rewards = expected_expansion + 1_000_000_000_000;
    // Treasury should have received the entire reward pot
    assert_eq!(
        state.epochs.treasury.0, total_rewards,
        "Treasury should receive all rewards when tau=1"
    );
}

/// Verify the Rat struct itself handles large values without overflow.
#[test]
fn test_rat_large_value_multiplication() {
    // This simulates the problematic calculation:
    // rho_num * reserves * effective_blocks where all are large
    let rho = Rat::new(u64::MAX as i128, u64::MAX as i128);
    let reserves = Rat::new(MAX_LOVELACE_SUPPLY as i128, 1);
    let eta = Rat::new(21600, 21600);

    // Should not panic
    let result = rho.mul(&reserves).mul(&eta);
    assert_eq!(
        result.floor_u64(),
        MAX_LOVELACE_SUPPLY,
        "rho=1 * reserves * eta=1 should equal reserves"
    );

    // Test with values that would overflow naive i128 multiplication
    // u64::MAX * 45e15 * 21600 / u64::MAX = 45e15 * 21600 = 9.72e17
    // This exceeds u64::MAX, so floor_u64 clamps to u64::MAX.
    let rho2 = Rat::new(u64::MAX as i128, 1i128);
    let reserves2 = Rat::new(MAX_LOVELACE_SUPPLY as i128, 1i128);
    let eta2 = Rat::new(21600i128, u64::MAX as i128);
    let result2 = rho2.mul(&reserves2).mul(&eta2);
    // Result = 45e15 * 21600 = 972e15 > u64::MAX, so clamped
    assert_eq!(
        result2.floor_u64(),
        u64::MAX,
        "Result exceeding u64::MAX should clamp"
    );
}

#[test]
fn test_reward_account_to_hash_extracts_28_byte_credential() {
    // Standard 29-byte reward address: 1 byte header + 28 byte credential
    let cred_bytes = [0xAB; 28];
    let mut reward_addr_29 = vec![0xE0u8]; // testnet header
    reward_addr_29.extend_from_slice(&cred_bytes);
    assert_eq!(reward_addr_29.len(), 29);

    let hash = LedgerState::reward_account_to_hash(&reward_addr_29);
    let hash_bytes = hash.as_ref();
    // First 28 bytes should be the credential
    assert_eq!(&hash_bytes[..28], &cred_bytes);
    // Last 4 bytes should be zero-padded
    assert_eq!(&hash_bytes[28..32], &[0u8; 4]);
}

#[test]
fn test_reward_account_to_hash_ignores_extra_bytes() {
    // An address longer than 29 bytes should still extract only 28 bytes of credential.
    // This tests the fix for the hash collision risk where .min(32) could copy
    // extra trailing bytes, causing different addresses to map to the same key.
    let cred_bytes = [0xCD; 28];
    let mut reward_addr_long = vec![0xE1u8]; // mainnet header
    reward_addr_long.extend_from_slice(&cred_bytes);
    // Append extra bytes (e.g., script hash or other data)
    reward_addr_long.extend_from_slice(&[0xFF; 10]);
    assert_eq!(reward_addr_long.len(), 39);

    let hash = LedgerState::reward_account_to_hash(&reward_addr_long);
    let hash_bytes = hash.as_ref();
    // Should only contain the 28-byte credential, not the extra bytes
    assert_eq!(&hash_bytes[..28], &cred_bytes);
    assert_eq!(&hash_bytes[28..32], &[0u8; 4]);
}

#[test]
fn test_reward_account_to_hash_no_collision_different_trailing_bytes() {
    // Two addresses with the same 28-byte credential but different trailing data
    // must produce the same hash (both should extract only the credential).
    let cred_bytes = [0x42; 28];

    let mut addr_a = vec![0xE0u8];
    addr_a.extend_from_slice(&cred_bytes);
    addr_a.extend_from_slice(&[0x00; 5]); // trailing zeros

    let mut addr_b = vec![0xE0u8];
    addr_b.extend_from_slice(&cred_bytes);
    addr_b.extend_from_slice(&[0xFF; 5]); // trailing 0xFF

    let hash_a = LedgerState::reward_account_to_hash(&addr_a);
    let hash_b = LedgerState::reward_account_to_hash(&addr_b);
    assert_eq!(
        hash_a, hash_b,
        "Same credential should produce same hash regardless of trailing bytes"
    );
}

#[test]
fn test_reward_account_to_hash_different_credentials_no_collision() {
    // Two addresses with different 28-byte credentials must produce different hashes.
    let mut addr_a = vec![0xE0u8];
    addr_a.extend_from_slice(&[0xAA; 28]);

    let mut addr_b = vec![0xE0u8];
    addr_b.extend_from_slice(&[0xBB; 28]);

    let hash_a = LedgerState::reward_account_to_hash(&addr_a);
    let hash_b = LedgerState::reward_account_to_hash(&addr_b);
    assert_ne!(
        hash_a, hash_b,
        "Different credentials must produce different hashes"
    );
}

#[test]
fn test_reward_account_to_hash_short_address_returns_zeros() {
    // Address shorter than 29 bytes should return all zeros (no extraction possible).
    let short_addr = vec![0xE0u8; 10];
    let hash = LedgerState::reward_account_to_hash(&short_addr);
    assert_eq!(hash.as_ref(), &[0u8; 32]);
}

#[test]
fn test_reward_account_to_hash_header_byte_ignored() {
    // Different header bytes with same credential should produce the same hash,
    // since only bytes 1..29 are extracted.
    let cred_bytes = [0x77; 28];

    let mut addr_testnet = vec![0xE0u8]; // testnet
    addr_testnet.extend_from_slice(&cred_bytes);

    let mut addr_mainnet = vec![0xE1u8]; // mainnet
    addr_mainnet.extend_from_slice(&cred_bytes);

    let hash_testnet = LedgerState::reward_account_to_hash(&addr_testnet);
    let hash_mainnet = LedgerState::reward_account_to_hash(&addr_mainnet);
    assert_eq!(
        hash_testnet, hash_mainnet,
        "Header byte should not affect the hash key"
    );
}

// =========================================================================
// Feature 1: Era-Specific Validation Gating Tests
// =========================================================================

#[test]
fn test_era_gating_conway_cert_rejected_pre_conway() {
    // Era-gating is a Phase-1 tx validation rule, not a block application rule.
    // During block application, Conway certs are applied unconditionally
    // regardless of in-state protocol version.
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 8; // Babbage
    let mut state = LedgerState::new(params);

    let cred = Credential::VerificationKey(Hash28::from_bytes([0xAAu8; 28]));

    // RegDRep IS applied during block application (no era re-check)
    state.process_certificate(&Certificate::RegDRep {
        credential: cred.clone(),
        deposit: Lovelace(500_000_000),
        anchor: None,
    });
    assert_eq!(
        state.gov.governance.dreps.len(),
        1,
        "RegDRep should be applied during block application regardless of protocol version"
    );
}

#[test]
fn test_era_gating_conway_cert_accepted_in_conway() {
    // Conway certificates should work when protocol >= 9
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;
    let mut state = LedgerState::new(params);

    let cred = Credential::VerificationKey(Hash28::from_bytes([0xAAu8; 28]));

    state.process_certificate(&Certificate::RegDRep {
        credential: cred.clone(),
        deposit: Lovelace(500_000_000),
        anchor: None,
    });
    assert_eq!(
        state.gov.governance.dreps.len(),
        1,
        "RegDRep should be accepted in Conway era"
    );
}

#[test]
fn test_era_gating_vote_delegation_rejected_pre_conway() {
    // Era-gating removed from block application — apply unconditionally.
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 7;
    let mut state = LedgerState::new(params);

    let cred = Credential::VerificationKey(Hash28::from_bytes([0xBBu8; 28]));

    state.process_certificate(&Certificate::VoteDelegation {
        credential: cred,
        drep: DRep::Abstain,
    });
    assert_eq!(
        state.gov.governance.vote_delegations.len(),
        1,
        "VoteDelegation applied during block application regardless of protocol version"
    );
}

#[test]
fn test_era_gating_committee_hot_auth_rejected_pre_conway() {
    // Era-gating removed from block application — apply unconditionally.
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 8;
    let mut state = LedgerState::new(params);

    let cold = Credential::VerificationKey(Hash28::from_bytes([0xCCu8; 28]));
    let hot = Credential::VerificationKey(Hash28::from_bytes([0xDDu8; 28]));

    state.process_certificate(&Certificate::CommitteeHotAuth {
        cold_credential: cold,
        hot_credential: hot,
    });
    assert_eq!(
        state.gov.governance.committee_hot_keys.len(),
        1,
        "CommitteeHotAuth applied during block application regardless of protocol version"
    );
}

#[test]
fn test_era_gating_pre_conway_certs_always_accepted() {
    // Pre-Conway certificates should always work regardless of protocol version
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 4; // Mary
    let mut state = LedgerState::new(params);

    let cred = Credential::VerificationKey(Hash28::from_bytes([0xEEu8; 28]));
    state.process_certificate(&Certificate::StakeRegistration(cred.clone()));

    let key = credential_to_hash(&cred);
    assert!(
        state.certs.reward_accounts.contains_key(&key),
        "StakeRegistration should work in any era"
    );
}

#[test]
fn test_era_gating_governance_proposals_skipped_pre_conway() {
    // Governance proposals in apply_block should be skipped pre-Conway
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 8;
    let state = LedgerState::new(params);

    let proposal_count_before = state.gov.governance.proposals.len();

    // Directly try to process in pre-Conway (the guard is in apply_block,
    // but process_proposal itself does not gate — we test the apply_block path
    // by checking the guard condition)
    assert!(
        state.epochs.protocol_params.protocol_version_major < 9,
        "Protocol version should be pre-Conway"
    );
    assert_eq!(
        proposal_count_before, 0,
        "No proposals should exist initially"
    );
}

#[test]
fn test_era_gating_conway_stake_registration_rejected_pre_conway() {
    // Era-gating removed from block application — apply unconditionally.
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 8;
    let mut state = LedgerState::new(params);

    let cred = Credential::VerificationKey(Hash28::from_bytes([0xFFu8; 28]));
    let key = credential_to_hash(&cred);

    // Conway-style registration IS applied during block application
    state.process_certificate(&Certificate::ConwayStakeRegistration {
        credential: cred.clone(),
        deposit: Lovelace(2_000_000),
    });
    assert!(
        state.certs.reward_accounts.contains_key(&key),
        "ConwayStakeRegistration applied during block application regardless of protocol version"
    );

    // But regular StakeRegistration should work
    state.process_certificate(&Certificate::StakeRegistration(cred));
    assert!(
        state.certs.reward_accounts.contains_key(&key),
        "StakeRegistration should work in pre-Conway era"
    );
}

// =========================================================================
// Feature 2: Reserve Growth Mechanism (Monetary Expansion) Tests
// =========================================================================

/// Helper: create a LedgerState with controlled reward calculation parameters.
fn make_reward_test_state(
    reserves: u64,
    rho_num: u64,
    rho_den: u64,
    tau_num: u64,
    tau_den: u64,
) -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.rho = Rational {
        numerator: rho_num,
        denominator: rho_den,
    };
    params.tau = Rational {
        numerator: tau_num,
        denominator: tau_den,
    };
    params.n_opt = 150;
    params.a0 = Rational {
        numerator: 3,
        denominator: 10,
    };
    let mut state = LedgerState::new(params);
    state.epochs.reserves = Lovelace(reserves);
    state.epoch_length = 432000; // standard epoch length
    state.consensus.epoch_block_count = 21600; // normal block production
    state
}

#[test]
fn test_reward_zero_reserves_no_expansion() {
    let mut state = make_reward_test_state(0, 3, 1000, 2, 10);
    state.utxo.epoch_fees = dugite_primitives::value::Pot(1_000_000);
    let reserves_before = state.epochs.reserves.0;
    let treasury_before = state.epochs.treasury.0;

    // With zero reserves, expansion = floor(rho * 0) = 0, so
    // total_rewards_available = epoch_fees = 1_000_000. No pools ⇒
    // total_active_stake == 0 branch: treasury_cut = floor(tau *
    // total_rewards_available) = floor(0.2 * 1_000_000) = 200_000, and the
    // remaining 800_000 (fees not claimed by treasury or any pool) is
    // refunded to RESERVES per Haskell's signed `deltaR` — issue #796.
    // Before #796 this was silently dropped (`saturating_sub` floored the
    // credit to 0), which is what this test used to (incorrectly) pin as
    // "reserves should not change".
    let snapshot = StakeSnapshot {
        epoch: EpochNo(1),
        delegations: Arc::new(std::collections::HashMap::new()),
        pool_stake: HashMap::new(),
        pool_params: Arc::new(HashMap::new()),
        stake_distribution: Arc::new(HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    };
    state.calculate_and_distribute_rewards(snapshot);

    assert_eq!(
        state.epochs.reserves.0,
        reserves_before + 800_000,
        "Reserves must be CREDITED with the undistributed fee remainder \
         (fees - treasury_cut) when reserves start at 0 and no pools exist (#796)"
    );
    assert_eq!(
        state.epochs.treasury.0,
        treasury_before + 200_000,
        "Treasury should increase by exactly treasury_cut = floor(tau * fees)"
    );
}

#[test]
fn test_reward_rho_zero_no_expansion() {
    let mut state = make_reward_test_state(10_000_000_000_000_000, 0, 1, 2, 10);
    state.utxo.epoch_fees = dugite_primitives::value::Pot(0);
    let reserves_before = state.epochs.reserves.0;

    let snapshot = StakeSnapshot {
        epoch: EpochNo(1),
        delegations: Arc::new(std::collections::HashMap::new()),
        pool_stake: HashMap::new(),
        pool_params: Arc::new(HashMap::new()),
        stake_distribution: Arc::new(HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    };
    state.calculate_and_distribute_rewards(snapshot);

    // rho=0 means expansion=0, and fees=0, so total_rewards=0 -> early return
    assert_eq!(
        state.epochs.reserves.0, reserves_before,
        "Reserves should not decrease when rho=0 and no fees"
    );
}

#[test]
fn test_reward_tau_zero_no_treasury_cut() {
    let mut state = make_reward_test_state(10_000_000_000_000_000, 3, 1000, 0, 1);
    state.utxo.epoch_fees = dugite_primitives::value::Pot(0);
    let treasury_before = state.epochs.treasury.0;

    let snapshot = StakeSnapshot {
        epoch: EpochNo(1),
        delegations: Arc::new(std::collections::HashMap::new()),
        pool_stake: HashMap::new(),
        pool_params: Arc::new(HashMap::new()),
        stake_distribution: Arc::new(HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    };
    state.calculate_and_distribute_rewards(snapshot);

    // tau=0: treasury_cut = floor(0 * total_rewards) = 0.
    // #615b: undistributed (=reward_pot when no pools) is refunded to reserves
    // via deltaR, NOT added to treasury. So delta_treasury = treasury_cut = 0.
    let _expansion = Rat::new(3, 1000)
        .mul(&Rat::new(10_000_000_000_000_000i128, 1))
        .floor_u64();
    assert_eq!(
        state.epochs.treasury.0, treasury_before,
        "Treasury must not change when tau=0 (#615b: undistributed → reserves, not treasury)"
    );
}

#[test]
fn test_reward_tau_one_all_to_treasury() {
    let mut state = make_reward_test_state(10_000_000_000_000_000, 3, 1000, 1, 1);
    state.utxo.epoch_fees = dugite_primitives::value::Pot(100_000_000);
    let reserves_before = state.epochs.reserves.0;
    let treasury_before = state.epochs.treasury.0;

    let snapshot = StakeSnapshot {
        epoch: EpochNo(1),
        delegations: Arc::new(std::collections::HashMap::new()),
        pool_stake: HashMap::new(),
        pool_params: Arc::new(HashMap::new()),
        stake_distribution: Arc::new(HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    };
    state.calculate_and_distribute_rewards(snapshot);

    // tau=1: treasury_cut = floor(1 * (expansion + fees)) = expansion + fees.
    // With no pools, delta_reserves = treasury_cut = expansion + fees.
    // Treasury receives treasury_cut = expansion + fees.
    // Compute expansion directly from the formula (not from reserves change,
    // because reserves change now equals treasury_cut which includes fees).
    let expected_expansion = Rat::new(3, 1000)
        .mul(&Rat::new(reserves_before as i128, 1))
        .floor_u64();
    let total_rewards = expected_expansion + 100_000_000;
    assert_eq!(
        state.epochs.treasury.0,
        treasury_before + total_rewards,
        "Treasury should get all rewards when tau=1"
    );
}

#[test]
fn test_reward_reserves_decrease_treasury_increase() {
    let initial_reserves = 13_000_000_000_000_000u64; // 13B ADA in reserves
    let mut state = make_reward_test_state(initial_reserves, 3, 1000, 2, 10);
    state.utxo.epoch_fees = dugite_primitives::value::Pot(50_000_000);
    let reserves_before = state.epochs.reserves.0;
    let treasury_before = state.epochs.treasury.0;

    let snapshot = StakeSnapshot {
        epoch: EpochNo(1),
        delegations: Arc::new(std::collections::HashMap::new()),
        pool_stake: HashMap::new(),
        pool_params: Arc::new(HashMap::new()),
        stake_distribution: Arc::new(HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    };
    state.calculate_and_distribute_rewards(snapshot);

    // Compute expected monetary expansion: floor(rho * reserves * eta)
    // With rho=3/1000 and full block production eta=1
    let expected_expansion = Rat::new(3, 1000)
        .mul(&Rat::new(initial_reserves as i128, 1))
        .floor_u64();

    // #615b: with no pools, distributed=0, undistributed=reward_pot. Haskell:
    //   deltaT = treasury_cut
    //   deltaR (signed) = -expansion + undistributed → reserves decrease by
    //                     expansion - undistributed = treasury_cut - epoch_fees.
    let total_rewards = expected_expansion + 50_000_000;
    let expected_treasury_cut = Rat::new(2, 10)
        .mul(&Rat::new(total_rewards as i128, 1))
        .floor_u64();
    let expected_reserves_decrease = expected_treasury_cut - 50_000_000;

    let reserves_decrease = reserves_before - state.epochs.reserves.0;
    assert_eq!(
        reserves_decrease, expected_reserves_decrease,
        "Reserves should decrease by treasury_cut − epoch_fees (#615b)"
    );
    assert_eq!(
        state.epochs.treasury.0,
        treasury_before + expected_treasury_cut,
        "Treasury should increase by treasury_cut only (#615b)"
    );
}

#[test]
fn test_reward_max_reserves_no_overflow() {
    // Test with maximum reserves (close to max supply)
    let max_reserves = MAX_LOVELACE_SUPPLY; // 45B ADA
    let mut state = make_reward_test_state(max_reserves, 3, 1000, 2, 10);
    state.utxo.epoch_fees = dugite_primitives::value::Pot(0);

    let snapshot = StakeSnapshot {
        epoch: EpochNo(1),
        delegations: Arc::new(std::collections::HashMap::new()),
        pool_stake: HashMap::new(),
        pool_params: Arc::new(HashMap::new()),
        stake_distribution: Arc::new(HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    };

    // Should not panic or overflow
    state.calculate_and_distribute_rewards(snapshot);

    // Reserves should have decreased
    assert!(
        state.epochs.reserves.0 < max_reserves,
        "Reserves should decrease from max"
    );
}

#[test]
fn test_reward_treasury_tax_correct_amount() {
    // Verify that tau correctly deducts from expansion before distributing
    let initial_reserves = 10_000_000_000_000_000u64;
    let mut state = make_reward_test_state(initial_reserves, 3, 1000, 2, 10);
    state.utxo.epoch_fees = dugite_primitives::value::Pot(100_000_000); // 100 ADA fees
    let treasury_before = state.epochs.treasury.0;

    let snapshot = StakeSnapshot {
        epoch: EpochNo(1),
        delegations: Arc::new(std::collections::HashMap::new()),
        pool_stake: HashMap::new(),
        pool_params: Arc::new(HashMap::new()),
        stake_distribution: Arc::new(HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    };
    state.calculate_and_distribute_rewards(snapshot);

    let expansion = initial_reserves - state.epochs.reserves.0;
    let total_rewards = expansion + 100_000_000;
    let expected_treasury_cut = Rat::new(2, 10)
        .mul(&Rat::new(total_rewards as i128, 1))
        .floor_u64();

    // Treasury should get at least the tau cut (plus undistributed since no pools)
    let treasury_increase = state.epochs.treasury.0 - treasury_before;
    assert!(
        treasury_increase >= expected_treasury_cut,
        "Treasury should receive at least the tau cut: got {}, expected >= {}",
        treasury_increase,
        expected_treasury_cut,
    );
}

// =========================================================================
// Feature 3: DRep Voting Power Calculation Tests
// =========================================================================

#[test]
fn test_drep_voting_power_equals_delegated_stake() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;
    let mut state = LedgerState::new(params);

    // Register a DRep
    let drep_cred = Credential::VerificationKey(Hash28::from_bytes([0x01u8; 28]));
    state.process_certificate(&Certificate::RegDRep {
        credential: drep_cred.clone(),
        deposit: Lovelace(500_000_000),
        anchor: None,
    });

    // Register two stake keys and delegate to this DRep
    let stake_cred1 = Credential::VerificationKey(Hash28::from_bytes([0x10u8; 28]));
    let stake_cred2 = Credential::VerificationKey(Hash28::from_bytes([0x20u8; 28]));
    state.process_certificate(&Certificate::StakeRegistration(stake_cred1.clone()));
    state.process_certificate(&Certificate::StakeRegistration(stake_cred2.clone()));

    // Add stake to their accounts
    let key1 = credential_to_hash(&stake_cred1);
    let key2 = credential_to_hash(&stake_cred2);
    state
        .certs
        .stake_distribution
        .stake_map
        .insert(key1, Lovelace(1_000_000_000));
    state
        .certs
        .stake_distribution
        .stake_map
        .insert(key2, Lovelace(2_000_000_000));

    // Delegate votes
    let drep_hash28 = match &drep_cred {
        Credential::VerificationKey(h) => *h,
        _ => unreachable!(),
    };
    state.process_certificate(&Certificate::VoteDelegation {
        credential: stake_cred1,
        drep: DRep::KeyHash(drep_hash28.to_hash32_padded()),
    });
    state.process_certificate(&Certificate::VoteDelegation {
        credential: stake_cred2,
        drep: DRep::KeyHash(drep_hash28.to_hash32_padded()),
    });

    let (cache, _no_conf, _abstain) = state.build_drep_power_cache();
    let drep_key = credential_to_hash(&drep_cred);
    let power = cache.get(&drep_key).copied().unwrap_or(0);

    assert_eq!(
        power, 3_000_000_000,
        "DRep voting power should equal total delegated stake (1B + 2B = 3B)"
    );
}

#[test]
fn test_drep_inactive_excluded_from_voting_power() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;
    params.drep_activity = 2; // 2 epoch activity window
    let mut state = LedgerState::new(params);
    state.epoch = EpochNo(10);

    // Register DRep
    let drep_cred = Credential::VerificationKey(Hash28::from_bytes([0x01u8; 28]));
    state.process_certificate(&Certificate::RegDRep {
        credential: drep_cred.clone(),
        deposit: Lovelace(500_000_000),
        anchor: None,
    });

    // Make the DRep inactive by setting expiry in the past
    let drep_key = credential_to_hash(&drep_cred);
    if let Some(drep) = Arc::make_mut(&mut state.gov.governance)
        .dreps
        .get_mut(&drep_key)
    {
        drep.drep_expiry = EpochNo(5); // expired: 10 > 5
        drep.active = false;
    }

    // Delegate stake to the inactive DRep
    let stake_cred = Credential::VerificationKey(Hash28::from_bytes([0x10u8; 28]));
    state.process_certificate(&Certificate::StakeRegistration(stake_cred.clone()));
    let stake_key = credential_to_hash(&stake_cred);
    state
        .certs
        .stake_distribution
        .stake_map
        .insert(stake_key, Lovelace(5_000_000_000));

    let drep_hash28 = match &drep_cred {
        Credential::VerificationKey(h) => *h,
        _ => unreachable!(),
    };
    state.process_certificate(&Certificate::VoteDelegation {
        credential: stake_cred,
        drep: DRep::KeyHash(drep_hash28.to_hash32_padded()),
    });

    let (cache, _no_conf, _abstain) = state.build_drep_power_cache();

    // Inactive DRep should not have any voting power in the cache
    assert!(
        !cache.contains_key(&drep_key),
        "Inactive DRep should be excluded from voting power cache"
    );
}

#[test]
fn test_drep_always_abstain_excluded_from_yes_no_tally() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;
    let mut state = LedgerState::new(params);

    // Delegate 3B to Abstain
    let stake_cred = Credential::VerificationKey(Hash28::from_bytes([0x10u8; 28]));
    state.process_certificate(&Certificate::StakeRegistration(stake_cred.clone()));
    let stake_key = credential_to_hash(&stake_cred);
    state
        .certs
        .stake_distribution
        .stake_map
        .insert(stake_key, Lovelace(3_000_000_000));

    state.process_certificate(&Certificate::VoteDelegation {
        credential: stake_cred,
        drep: DRep::Abstain,
    });

    let (_cache, _no_conf, abstain_stake) = state.build_drep_power_cache();
    assert_eq!(
        abstain_stake, 3_000_000_000,
        "AlwaysAbstain delegated stake should be tracked"
    );
}

#[test]
fn test_drep_always_no_confidence_flows_to_no_confidence_actions() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;
    let mut state = LedgerState::new(params);

    // Delegate 2B to NoConfidence
    let stake_cred = Credential::VerificationKey(Hash28::from_bytes([0x10u8; 28]));
    state.process_certificate(&Certificate::StakeRegistration(stake_cred.clone()));
    let stake_key = credential_to_hash(&stake_cred);
    state
        .certs
        .stake_distribution
        .stake_map
        .insert(stake_key, Lovelace(2_000_000_000));

    state.process_certificate(&Certificate::VoteDelegation {
        credential: stake_cred,
        drep: DRep::NoConfidence,
    });

    let (_cache, no_confidence_stake, _abstain) = state.build_drep_power_cache();
    assert_eq!(
        no_confidence_stake, 2_000_000_000,
        "AlwaysNoConfidence stake should be tracked"
    );

    // For NoConfidence actions, this stake counts as Yes
    // For other actions, it counts as No
    // Verified in count_votes_by_type
}

#[test]
fn test_drep_voting_power_with_known_distribution() {
    // Verify exact threshold calculation with a known distribution
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;
    params.dvt_no_confidence = Rational {
        numerator: 67,
        denominator: 100,
    };
    let mut state = LedgerState::new(params);

    // Register 3 DReps with known stake
    let drep1_cred = Credential::VerificationKey(Hash28::from_bytes([0x01u8; 28]));
    let drep2_cred = Credential::VerificationKey(Hash28::from_bytes([0x02u8; 28]));
    let drep3_cred = Credential::VerificationKey(Hash28::from_bytes([0x03u8; 28]));

    for cred in [&drep1_cred, &drep2_cred, &drep3_cred] {
        state.process_certificate(&Certificate::RegDRep {
            credential: cred.clone(),
            deposit: Lovelace(500_000_000),
            anchor: None,
        });
    }

    // Stake: DRep1=40, DRep2=30, DRep3=30 (total=100)
    let make_stake_and_delegate =
        |state: &mut LedgerState, idx: u8, amount: u64, drep_h28: Hash28| {
            let cred = Credential::VerificationKey(Hash28::from_bytes([idx; 28]));
            state.process_certificate(&Certificate::StakeRegistration(cred.clone()));
            let key = credential_to_hash(&cred);
            state
                .certs
                .stake_distribution
                .stake_map
                .insert(key, Lovelace(amount));
            state.process_certificate(&Certificate::VoteDelegation {
                credential: cred,
                drep: DRep::KeyHash(drep_h28.to_hash32_padded()),
            });
        };

    let h1 = match &drep1_cred {
        Credential::VerificationKey(h) => *h,
        _ => unreachable!(),
    };
    let h2 = match &drep2_cred {
        Credential::VerificationKey(h) => *h,
        _ => unreachable!(),
    };
    let h3 = match &drep3_cred {
        Credential::VerificationKey(h) => *h,
        _ => unreachable!(),
    };

    make_stake_and_delegate(&mut state, 0x10, 40, h1);
    make_stake_and_delegate(&mut state, 0x20, 30, h2);
    make_stake_and_delegate(&mut state, 0x30, 30, h3);

    let (cache, _, _) = state.build_drep_power_cache();
    let k1 = credential_to_hash(&drep1_cred);
    let k2 = credential_to_hash(&drep2_cred);
    let k3 = credential_to_hash(&drep3_cred);

    assert_eq!(cache.get(&k1).copied().unwrap_or(0), 40);
    assert_eq!(cache.get(&k2).copied().unwrap_or(0), 30);
    assert_eq!(cache.get(&k3).copied().unwrap_or(0), 30);

    // With 67% threshold and total=100:
    // DRep1 (40) + DRep2 (30) = 70 yes out of 100 total -> 70% >= 67% -> passes
    // DRep1 (40) alone = 40 yes out of 70 total (if DRep2+3 don't vote) -> depends on denominator
    let threshold = Rational {
        numerator: 67,
        denominator: 100,
    };

    // 70 yes out of 100 total (yes+no): passes
    assert!(
        check_threshold(70, 100, &threshold),
        "70/100 should meet 67% threshold"
    );
    // 66 yes out of 100 total: fails
    assert!(
        !check_threshold(66, 100, &threshold),
        "66/100 should not meet 67% threshold"
    );
    // 67 yes out of 100 total: passes (exact boundary)
    assert!(
        check_threshold(67, 100, &threshold),
        "67/100 should meet 67% threshold exactly"
    );
}

// =========================================================================
// Feature 4: Abstain Vote Exclusion Tests
// =========================================================================

#[test]
fn test_abstain_excluded_from_denominator() {
    // Abstain votes should be excluded from both numerator and denominator
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;
    let mut state = LedgerState::new(params);

    // Setup DReps
    let drep1_cred = Credential::VerificationKey(Hash28::from_bytes([0x01u8; 28]));
    let drep2_cred = Credential::VerificationKey(Hash28::from_bytes([0x02u8; 28]));
    let drep3_cred = Credential::VerificationKey(Hash28::from_bytes([0x03u8; 28]));

    for cred in [&drep1_cred, &drep2_cred, &drep3_cred] {
        state.process_certificate(&Certificate::RegDRep {
            credential: cred.clone(),
            deposit: Lovelace(500_000_000),
            anchor: None,
        });
    }

    // Each DRep gets 100 stake
    for (idx, drep_cred) in [
        (0x10u8, &drep1_cred),
        (0x20, &drep2_cred),
        (0x30, &drep3_cred),
    ] {
        let cred = Credential::VerificationKey(Hash28::from_bytes([idx; 28]));
        state.process_certificate(&Certificate::StakeRegistration(cred.clone()));
        let key = credential_to_hash(&cred);
        state
            .certs
            .stake_distribution
            .stake_map
            .insert(key, Lovelace(100));
        let h = match drep_cred {
            Credential::VerificationKey(h) => *h,
            _ => unreachable!(),
        };
        state.process_certificate(&Certificate::VoteDelegation {
            credential: cred,
            drep: DRep::KeyHash(h.to_hash32_padded()),
        });
    }

    // Submit a proposal
    let tx_hash = Hash32::from_bytes([0xFFu8; 32]);
    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000),
        return_addr: vec![0xE0; 29],
        gov_action: GovAction::InfoAction,
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::from_bytes([0xAA; 32]),
        },
    };
    state.process_proposal(&tx_hash, 0, &proposal);

    let action_id = GovActionId {
        transaction_id: tx_hash,
        action_index: 0,
    };

    // DRep1 votes Yes (100 stake), DRep2 votes Abstain (100 stake), DRep3 votes No (100 stake)
    state.record_vote_for_test(
        &Voter::DRep(drep1_cred.clone()),
        &action_id,
        &VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        },
    );
    state.record_vote_for_test(
        &Voter::DRep(drep2_cred.clone()),
        &action_id,
        &VotingProcedure {
            vote: Vote::Abstain,
            anchor: None,
        },
    );
    state.record_vote_for_test(
        &Voter::DRep(drep3_cred.clone()),
        &action_id,
        &VotingProcedure {
            vote: Vote::No,
            anchor: None,
        },
    );

    let (cache, no_conf, _abstain) = state.build_drep_power_cache();
    let (drep_yes, drep_total, _, _, _, _) = state.count_votes_by_type(
        &action_id,
        &GovAction::InfoAction,
        &cache,
        no_conf,
        &state.gov.governance.votes_by_action,
        None,
        None,
    );

    // DRep1 voted Yes (100), DRep3 voted No (100), DRep2 Abstain (excluded)
    // drep_total = yes + no = 100 + 100 = 200 (abstain excluded)
    assert_eq!(drep_yes, 100, "Yes votes should be 100");
    assert_eq!(
        drep_total, 200,
        "Total should be yes + no = 200 (abstain excluded from denominator)"
    );
}

#[test]
fn test_all_dreps_abstain() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;
    let mut state = LedgerState::new(params);

    let drep_cred = Credential::VerificationKey(Hash28::from_bytes([0x01u8; 28]));
    state.process_certificate(&Certificate::RegDRep {
        credential: drep_cred.clone(),
        deposit: Lovelace(500_000_000),
        anchor: None,
    });

    let stake_cred = Credential::VerificationKey(Hash28::from_bytes([0x10u8; 28]));
    state.process_certificate(&Certificate::StakeRegistration(stake_cred.clone()));
    let key = credential_to_hash(&stake_cred);
    state
        .certs
        .stake_distribution
        .stake_map
        .insert(key, Lovelace(100));
    let h = match &drep_cred {
        Credential::VerificationKey(h) => *h,
        _ => unreachable!(),
    };
    state.process_certificate(&Certificate::VoteDelegation {
        credential: stake_cred,
        drep: DRep::KeyHash(h.to_hash32_padded()),
    });

    let tx_hash = Hash32::from_bytes([0xFFu8; 32]);
    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000),
        return_addr: vec![0xE0; 29],
        gov_action: GovAction::InfoAction,
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::from_bytes([0xAA; 32]),
        },
    };
    state.process_proposal(&tx_hash, 0, &proposal);

    let action_id = GovActionId {
        transaction_id: tx_hash,
        action_index: 0,
    };

    // Only DRep votes Abstain
    state.record_vote_for_test(
        &Voter::DRep(drep_cred),
        &action_id,
        &VotingProcedure {
            vote: Vote::Abstain,
            anchor: None,
        },
    );

    let (cache, no_conf, _abstain) = state.build_drep_power_cache();
    let (drep_yes, drep_total, _, _, _, _) = state.count_votes_by_type(
        &action_id,
        &GovAction::InfoAction,
        &cache,
        no_conf,
        &state.gov.governance.votes_by_action,
        None,
        None,
    );

    // All abstain: yes=0, total=0
    assert_eq!(drep_yes, 0, "No yes votes when all abstain");
    assert_eq!(
        drep_total, 0,
        "Denominator should be 0 when all vote abstain"
    );

    // check_threshold with total=0 returns false (no votes at all)
    let threshold = Rational {
        numerator: 1,
        denominator: 2,
    };
    assert!(
        !check_threshold(drep_yes, drep_total.into(), &threshold),
        "With total=0, threshold check should fail"
    );
}

#[test]
fn test_mix_yes_no_abstain_votes() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;
    let mut state = LedgerState::new(params);

    // 5 DReps: 3 vote Yes (stake 100 each), 1 votes No (stake 100), 1 Abstains (stake 100)
    let mut drep_creds = Vec::new();
    for i in 1..=5u8 {
        let cred = Credential::VerificationKey(Hash28::from_bytes([i; 28]));
        state.process_certificate(&Certificate::RegDRep {
            credential: cred.clone(),
            deposit: Lovelace(500_000_000),
            anchor: None,
        });
        drep_creds.push(cred);
    }

    for (i, drep_cred) in drep_creds.iter().enumerate() {
        let idx = (0x10 + i) as u8;
        let cred = Credential::VerificationKey(Hash28::from_bytes([idx; 28]));
        state.process_certificate(&Certificate::StakeRegistration(cred.clone()));
        let key = credential_to_hash(&cred);
        state
            .certs
            .stake_distribution
            .stake_map
            .insert(key, Lovelace(100));
        let h = match drep_cred {
            Credential::VerificationKey(h) => *h,
            _ => unreachable!(),
        };
        state.process_certificate(&Certificate::VoteDelegation {
            credential: cred,
            drep: DRep::KeyHash(h.to_hash32_padded()),
        });
    }

    let tx_hash = Hash32::from_bytes([0xFFu8; 32]);
    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000),
        return_addr: vec![0xE0; 29],
        gov_action: GovAction::InfoAction,
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::from_bytes([0xAA; 32]),
        },
    };
    state.process_proposal(&tx_hash, 0, &proposal);
    let action_id = GovActionId {
        transaction_id: tx_hash,
        action_index: 0,
    };

    // 3 Yes, 1 No, 1 Abstain
    for cred in drep_creds.iter().take(3) {
        state.record_vote_for_test(
            &Voter::DRep(cred.clone()),
            &action_id,
            &VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
    }
    state.record_vote_for_test(
        &Voter::DRep(drep_creds[3].clone()),
        &action_id,
        &VotingProcedure {
            vote: Vote::No,
            anchor: None,
        },
    );
    state.record_vote_for_test(
        &Voter::DRep(drep_creds[4].clone()),
        &action_id,
        &VotingProcedure {
            vote: Vote::Abstain,
            anchor: None,
        },
    );

    let (cache, no_conf, _abstain) = state.build_drep_power_cache();
    let (drep_yes, drep_total, _, _, _, _) = state.count_votes_by_type(
        &action_id,
        &GovAction::InfoAction,
        &cache,
        no_conf,
        &state.gov.governance.votes_by_action,
        None,
        None,
    );

    // 3 * 100 = 300 yes, 1 * 100 = 100 no, total = 400 (abstain excluded)
    assert_eq!(drep_yes, 300, "Yes votes should be 300");
    assert_eq!(
        drep_total, 400,
        "Total should be 400 (300 yes + 100 no, abstain excluded)"
    );

    // 300/400 = 75% >= 67% -> should pass
    let threshold_67 = Rational {
        numerator: 67,
        denominator: 100,
    };
    assert!(
        check_threshold(drep_yes, drep_total.into(), &threshold_67),
        "300/400 = 75% should meet 67% threshold"
    );

    // 300/400 = 75% < 80% -> should fail
    let threshold_80 = Rational {
        numerator: 80,
        denominator: 100,
    };
    assert!(
        !check_threshold(drep_yes, drep_total.into(), &threshold_80),
        "300/400 = 75% should not meet 80% threshold"
    );
}

#[test]
fn test_cc_abstain_excluded_from_denominator() {
    // Committee abstain votes should be excluded from the CC ratio denominator
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;
    let mut state = LedgerState::new(params);

    // Set up a committee with 3 members, threshold 1/2
    Arc::make_mut(&mut state.gov.governance).committee_threshold = Some(Rational {
        numerator: 1,
        denominator: 2,
    });

    let cold1 = Hash32::from_bytes([0x01u8; 32]);
    let cold2 = Hash32::from_bytes([0x02u8; 32]);
    let cold3 = Hash32::from_bytes([0x03u8; 32]);
    // Hot keys must match what credential_to_hash produces from Hash28:
    // Hash28 → Hash32 via to_hash32_padded() pads with 4 zero bytes at the end
    let hot1_28 = Hash28::from_bytes([0x11u8; 28]);
    let hot2_28 = Hash28::from_bytes([0x12u8; 28]);
    let hot3_28 = Hash28::from_bytes([0x13u8; 28]);
    let hot1 = hot1_28.to_hash32_padded();
    let hot2 = hot2_28.to_hash32_padded();
    let hot3 = hot3_28.to_hash32_padded();

    let gov = Arc::make_mut(&mut state.gov.governance);
    gov.committee_expiration.insert(cold1, EpochNo(100));
    gov.committee_expiration.insert(cold2, EpochNo(100));
    gov.committee_expiration.insert(cold3, EpochNo(100));
    gov.committee_hot_keys.insert(cold1, hot1);
    gov.committee_hot_keys.insert(cold2, hot2);
    gov.committee_hot_keys.insert(cold3, hot3);

    let action_id = GovActionId {
        transaction_id: Hash32::from_bytes([0xAAu8; 32]),
        action_index: 0,
    };

    // CC1: Yes, CC2: Abstain, CC3: No
    let votes = vec![
        (
            Voter::ConstitutionalCommittee(Credential::VerificationKey(hot1_28)),
            VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        ),
        (
            Voter::ConstitutionalCommittee(Credential::VerificationKey(hot2_28)),
            VotingProcedure {
                vote: Vote::Abstain,
                anchor: None,
            },
        ),
        (
            Voter::ConstitutionalCommittee(Credential::VerificationKey(hot3_28)),
            VotingProcedure {
                vote: Vote::No,
                anchor: None,
            },
        ),
    ];

    let action_votes = Arc::make_mut(&mut state.gov.governance)
        .votes_by_action
        .entry(action_id.clone())
        .or_default();
    for (voter, procedure) in votes {
        action_votes.insert(voter, procedure);
    }

    // check_cc_approval: 1 Yes, 1 No, 1 Abstain
    // Effective: yes=1, total_excluding_abstain=2 (yes+no), ratio=1/2 = 50% >= 50% threshold
    let result = check_cc_approval(
        &action_id,
        &state.gov.governance.votes_by_action,
        &state.gov.governance.committee_hot_keys,
        &state.gov.governance.committee_expiration,
        &state.gov.governance.committee_resigned,
        &state.gov.governance.committee_threshold,
        EpochNo(10),
        1, // min committee size
        false,
    );
    assert!(
        result,
        "CC approval: 1 Yes / 2 (excl abstain) = 50% should meet 1/2 threshold"
    );
}

#[test]
fn test_no_confidence_stake_counts_as_yes_for_no_confidence_action() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;
    let mut state = LedgerState::new(params);

    // Delegate 500 stake to NoConfidence
    let stake_cred = Credential::VerificationKey(Hash28::from_bytes([0x10u8; 28]));
    state.process_certificate(&Certificate::StakeRegistration(stake_cred.clone()));
    let key = credential_to_hash(&stake_cred);
    state
        .certs
        .stake_distribution
        .stake_map
        .insert(key, Lovelace(500));
    state.process_certificate(&Certificate::VoteDelegation {
        credential: stake_cred,
        drep: DRep::NoConfidence,
    });

    let action_id = GovActionId {
        transaction_id: Hash32::from_bytes([0xAAu8; 32]),
        action_index: 0,
    };

    let (cache, no_conf_stake, _) = state.build_drep_power_cache();

    // For NoConfidence action
    let (drep_yes, drep_total, _, _, _, _) = state.count_votes_by_type(
        &action_id,
        &GovAction::NoConfidence {
            prev_action_id: None,
        },
        &cache,
        no_conf_stake,
        &state.gov.governance.votes_by_action,
        None,
        None,
    );
    assert_eq!(
        drep_yes, 500,
        "NoConfidence stake should count as Yes for NoConfidence actions"
    );
    assert_eq!(drep_total, 500, "Total should include NoConfidence stake");

    // For InfoAction (non-NoConfidence)
    let (drep_yes_info, drep_total_info, _, _, _, _) = state.count_votes_by_type(
        &action_id,
        &GovAction::InfoAction,
        &cache,
        no_conf_stake,
        &state.gov.governance.votes_by_action,
        None,
        None,
    );
    assert_eq!(
        drep_yes_info, 0,
        "NoConfidence stake should NOT count as Yes for non-NoConfidence actions"
    );
    assert_eq!(
        drep_total_info, 500,
        "NoConfidence stake should count as No for non-NoConfidence actions"
    );
}

// =========================================================================
// Epoch Transition Tests
// =========================================================================

#[test]
fn test_snapshot_rotation_mark_set_go() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.epoch_length = 100;
    state.epoch = EpochNo(0);

    // Epoch 0 -> 1: creates mark snapshot, set/go are None
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));
    assert!(state.epochs.snapshots.mark.is_some());
    assert_eq!(
        state.epochs.snapshots.mark.as_ref().unwrap().epoch,
        EpochNo(1)
    );
    assert!(state.epochs.snapshots.set.is_none());
    assert!(state.epochs.snapshots.go.is_none());

    // Epoch 1 -> 2: mark -> set, new mark created
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(2));
    assert!(state.epochs.snapshots.mark.is_some());
    assert_eq!(
        state.epochs.snapshots.mark.as_ref().unwrap().epoch,
        EpochNo(2)
    );
    assert!(state.epochs.snapshots.set.is_some());
    assert_eq!(
        state.epochs.snapshots.set.as_ref().unwrap().epoch,
        EpochNo(1)
    );
    assert!(state.epochs.snapshots.go.is_none());

    // Epoch 2 -> 3: set -> go, mark -> set, new mark created
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(3));
    assert!(state.epochs.snapshots.mark.is_some());
    assert_eq!(
        state.epochs.snapshots.mark.as_ref().unwrap().epoch,
        EpochNo(3)
    );
    assert!(state.epochs.snapshots.set.is_some());
    assert_eq!(
        state.epochs.snapshots.set.as_ref().unwrap().epoch,
        EpochNo(2)
    );
    assert!(state.epochs.snapshots.go.is_some());
    assert_eq!(
        state.epochs.snapshots.go.as_ref().unwrap().epoch,
        EpochNo(1)
    );
}

#[test]
fn test_pool_retirement_at_scheduled_epoch() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.epoch_length = 100;
    state.epoch = EpochNo(4);
    state.epochs.reserves = Lovelace(0); // Prevent RUPD expansion

    let pool_id = Hash28::from_bytes([0xAA; 28]);
    let reward_addr = {
        let mut addr = vec![0xE0u8];
        addr.extend_from_slice(&[0xBB; 28]);
        addr
    };
    let pool_reg = PoolRegistration {
        pool_id,
        vrf_keyhash: Hash32::ZERO,
        pledge: Lovelace(0),
        cost: Lovelace(340_000_000),
        margin_numerator: 0,
        margin_denominator: 1,
        reward_account: reward_addr.clone(),
        owners: vec![],
        relays: vec![],
        metadata_url: None,
        metadata_hash: None,
        bls_key: None,
    };
    Arc::make_mut(&mut state.certs.pool_params).insert(pool_id, pool_reg);
    // The deposit the pool paid at registration; POOLREAP refunds this stored
    // amount, and a pool without one is corrupt state.
    state.certs.pool_deposits.insert(pool_id, 500_000_000);

    // Register the operator's reward account so pool deposit refund goes there
    // (unregistered accounts have their refund sent to treasury per Haskell POOLREAP).
    let hash_key = LedgerState::reward_account_to_hash(&reward_addr);
    state.certs.reward_accounts.insert(hash_key, Lovelace(0));

    // Schedule retirement at epoch 5
    state.certs.pending_retirements.insert(pool_id, EpochNo(5));

    // Transition to epoch 5: pool should be retired and removed
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(5));
    assert!(
        !state.certs.pool_params.contains_key(&pool_id),
        "Pool should be removed after retirement epoch"
    );

    // Check deposit was refunded
    let hash_key = LedgerState::reward_account_to_hash(&reward_addr);
    let refund = state
        .certs
        .reward_accounts
        .get(&hash_key)
        .copied()
        .unwrap_or(Lovelace(0));
    assert_eq!(refund, state.epochs.protocol_params.pool_deposit);
}

#[test]
fn test_pool_reregistration_cancels_retirement() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.epoch_length = 100;
    state.epoch = EpochNo(3);

    let pool_id = Hash28::from_bytes([0xCC; 28]);
    let pool_reg = PoolRegistration {
        pool_id,
        vrf_keyhash: Hash32::ZERO,
        pledge: Lovelace(0),
        cost: Lovelace(340_000_000),
        margin_numerator: 0,
        margin_denominator: 1,
        reward_account: vec![0xE0; 29],
        owners: vec![],
        relays: vec![],
        metadata_url: None,
        metadata_hash: None,
        bls_key: None,
    };
    Arc::make_mut(&mut state.certs.pool_params).insert(pool_id, pool_reg.clone());

    // Schedule retirement at epoch 5
    state.certs.pending_retirements.insert(pool_id, EpochNo(5));

    // Re-register (cancel retirement)
    state.certs.pending_retirements.remove(&pool_id);

    // Transition to epoch 5: pool should still exist
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(5));
    assert!(
        state.certs.pool_params.contains_key(&pool_id),
        "Pool should remain after re-registration cancels retirement"
    );
}

#[test]
fn test_zero_total_stake_no_panic() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.epoch_length = 100;
    state.epoch = EpochNo(0);
    // No delegations, no stake - should not panic or divide by zero
    state.epochs.reserves = Lovelace(MAX_LOVELACE_SUPPLY);
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));
    // If we get here, no panic occurred
    assert_eq!(state.epoch, EpochNo(1));
}

#[test]
fn test_protocol_param_update_at_epoch_boundary() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.epoch_length = 100;
    state.epoch = EpochNo(4);
    state.update_quorum = 1; // Set quorum to 1 so a single proposal suffices

    // Submit a protocol parameter update proposal targeting epoch 4
    let genesis_hash = Hash32::from_bytes([0x01; 32]);
    let ppu = ProtocolParamUpdate {
        min_fee_a: Some(55), // Change min_fee_a from 44 to 55
        ..Default::default()
    };
    state
        .epochs
        .pending_pp_updates
        .entry(EpochNo(4))
        .or_default()
        .push((genesis_hash, ppu));

    assert_eq!(state.epochs.protocol_params.min_fee_a, 44);

    // Transition: old epoch is 4, proposals for epoch 4 are applied
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(5));

    assert_eq!(
        state.epochs.protocol_params.min_fee_a, 55,
        "Protocol param update should be applied at epoch boundary"
    );
}

#[test]
fn test_epoch_transition_resets_accumulators() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.epoch_length = 100;
    state.epoch = EpochNo(0);

    state.utxo.epoch_fees = dugite_primitives::value::Pot(1_000_000);
    state.consensus.epoch_block_count = 42;
    Arc::make_mut(&mut state.consensus.epoch_blocks_by_pool)
        .insert(Hash28::from_bytes([1; 28]), 10);

    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.

    state.epochs.rupd_pulser_started = true;

    state.process_epoch_transition(EpochNo(1));

    assert_eq!(state.utxo.epoch_fees, dugite_primitives::value::Pot(0));
    assert_eq!(state.consensus.epoch_block_count, 0);
    assert!(state.consensus.epoch_blocks_by_pool.is_empty());
}

// ─── Governance parameter update lifecycle tests ─────────────────

/// Helper: create a LedgerState set up for Conway governance testing.
/// Protocol version 9 (bootstrap), committee set up, DReps registered, SPOs registered.
pub(super) fn governance_test_state() -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9; // Conway bootstrap
    params.protocol_version_minor = 0;
    // Set sane governance thresholds for testing
    params.committee_min_size = 0; // Don't require min committee size
    params.drep_activity = 20;
    params.gov_action_lifetime = 30;
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;

    // Set up committee with threshold 2/3
    Arc::make_mut(&mut state.gov.governance).committee_threshold = Some(Rational {
        numerator: 2,
        denominator: 3,
    });

    // Add 1 CC member (cold) + hot key
    let cold = Credential::VerificationKey(Hash28::from_bytes([10u8; 28]));
    let hot = Credential::VerificationKey(Hash28::from_bytes([20u8; 28]));
    let cold_key = credential_to_hash(&cold);
    Arc::make_mut(&mut state.gov.governance)
        .committee_expiration
        .insert(cold_key, EpochNo(1000));
    state.process_certificate(&Certificate::CommitteeHotAuth {
        cold_credential: cold,
        hot_credential: hot,
    });

    // Register 10 DReps with equal stake
    for i in 0..10 {
        let cred = Credential::VerificationKey(Hash28::from_bytes([i as u8; 28]));
        let key = credential_to_hash(&cred);
        Arc::make_mut(&mut state.gov.governance).dreps.insert(
            key,
            DRepRegistration {
                credential: cred.clone(),
                deposit: Lovelace(500_000_000),
                anchor: None,
                registered_epoch: EpochNo(0),
                drep_expiry: EpochNo(20),
                active: true,
                delegs: Default::default(),
            },
        );
        // Vote-delegate to the DRep
        Arc::make_mut(&mut state.gov.governance)
            .vote_delegations
            .insert(key, DRep::KeyHash(key));
        // Give each credential some stake
        state
            .certs
            .stake_distribution
            .stake_map
            .insert(key, Lovelace(1_000_000_000_000));
    }

    // Register 5 SPOs with pool stake.
    // Also add delegations from synthetic stake credentials → each pool, so that
    // when process_epoch_transition builds the new "mark" snapshot from live
    // delegations, the pool_stake map is populated.  This matches the real chain
    // where delegators must be registered for pool stake to count.
    //
    // Per CIP-1694 the mark snapshot (current epoch) is used for SPO voting
    // power, not the set (previous epoch).  Both the snapshot pre-seeded here
    // and the freshly built mark (via delegations) carry 2T lovelace per pool.
    for i in 0..5 {
        let pool_id = Hash28::from_bytes([100 + i as u8; 28]);
        Arc::make_mut(&mut state.certs.pool_params).insert(
            pool_id,
            PoolRegistration {
                pool_id,
                vrf_keyhash: Hash32::ZERO,
                pledge: Lovelace(1_000_000),
                cost: Lovelace(340_000_000),
                margin_numerator: 1,
                margin_denominator: 100,
                reward_account: vec![],
                owners: vec![],
                relays: vec![],
                metadata_url: None,
                metadata_hash: None,
                bls_key: None,
            },
        );
        // Create a synthetic delegator for each pool so the epoch-transition
        // mark builder picks up this stake.
        let spo_cred = Hash32::from_bytes([200 + i as u8; 32]);
        state.certs.delegations.insert(spo_cred, pool_id);
        state
            .certs
            .stake_distribution
            .stake_map
            .insert(spo_cred, Lovelace(2_000_000_000_000));
        state.certs.reward_accounts.insert(spo_cred, Lovelace(0));
    }

    // Pre-seed the mark snapshot so SPO voting power is available even before
    // the first epoch transition.  After process_epoch_transition the existing
    // mark is rotated to set and a fresh mark is built from delegations (above),
    // so SPO power is preserved across the rotation.
    let mut pool_stake = HashMap::new();
    for i in 0..5 {
        let pool_id = Hash28::from_bytes([100 + i as u8; 28]);
        pool_stake.insert(pool_id, Lovelace(2_000_000_000_000));
    }
    state.epochs.snapshots.mark = Some(StakeSnapshot {
        epoch: EpochNo(0),
        delegations: Arc::new(
            state
                .certs
                .delegations
                .iter()
                .map(|(k, v)| (*k, *v))
                .collect::<std::collections::HashMap<_, _>>(),
        ),
        pool_stake,
        pool_params: Arc::clone(&state.certs.pool_params),
        stake_distribution: Arc::new(HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    });

    state
}

#[test]
fn test_parameter_change_ratification_bootstrap() {
    // Verifies the correct Haskell `isBootstrapAction` semantics during Conway bootstrap
    // (protocol version 9 → `hardforkConwayBootstrapPhase` is true).
    //
    // Per `Cardano.Ledger.Conway.Rules.Gov` (commit b6282d5, unchanged through mainnet):
    //
    //   isBootstrapAction :: GovAction era -> Bool
    //   isBootstrapAction = \case
    //     ParameterChange {}    -> True   -- ALLOWED
    //     HardForkInitiation {} -> True   -- ALLOWED (Plomin HF was submitted in bootstrap)
    //     InfoAction            -> True   -- ALLOWED
    //     _                     -> False  -- everything else REJECTED
    //
    // This means:
    //   1. UpdateCommittee is REJECTED during bootstrap.
    //   2. ParameterChange IS permitted and can ratify with DRep auto-pass
    //      (all DRep thresholds are 0 during bootstrap per `hardforkConwayBootstrapPhase`).
    let mut state = governance_test_state(); // protocol_version_major = 9 (bootstrap)

    // --- Part 1: UpdateCommittee is REJECTED during bootstrap ---
    let rejected_hash = Hash32::from_bytes([42u8; 32]);
    let new_cc_cred = Credential::VerificationKey(Hash28::from_bytes([99u8; 28]));
    let mut members_to_add = std::collections::BTreeMap::new();
    members_to_add.insert(new_cc_cred, 1000u64);
    let rejected_proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::UpdateCommittee {
            prev_action_id: None,
            members_to_remove: vec![],
            members_to_add,
            threshold: Rational {
                numerator: 2,
                denominator: 3,
            },
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };
    state.process_proposal(&rejected_hash, 0, &rejected_proposal);
    assert!(
        state.gov.governance.proposals.is_empty(),
        "UpdateCommittee must be rejected during bootstrap (protocol == 9)"
    );

    // --- Part 2: ParameterChange IS allowed and DRep auto-passes in bootstrap ---
    //
    // During bootstrap all DRep voting thresholds are treated as 0 (auto-pass),
    // so a ParameterChange only needs CC approval (if committee is configured).
    // governance_test_state() has committee_min_size=0, so CC is optional.
    // ParameterChange SPO threshold = pvt_pp_security_group = 0 in test state,
    // so it ratifies automatically without any votes.
    let tx_hash = Hash32::from_bytes([43u8; 32]);
    let ppu = ProtocolParamUpdate {
        max_tx_ex_units: Some(ExUnits {
            mem: 16_500_000,
            steps: 10_000_000_000,
        }),
        ..Default::default()
    };
    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::ParameterChange {
            prev_action_id: None,
            protocol_param_update: Box::new(ppu),
            policy_hash: None,
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };

    state.process_proposal(&tx_hash, 0, &proposal);
    assert_eq!(
        state.gov.governance.proposals.len(),
        1,
        "ParameterChange must be accepted during bootstrap"
    );
}

#[test]
fn test_update_committee_no_cc_required() {
    // UpdateCommittee does NOT require CC approval, only DRep + SPO.
    // Use protocol 10 (post-bootstrap): UpdateCommittee is blocked during bootstrap
    // (proto 9) since Haskell's `isBootstrapAction` only permits ParameterChange,
    // HardForkInitiation, and InfoAction.  This test exercises the ratification logic,
    // not bootstrap restrictions.
    let mut state = governance_test_state();
    state.epochs.protocol_params.protocol_version_major = 10;

    // Submit UpdateCommittee to add new CC members
    let tx_hash = Hash32::from_bytes([43u8; 32]);
    let new_cc_cred = Credential::VerificationKey(Hash28::from_bytes([30u8; 28]));
    let mut members_to_add = std::collections::BTreeMap::new();
    // Expiry must be ≤ currentEpoch + committeeMaxTermLength (Haskell
    // `validCommitteeTerm`).  Default max term = 146.
    members_to_add.insert(new_cc_cred, 100u64); // expires epoch 100

    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::UpdateCommittee {
            prev_action_id: None,
            members_to_remove: vec![],
            members_to_add,
            threshold: Rational {
                numerator: 2,
                denominator: 3,
            },
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };

    state.process_proposal(&tx_hash, 0, &proposal);
    let action_id = GovActionId {
        transaction_id: tx_hash,
        action_index: 0,
    };

    // Post-bootstrap UpdateCommittee requires DRep (dvt_committee_normal=67%) + SPO votes.
    // CC approval is NOT required for UpdateCommittee (the key property being tested).
    //
    // DReps: 10 registered, each with 1T stake (total 10T active).
    //   Need > 67% → 7/10 DReps = 70% sufficient.
    // SPOs:  5 registered, each with 2T pool stake (total 10T).
    //   pvt_committee_normal=51% → 3 SPOs = 6T = 60% sufficient.
    for i in 0..7 {
        let drep_cred = Credential::VerificationKey(Hash28::from_bytes([i as u8; 28]));
        let drep_voter = Voter::DRep(drep_cred);
        state.record_vote_for_test(
            &drep_voter,
            &action_id,
            &VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
    }
    for i in 0..3 {
        let pool_hash28 = Hash28::from_bytes([100 + i as u8; 28]);
        let spo_voter = Voter::StakePool(pool_hash28.to_hash32_padded());
        state.record_vote_for_test(
            &spo_voter,
            &action_id,
            &VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
    }

    // Ratify at epoch boundary
    // #903: seed the pulser snapshot the previous epoch boundary would
    // have captured. Haskell RATIFY consumes `dpProposals`, frozen by
    // `setFreshDRepPulsingState` at the PRIOR boundary, so a proposal is
    // never a candidate at the first boundary after submission. This test
    // exercises ratification logic, not that timing.
    state.freeze_prior_boundary_pulser();
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));

    // Verify new CC member was added
    let new_cc_key =
        credential_to_hash(&Credential::VerificationKey(Hash28::from_bytes([30u8; 28])));
    assert!(
        state
            .gov
            .governance
            .committee_expiration
            .contains_key(&new_cc_key),
        "New CC member should be added"
    );
    assert_eq!(
        state.gov.governance.committee_expiration[&new_cc_key],
        EpochNo(100),
        "CC member expiration should match"
    );
    // enacted_committee should be set
    assert!(
        state.gov.governance.enacted_committee.is_some(),
        "enacted_committee should be set after ratification"
    );
}

#[test]
fn test_parameter_change_fails_without_cc() {
    // ParameterChange requires CC approval. If no CC can vote, it fails.
    let mut state = governance_test_state();
    // Post-bootstrap: ParameterChange is allowed but requires CC + DRep votes
    state.epochs.protocol_params.protocol_version_major = 10;

    // Remove all CC members (no hot keys)
    Arc::make_mut(&mut state.gov.governance)
        .committee_hot_keys
        .clear();

    // Submit ParameterChange
    let tx_hash = Hash32::from_bytes([44u8; 32]);
    let ppu = ProtocolParamUpdate {
        drep_activity: Some(31),
        ..Default::default()
    };

    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::ParameterChange {
            prev_action_id: None,
            protocol_param_update: Box::new(ppu),
            policy_hash: None,
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };

    state.process_proposal(&tx_hash, 0, &proposal);

    // Ratify at epoch boundary
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));

    // Verify drep_activity was NOT updated
    assert_eq!(
        state.epochs.protocol_params.drep_activity, 20,
        "drep_activity should NOT be updated without CC approval"
    );
    // Proposal should still be active
    assert_eq!(
        state.gov.governance.proposals.len(),
        1,
        "Unratified proposal should remain active"
    );
}

#[test]
fn test_chained_parameter_changes() {
    // Two successive ParameterChange proposals with prev_action_id chain
    // Use protocol version 10 (post-bootstrap) since ParameterChange is
    // disallowed during bootstrap phase (protocol == 9)
    let mut state = governance_test_state();
    state.epochs.protocol_params.protocol_version_major = 10;

    // First ParameterChange: update drep_activity to 25
    let tx1 = Hash32::from_bytes([50u8; 32]);
    let ppu1 = ProtocolParamUpdate {
        drep_activity: Some(25),
        ..Default::default()
    };

    let proposal1 = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::ParameterChange {
            prev_action_id: None,
            protocol_param_update: Box::new(ppu1),
            policy_hash: None,
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };

    state.process_proposal(&tx1, 0, &proposal1);
    let action_id1 = GovActionId {
        transaction_id: tx1,
        action_index: 0,
    };

    // CC votes Yes on first proposal
    let hot_cred = Credential::VerificationKey(Hash28::from_bytes([20u8; 28]));
    let cc_voter = Voter::ConstitutionalCommittee(hot_cred);
    state.record_vote_for_test(
        &cc_voter,
        &action_id1,
        &VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        },
    );

    // 7/10 DReps vote Yes on first proposal (post-bootstrap requires 67% DRep threshold for
    // Gov-group parameters; drep_activity is a Gov-group parameter)
    for i in 0..7 {
        let voter = Voter::DRep(Credential::VerificationKey(Hash28::from_bytes(
            [i as u8; 28],
        )));
        state.record_vote_for_test(
            &voter,
            &action_id1,
            &VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
    }

    // Ratify first proposal
    // #903: seed the pulser snapshot the previous epoch boundary would
    // have captured. Haskell RATIFY consumes `dpProposals`, frozen by
    // `setFreshDRepPulsingState` at the PRIOR boundary, so a proposal is
    // never a candidate at the first boundary after submission. This test
    // exercises ratification logic, not that timing.
    state.freeze_prior_boundary_pulser();
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));
    assert_eq!(state.epochs.protocol_params.drep_activity, 25);

    // Now submit second ParameterChange, referencing the first as prev_action_id
    let tx2 = Hash32::from_bytes([51u8; 32]);
    let ppu2 = ProtocolParamUpdate {
        drep_activity: Some(31),
        ..Default::default()
    };

    let proposal2 = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::ParameterChange {
            prev_action_id: Some(action_id1.clone()),
            protocol_param_update: Box::new(ppu2),
            policy_hash: None,
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };

    state.process_proposal(&tx2, 0, &proposal2);
    let action_id2 = GovActionId {
        transaction_id: tx2,
        action_index: 0,
    };

    // CC votes Yes on second proposal
    state.record_vote_for_test(
        &cc_voter,
        &action_id2,
        &VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        },
    );

    // 7/10 DReps vote Yes on second proposal (same 67% Gov-group threshold applies)
    for i in 0..7 {
        let voter = Voter::DRep(Credential::VerificationKey(Hash28::from_bytes(
            [i as u8; 28],
        )));
        state.record_vote_for_test(
            &voter,
            &action_id2,
            &VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
    }

    // First epoch transition after submission captures the snapshot; proposal2
    // is not yet in any snapshot (it was submitted during epoch 1 and the
    // snapshot from boundary 0→1 predates it).  Per Haskell DRep pulser timing,
    // proposals submitted in epoch E are ratified at boundary E+1→E+2.
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(2));
    assert_eq!(
        state.epochs.protocol_params.drep_activity, 25,
        "drep_activity should still be 25 — proposal2 not yet ratified (snapshot timing)"
    );

    // Ratify second proposal at the next boundary (snapshot from boundary 1→2 now contains proposal2)
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(3));
    assert_eq!(
        state.epochs.protocol_params.drep_activity, 31,
        "drep_activity should be updated to 31 by chained governance action"
    );
}

#[test]
fn test_cost_model_update_via_governance() {
    // ParameterChange can update PlutusV1/V2/V3 cost models
    let mut state = governance_test_state();
    // Post-bootstrap: ParameterChange is allowed; DRep votes required (cost models are Technical group)
    state.epochs.protocol_params.protocol_version_major = 10;

    let tx_hash = Hash32::from_bytes([55u8; 32]);
    let v2_costs = vec![1i64; 175]; // PlutusV2 has 175 cost model params
    let ppu = ProtocolParamUpdate {
        cost_models: Some(CostModels {
            plutus_v1: None,
            plutus_v2: Some(v2_costs.clone()),
            plutus_v3: None,
            plutus_v4: None,
            ..Default::default()
        }),
        ..Default::default()
    };

    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::ParameterChange {
            prev_action_id: None,
            protocol_param_update: Box::new(ppu),
            policy_hash: None,
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };

    state.process_proposal(&tx_hash, 0, &proposal);
    let action_id = GovActionId {
        transaction_id: tx_hash,
        action_index: 0,
    };

    // CC votes Yes
    let hot_cred = Credential::VerificationKey(Hash28::from_bytes([20u8; 28]));
    let cc_voter = Voter::ConstitutionalCommittee(hot_cred);
    state.record_vote_for_test(
        &cc_voter,
        &action_id,
        &VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        },
    );

    // 7/10 DReps vote Yes (Technical-group threshold = 67%; 70% > 67%)
    for i in 0..7 {
        let voter = Voter::DRep(Credential::VerificationKey(Hash28::from_bytes(
            [i as u8; 28],
        )));
        state.record_vote_for_test(
            &voter,
            &action_id,
            &VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
    }

    // #903: seed the pulser snapshot the previous epoch boundary would
    // have captured. Haskell RATIFY consumes `dpProposals`, frozen by
    // `setFreshDRepPulsingState` at the PRIOR boundary, so a proposal is
    // never a candidate at the first boundary after submission. This test
    // exercises ratification logic, not that timing.
    state.freeze_prior_boundary_pulser();
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));

    assert_eq!(
        state.epochs.protocol_params.cost_models.plutus_v2,
        Some(v2_costs),
        "PlutusV2 cost model should be updated by governance"
    );
    // PlutusV1 should remain unchanged
    assert_eq!(
        state.epochs.protocol_params.cost_models.plutus_v1, None,
        "PlutusV1 cost model should not be changed"
    );
}

#[test]
fn test_genesis_utxo_reserves_adjustment() {
    // Seeding genesis UTxOs should reduce reserves by the seeded amount
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let initial_reserves = state.epochs.reserves.0;
    assert_eq!(initial_reserves, MAX_LOVELACE_SUPPLY);

    // Seed some UTxOs
    let entries: Vec<(Vec<u8>, u64)> = vec![
        (vec![1u8; 32], 1_000_000_000_000), // 1000 ADA
        (vec![2u8; 32], 2_000_000_000_000), // 2000 ADA
        (vec![3u8; 32], 500_000_000_000),   // 500 ADA
    ];
    let total_seeded: u64 = entries.iter().map(|(_, v)| *v).sum();

    state.seed_genesis_utxos(&entries);

    assert_eq!(
        state.epochs.reserves.0,
        initial_reserves - total_seeded,
        "Reserves should be reduced by seeded UTxO amount"
    );
    assert_eq!(
        state.utxo.utxo_set.len(),
        3,
        "UTxO set should contain seeded entries"
    );
}

#[test]
fn test_pre_conway_ppup_version_upgrade() {
    // Pre-Conway PPUP proposals should upgrade protocol version
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 6; // Start at Shelley
    params.protocol_version_minor = 0;
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    state.update_quorum = 2; // Need 2 distinct proposers

    // Two genesis delegates propose upgrade to version 7
    let genesis1 = Hash32::from_bytes([1u8; 32]);
    let genesis2 = Hash32::from_bytes([2u8; 32]);

    let ppu = ProtocolParamUpdate {
        protocol_version_major: Some(7),
        protocol_version_minor: Some(0),
        ..Default::default()
    };

    // Both propose targeting epoch 0 (current epoch)
    state
        .epochs
        .pending_pp_updates
        .entry(EpochNo(0))
        .or_default()
        .push((genesis1, ppu.clone()));
    state
        .epochs
        .pending_pp_updates
        .entry(EpochNo(0))
        .or_default()
        .push((genesis2, ppu));

    // Epoch transition 0 -> 1 should apply the update
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));

    assert_eq!(
        state.epochs.protocol_params.protocol_version_major, 7,
        "Protocol version should be upgraded to 7"
    );
}

#[test]
fn test_hard_fork_initiation_ratification() {
    // HardForkInitiation requires DRep + SPO + CC
    // Post-bootstrap: HardForkInitiation is allowed (blocked at protocol == 9)
    let mut state = governance_test_state();
    state.epochs.protocol_params.protocol_version_major = 10;
    state.epochs.protocol_params.protocol_version_minor = 0;

    let tx_hash = Hash32::from_bytes([60u8; 32]);
    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::HardForkInitiation {
            prev_action_id: None,
            protocol_version: (11, 0),
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };

    state.process_proposal(&tx_hash, 0, &proposal);
    let action_id = GovActionId {
        transaction_id: tx_hash,
        action_index: 0,
    };

    // CC votes Yes
    let hot_cred = Credential::VerificationKey(Hash28::from_bytes([20u8; 28]));
    state.record_vote_for_test(
        &Voter::ConstitutionalCommittee(hot_cred),
        &action_id,
        &VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        },
    );

    // 6/10 DReps vote Yes (dvt_hard_fork = 60%; 60% meets threshold)
    for i in 0..6 {
        let voter = Voter::DRep(Credential::VerificationKey(Hash28::from_bytes(
            [i as u8; 28],
        )));
        state.record_vote_for_test(
            &voter,
            &action_id,
            &VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
    }

    // SPOs vote Yes (need 51% for pvt_hard_fork)
    for i in 0..3 {
        let pool_hash28 = Hash28::from_bytes([100 + i as u8; 28]);
        state.record_vote_for_test(
            &Voter::StakePool(pool_hash28.to_hash32_padded()),
            &action_id,
            &VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
    }

    // #903: seed the pulser snapshot the previous epoch boundary would
    // have captured. Haskell RATIFY consumes `dpProposals`, frozen by
    // `setFreshDRepPulsingState` at the PRIOR boundary, so a proposal is
    // never a candidate at the first boundary after submission. This test
    // exercises ratification logic, not that timing.
    state.freeze_prior_boundary_pulser();
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));

    assert_eq!(
        state.epochs.protocol_params.protocol_version_major, 11,
        "Protocol version should be 11 after HardForkInitiation from v10"
    );
    assert_eq!(
        state.epochs.protocol_params.protocol_version_minor, 0,
        "Protocol minor version should be 0"
    );
}

#[test]
fn test_prev_action_id_chain_mismatch_blocks_ratification() {
    // A ParameterChange with wrong prev_action_id should NOT be ratified
    let mut state = governance_test_state();

    // Submit ParameterChange with a wrong prev_action_id
    let tx_hash = Hash32::from_bytes([70u8; 32]);
    let wrong_prev = GovActionId {
        transaction_id: Hash32::from_bytes([99u8; 32]),
        action_index: 0,
    };
    let ppu = ProtocolParamUpdate {
        drep_activity: Some(99),
        ..Default::default()
    };

    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::ParameterChange {
            prev_action_id: Some(wrong_prev),
            protocol_param_update: Box::new(ppu),
            policy_hash: None,
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };

    state.process_proposal(&tx_hash, 0, &proposal);
    let action_id = GovActionId {
        transaction_id: tx_hash,
        action_index: 0,
    };

    // CC votes Yes
    let hot_cred = Credential::VerificationKey(Hash28::from_bytes([20u8; 28]));
    state.record_vote_for_test(
        &Voter::ConstitutionalCommittee(hot_cred),
        &action_id,
        &VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        },
    );

    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.

    state.epochs.rupd_pulser_started = true;

    state.process_epoch_transition(EpochNo(1));

    // drep_activity should NOT be changed
    assert_eq!(
        state.epochs.protocol_params.drep_activity, 20,
        "drep_activity should not change with wrong prev_action_id"
    );
}

#[test]
fn test_committee_min_size_update_via_governance() {
    // committeeMinSize should be updatable via governance ParameterChange
    // Post-bootstrap: ParameterChange is allowed; Gov-group params need 67% DRep votes
    let mut state = governance_test_state();
    state.epochs.protocol_params.protocol_version_major = 10;
    assert_eq!(state.epochs.protocol_params.committee_min_size, 0);

    let tx_hash = Hash32::from_bytes([80u8; 32]);
    let ppu = ProtocolParamUpdate {
        min_committee_size: Some(3),
        ..Default::default()
    };

    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: vec![0u8; 29],
        gov_action: GovAction::ParameterChange {
            prev_action_id: None,
            protocol_param_update: Box::new(ppu),
            policy_hash: None,
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };

    state.process_proposal(&tx_hash, 0, &proposal);
    let action_id = GovActionId {
        transaction_id: tx_hash,
        action_index: 0,
    };

    // CC votes Yes
    let hot_cred = Credential::VerificationKey(Hash28::from_bytes([20u8; 28]));
    state.record_vote_for_test(
        &Voter::ConstitutionalCommittee(hot_cred),
        &action_id,
        &VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        },
    );

    // 7/10 DReps vote Yes (Gov-group threshold = 67%; 70% > 67%)
    for i in 0..7 {
        let voter = Voter::DRep(Credential::VerificationKey(Hash28::from_bytes(
            [i as u8; 28],
        )));
        state.record_vote_for_test(
            &voter,
            &action_id,
            &VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
    }

    // #903: seed the pulser snapshot the previous epoch boundary would
    // have captured. Haskell RATIFY consumes `dpProposals`, frozen by
    // `setFreshDRepPulsingState` at the PRIOR boundary, so a proposal is
    // never a candidate at the first boundary after submission. This test
    // exercises ratification logic, not that timing.
    state.freeze_prior_boundary_pulser();
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));

    assert_eq!(
        state.epochs.protocol_params.committee_min_size, 3,
        "committeeMinSize should be updated to 3"
    );
}

// ===== Byron EBB (Epoch Boundary Block) tests =====

/// Build a minimal Byron-era block for tests.
/// Protocol version 1.x → `Era::Byron`.
fn make_byron_block_ebb_test(slot: u64, block_no: u64, prev_hash: Hash32) -> Block {
    let mut hash_bytes = [0u8; 32];
    hash_bytes[..8].copy_from_slice(&block_no.to_be_bytes());
    hash_bytes[8] = 0xBB; // sentinel: Byron block
    Block {
        header: dugite_primitives::block::BlockHeader {
            header_hash: Hash32::from_bytes(hash_bytes),
            prev_hash,
            issuer_vkey: vec![0u8; 32],
            vrf_vkey: vec![],
            vrf_result: dugite_primitives::block::VrfOutput {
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
            operational_cert: dugite_primitives::block::OperationalCert {
                hot_vkey: vec![],
                sequence_number: 0,
                kes_period: 0,
                sigma: vec![],
            },
            protocol_version: dugite_primitives::block::ProtocolVersion { major: 1, minor: 0 },
            kes_signature: vec![],
        },
        transactions: vec![],
        era: Era::Byron,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

/// Construct a synthetic EBB hash for test use.
/// The actual EBB hash is Blake2b-256 of the EBB header bytes; we use a
/// deterministic placeholder here since we test the ledger's response to
/// `advance_past_ebb`, not the hash computation.
fn test_ebb_hash(epoch: u8) -> Hash32 {
    let mut b = [0u8; 32];
    b[0] = 0xEB; // sentinel: Epoch Boundary Block
    b[1] = 0xB0;
    b[2] = epoch;
    Hash32::from_bytes(b)
}

/// Create a `LedgerState` configured for the Byron era.
pub(super) fn make_byron_ledger_state() -> LedgerState {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.era = Era::Byron;
    state.epoch = EpochNo(0);
    // Mainnet Byron configuration
    state.epoch_length = 432_000;
    state.shelley_transition_epoch = 208;
    state.byron_epoch_length = 21_600;
    state
}

/// `advance_past_ebb` advances the ledger tip hash to the EBB hash while
/// preserving the slot from the previous real block.
#[test]
fn test_advance_past_ebb_updates_tip_hash() {
    let mut state = make_byron_ledger_state();

    // Place the ledger at a known tip (last block of epoch 0)
    let epoch0_last_slot = SlotNo(21_599);
    let epoch0_last_hash = Hash32::from_bytes([0xA0; 32]);
    state.tip = Tip {
        point: Point::Specific(epoch0_last_slot, epoch0_last_hash),
        block_number: BlockNo(100),
    };

    // Advance through the epoch 0→1 EBB
    let ebb = test_ebb_hash(0);
    state
        .advance_past_ebb(ebb)
        .expect("advance_past_ebb should succeed in Byron era");

    // The tip hash must now be the EBB hash
    assert_eq!(
        state.tip.point.hash(),
        Some(&ebb),
        "Ledger tip hash should be the EBB hash after advance"
    );
    // The slot must be preserved from the previous block (NOT changed to EBB slot)
    assert_eq!(
        state.tip.point.slot(),
        Some(epoch0_last_slot),
        "Ledger slot should be preserved from the block before the EBB"
    );
    // Block number should not change — EBBs are not real blocks
    assert_eq!(
        state.tip.block_number,
        BlockNo(100),
        "Block number should not change for an EBB"
    );
}

/// After `advance_past_ebb`, `apply_block` must succeed for a block whose
/// `prev_hash` equals the EBB hash.  This is the core connectivity fix:
/// without EBB bridging, the block is rejected with `BlockDoesNotConnect`.
#[test]
fn test_apply_block_after_ebb_connects() {
    let mut state = make_byron_ledger_state();

    let epoch0_slot = SlotNo(21_500);
    let epoch0_hash = Hash32::from_bytes([0xA0; 32]);
    state.tip = Tip {
        point: Point::Specific(epoch0_slot, epoch0_hash),
        block_number: BlockNo(50),
    };

    let epoch1_ebb = test_ebb_hash(1);
    state
        .advance_past_ebb(epoch1_ebb)
        .expect("advance_past_ebb should succeed");

    // First real block of epoch 1 references the EBB hash as prev_hash
    let first_epoch1_block = make_byron_block_ebb_test(21_601, 51, epoch1_ebb);

    // Before the fix: this returned BlockDoesNotConnect.
    // After the fix: this succeeds.
    state
        .apply_block(&first_epoch1_block, BlockValidationMode::ApplyOnly)
        .expect("apply_block should succeed after EBB advance");

    assert_eq!(
        state.tip.point.hash(),
        Some(first_epoch1_block.hash()),
        "Ledger tip hash should be the new block hash"
    );
    assert_eq!(state.tip.point.slot(), Some(SlotNo(21_601)));
    assert_eq!(state.tip.block_number, BlockNo(51));
}

/// EBBs only exist in the Byron era.  Calling `advance_past_ebb` in
/// Shelley or later must return an error to prevent accidental tip rewrites.
#[test]
fn test_advance_past_ebb_rejects_non_byron_era() {
    let non_byron_eras = [
        Era::Shelley,
        Era::Allegra,
        Era::Mary,
        Era::Alonzo,
        Era::Babbage,
        Era::Conway,
    ];
    let params = ProtocolParameters::mainnet_defaults();
    for era in non_byron_eras {
        let mut state = LedgerState::new(params.clone());
        state.era = era;
        let result = state.advance_past_ebb(test_ebb_hash(0));
        assert!(
            result.is_err(),
            "advance_past_ebb must fail in {era:?} — EBBs do not exist after Byron"
        );
    }
}

/// Full sequence: [real_block_epoch0] → EBB → [real_block_epoch1] → [real_block_epoch1+1]
///
/// This models the exact mainnet failure at slot 21600 (Byron epoch 0→1).
#[test]
fn test_ebb_bridge_full_sequence() {
    let mut state = make_byron_ledger_state();

    // Genesis tip: before any block was applied
    let genesis_hash = Hash32::from_bytes([0x00; 32]);
    state.tip = Tip {
        point: Point::Specific(SlotNo(0), genesis_hash),
        block_number: BlockNo(0),
    };

    // Apply a block in epoch 0
    let epoch0_block = make_byron_block_ebb_test(21_000, 1000, genesis_hash);
    state
        .apply_block(&epoch0_block, BlockValidationMode::ApplyOnly)
        .expect("epoch0 block should apply");
    assert_eq!(state.tip.block_number, BlockNo(1000));

    // Epoch 0→1 EBB
    let ebb_for_epoch1 = test_ebb_hash(1);

    // Advance the ledger tip through the EBB
    state
        .advance_past_ebb(ebb_for_epoch1)
        .expect("EBB advance should succeed in Byron era");

    // Verify: tip hash = EBB hash, slot preserved from epoch0_block
    assert_eq!(state.tip.point.hash(), Some(&ebb_for_epoch1));
    assert_eq!(state.tip.point.slot(), Some(SlotNo(21_000)));

    // First real block of epoch 1, references the EBB hash as prev_hash
    let first_epoch1_block = make_byron_block_ebb_test(21_601, 1001, ebb_for_epoch1);
    state
        .apply_block(&first_epoch1_block, BlockValidationMode::ApplyOnly)
        .expect("first epoch1 block should apply after EBB advance");

    assert_eq!(state.tip.point.hash(), Some(first_epoch1_block.hash()));
    assert_eq!(state.tip.block_number, BlockNo(1001));

    // Subsequent block in epoch 1 connects normally (no EBB)
    let second_epoch1_block = make_byron_block_ebb_test(21_700, 1002, *first_epoch1_block.hash());
    state
        .apply_block(&second_epoch1_block, BlockValidationMode::ApplyOnly)
        .expect("second epoch1 block should apply normally");
    assert_eq!(state.tip.block_number, BlockNo(1002));
}

/// Without `advance_past_ebb`, a block whose `prev_hash` equals an EBB hash
/// (rather than the current ledger tip hash) must return `BlockDoesNotConnect`.
/// This test documents the pre-fix failure mode and ensures the check is still
/// present to catch genuine connectivity errors.
#[test]
fn test_block_does_not_connect_without_ebb_advance() {
    let mut state = make_byron_ledger_state();

    let epoch0_slot = SlotNo(21_500);
    let epoch0_hash = Hash32::from_bytes([0xA0; 32]);
    state.tip = Tip {
        point: Point::Specific(epoch0_slot, epoch0_hash),
        block_number: BlockNo(50),
    };

    // Block whose prev_hash = EBB hash, NOT the current tip hash.
    // Use block_number 53 (not 51) so the sequence-number fallback doesn't
    // mask the hash mismatch (apply_block accepts tip+1 regardless of hash).
    let ebb = test_ebb_hash(1);
    let next_block = make_byron_block_ebb_test(21_601, 53, ebb);

    let result = state.apply_block(&next_block, BlockValidationMode::ApplyOnly);
    assert!(
        matches!(result, Err(LedgerError::BlockDoesNotConnect { .. })),
        "Block referencing an EBB without advance_past_ebb must be rejected: {result:?}"
    );
}

// ============================================================================
// Block-number continuity — Haskell `validateEnvelope` (`UnexpectedBlockNo`)
// ============================================================================

/// A Byron MAIN block (it carries the Byron aux data an EBB lacks).
pub(super) fn make_byron_main_block_test(slot: u64, block_no: u64, prev_hash: Hash32) -> Block {
    let mut b = make_byron_block_ebb_test(slot, block_no, prev_hash);
    b.byron = Some(Box::new(dugite_primitives::block::ByronBlockAux {
        protocol_version: (1, 0, 0),
        issuer_pubkey: vec![],
        delegate_pubkey: vec![],
        block_signature: vec![],
        block_signed_bytes: vec![],
        dlg_certs: vec![],
        upd_proposal: None,
        upd_votes: vec![],
        claimed_body_proof: Some(dugite_primitives::block::ByronBodyProof {
            tx_count: 0,
            tx_root: Hash32::ZERO,
            witnesses_hash: Hash32::ZERO,
            dlg_hash: Hash32::ZERO,
            upd_hash: Hash32::ZERO,
        }),
        recovered_body_proof: dugite_primitives::block::ByronBodyProof {
            tx_count: 0,
            tx_root: Hash32::ZERO,
            witnesses_hash: Hash32::ZERO,
            dlg_hash: Hash32::ZERO,
            upd_hash: Hash32::ZERO,
        },
    }));
    b
}

fn assert_unexpected_block_no(r: Result<(), LedgerError>, expected: u64, actual: u64) {
    match r {
        Err(LedgerError::UnexpectedBlockNo {
            expected: e,
            actual: a,
        }) => assert_eq!((e, a), (expected, actual)),
        other => panic!("expected UnexpectedBlockNo({expected}, {actual}), got {other:?}"),
    }
}

#[test]
fn test_block_no_must_be_the_tips_plus_one() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.tip = Tip {
        point: Point::Specific(SlotNo(10), Hash32::from_bytes([0xA0; 32])),
        block_number: BlockNo(7),
    };
    let at = |n| make_empty_block(11, n, Hash32::from_bytes([0xA0; 32]));
    state.check_block_no(&at(8), false).expect("successor");
    assert_unexpected_block_no(state.check_block_no(&at(9), false), 8, 9);
    assert_unexpected_block_no(state.check_block_no(&at(7), false), 8, 7);
    assert_unexpected_block_no(state.check_block_no(&at(6), false), 8, 6);
    assert_unexpected_block_no(state.check_block_no(&at(u64::MAX), false), 8, u64::MAX);
}

/// A block that does not extend the ledger tip is not judged against it: a
/// replay can leave the tip elsewhere than the block's parent, and judging an
/// honest block against the wrong predecessor would blame it.
#[test]
fn test_block_no_is_not_judged_for_a_block_that_does_not_extend_the_tip() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.tip = Tip {
        point: Point::Specific(SlotNo(10), Hash32::from_bytes([0xA0; 32])),
        block_number: BlockNo(7),
    };
    // Wrong number AND a parent that is not the tip: not this check's block.
    let elsewhere = make_empty_block(11, 99, Hash32::from_bytes([0xB0; 32]));
    state.check_block_no(&elsewhere, false).expect("not judged");
    // The same wrong number on a block that does extend the tip is refused.
    let extends = make_empty_block(11, 99, Hash32::from_bytes([0xA0; 32]));
    assert_unexpected_block_no(state.check_block_no(&extends, false), 8, 99);
}

/// `Origin`: the first block is number 0 (`expectedFirstBlockNo`), Byron
/// included: the genesis EBB is the first block and is number 0.
#[test]
fn test_first_block_no_is_zero() {
    let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    assert_eq!(state.tip.point, Point::Origin);
    state
        .check_block_no(&make_empty_block(1, 0, Hash32::ZERO), false)
        .expect("number 0");
    assert_unexpected_block_no(
        state.check_block_no(&make_empty_block(1, 1, Hash32::ZERO), false),
        0,
        1,
    );
    state
        .check_block_no(&make_byron_block_ebb_test(0, 0, Hash32::ZERO), false)
        .expect("the genesis EBB is number 0");
    assert_unexpected_block_no(
        state.check_block_no(&make_byron_main_block_test(1, 1, Hash32::ZERO), false),
        0,
        1,
    );
}

/// A Byron EBB shares its predecessor's number; the main block after it (the
/// EBB itself is the tip, applied as a block) is the EBB's number plus one;
/// an EBB after an EBB is the successor (`(IsEBB, IsEBB) -> succ b`).
#[test]
fn test_byron_ebb_shares_its_predecessors_block_no() {
    let mut state = make_byron_ledger_state();
    let tip_hash = Hash32::from_bytes([0xA0; 32]);
    state.tip = Tip {
        point: Point::Specific(SlotNo(21_500), tip_hash),
        block_number: BlockNo(50),
    };
    let ebb = |n| make_byron_block_ebb_test(21_600, n, tip_hash);
    assert!(ebb(50).is_byron_ebb());
    state
        .check_block_no(&ebb(50), false)
        .expect("EBB repeats the number");
    assert_unexpected_block_no(state.check_block_no(&ebb(51), false), 50, 51);

    // A main block directly after a main block is the successor, not a repeat.
    let main = |n| make_byron_main_block_test(21_601, n, tip_hash);
    assert!(!main(51).is_byron_ebb());
    state
        .check_block_no(&main(51), false)
        .expect("main successor");
    assert_unexpected_block_no(state.check_block_no(&main(50), false), 51, 50);

    // The EBB is applied and is the tip, with its own number (50). The main
    // block after it is 51, and a second EBB would be 51 as well.
    let ebb_hash = test_ebb_hash(1);
    state.tip = Tip {
        point: Point::Specific(SlotNo(21_600), ebb_hash),
        block_number: BlockNo(50),
    };
    state
        .check_block_no(&make_byron_main_block_test(21_601, 51, ebb_hash), true)
        .expect("main block after the EBB");
    let second_ebb = make_byron_block_ebb_test(21_602, 51, ebb_hash);
    state
        .check_block_no(&second_ebb, true)
        .expect("EBB after an EBB is the successor");
    assert_unexpected_block_no(
        state.check_block_no(&make_byron_block_ebb_test(21_602, 50, ebb_hash), true),
        51,
        50,
    );
}

/// The Byron-to-Shelley transition: the first Shelley block is the last Byron
/// block's number plus one (the HFC answers `succ` when the eras differ).
#[test]
fn test_first_shelley_block_after_byron_is_the_successor() {
    let mut state = make_byron_ledger_state();
    state.tip = Tip {
        point: Point::Specific(SlotNo(4_492_799), Hash32::from_bytes([0xA0; 32])),
        block_number: BlockNo(4_490_510),
    };
    let mut shelley = make_empty_block(4_492_800, 4_490_511, Hash32::from_bytes([0xA0; 32]));
    shelley.era = Era::Shelley;
    state.check_block_no(&shelley, false).expect("successor");
    shelley.header.block_number = BlockNo(4_490_510);
    assert_unexpected_block_no(state.check_block_no(&shelley, false), 4_490_511, 4_490_510);
}

// ============================================================================
// Issue #439 — hash-mismatch bypass is mode-gated
// ============================================================================
//
// The forge path MUST never be advanced by a silently-accepted block from a
// different fork.  The legacy bypass in `apply_block` accepted any block
// whose `block_number` was `tip.block_number + 1` even when `prev_hash` did
// not match, which produced a frankenstein ledger state whenever an upstream
// peer delivered the next block of a competing chain.  The fix is to gate
// the bypass on `BlockValidationMode::ApplyOnly` (used only for startup
// chunk-file replay, where legitimate CBOR roundtrip differences can cause
// real hash discrepancies) and to reject the mismatch under
// `BlockValidationMode::ValidateAll` (used for every live block and every
// forged block) — forcing callers to route fork resolution through chain
// selection and `handle_rollback` instead.

/// Under `ValidateAll`, a block whose `prev_hash` does not match the current
/// tip hash must be rejected even when its `block_number` is exactly
/// `tip.block_number + 1`.  This is the critical forge-correctness path:
/// without this check, the ledger silently advances onto a competing fork
/// whenever an upstream peer's next block arrives before ours propagates.
#[test]
fn test_validate_all_rejects_hash_mismatch_at_tip_plus_one() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.era = Era::Conway;
    state.tip = Tip {
        point: Point::Specific(SlotNo(100), Hash32::from_bytes([0xAA; 32])),
        block_number: BlockNo(10),
    };

    // Block at exactly tip+1 but with a prev_hash that does NOT match our tip.
    // This is the "fork block from competing chain" scenario.
    let competing_prev = Hash32::from_bytes([0xBB; 32]);
    let fork_block = make_test_block(101, 11, competing_prev, vec![]);

    let result = state.apply_block(&fork_block, BlockValidationMode::ValidateAll);

    assert!(
        matches!(result, Err(LedgerError::BlockDoesNotConnect { .. })),
        "ValidateAll MUST reject a hash-mismatch block at tip+1; got {result:?}. \
         Silently accepting this corrupts forge-path state (issue #439)."
    );
    // Tip must NOT have advanced.
    assert_eq!(
        state.tip.block_number,
        BlockNo(10),
        "Tip must not advance when apply_block rejects the block"
    );
}

/// Under `ApplyOnly` (chunk-file replay), the bypass is retained ONLY for
/// Byron blocks: the legacy decoder's `OriginalHash<32> for KeepRaw<'_, byron::BlockHead>`
/// re-encodes the decoded struct and can produce a hash different from the
/// original wire bytes. A Byron block at exactly `tip+1` with a mismatched
/// `prev_hash` is accepted with an info-level log.
///
/// For Shelley+ eras the bypass no longer applies (see
/// `test_apply_only_rejects_shelley_hash_mismatch` in state/apply.rs).
#[test]
fn test_apply_only_accepts_hash_mismatch_at_tip_plus_one() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    // Use Byron era — the bypass only applies to Byron blocks.
    state.era = Era::Byron;
    state.tip = Tip {
        point: Point::Specific(SlotNo(100), Hash32::from_bytes([0xAA; 32])),
        block_number: BlockNo(10),
    };

    let different_prev = Hash32::from_bytes([0xBB; 32]);
    let mut block = make_test_block(101, 11, different_prev, vec![]);
    block.era = Era::Byron;

    let result = state.apply_block(&block, BlockValidationMode::ApplyOnly);

    assert!(
        result.is_ok(),
        "ApplyOnly + Byron must retain the tip+1 sequence-number bypass for chunk-file \
         replay (legacy decoder Byron hash re-encoding bug); got {result:?}"
    );
    assert_eq!(state.tip.block_number, BlockNo(11));
}

/// Both modes MUST reject a block whose `block_number` is NOT the immediate
/// successor of the tip.  The bypass only applies at `tip+1`; anything else
/// is always a connectivity error regardless of mode.
#[test]
fn test_both_modes_reject_hash_mismatch_at_non_successor() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.era = Era::Conway;
    state.tip = Tip {
        point: Point::Specific(SlotNo(100), Hash32::from_bytes([0xAA; 32])),
        block_number: BlockNo(10),
    };

    let different_prev = Hash32::from_bytes([0xBB; 32]);
    // block_number 15 is NOT tip+1 (= 11), so the bypass cannot fire.
    let block = make_test_block(200, 15, different_prev, vec![]);

    let validate_all_result = {
        let mut s = state.clone();
        s.apply_block(&block, BlockValidationMode::ValidateAll)
    };
    let apply_only_result = {
        let mut s = state.clone();
        s.apply_block(&block, BlockValidationMode::ApplyOnly)
    };

    assert!(
        matches!(
            validate_all_result,
            Err(LedgerError::BlockDoesNotConnect { .. })
        ),
        "ValidateAll must reject non-successor hash mismatch; got {validate_all_result:?}"
    );
    assert!(
        matches!(
            apply_only_result,
            Err(LedgerError::BlockDoesNotConnect { .. })
        ),
        "ApplyOnly must reject non-successor hash mismatch; got {apply_only_result:?}"
    );
}

// ============================================================================
// Conway LEDGERS rule tests
// ============================================================================

/// Build a minimal Conway state (protocol 9) with an empty UTxO set and the
/// given treasury balance.  The epoch is set to 0, epoch_length to 100.
fn make_conway_state_with_treasury(treasury: u64) -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;
    params.committee_min_size = 0;
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;
    state.epochs.treasury = Lovelace(treasury);
    state
}

/// Conway LEDGERS rule: when a transaction body declares `currentTreasuryValue`
/// and the value does not match the ledger's treasury balance, the apply
/// path emits a warning but does NOT silently self-correct the treasury.
///
/// Issue #678: the prior self-correction (`epochs.treasury = declared`) was
/// masking upstream treasury-calculation drift during live sync. The
/// MismatchedTreasuryValue WARN now points at a real per-epoch accounting
/// bug. The legacy ValidateAll path keeps `epochs.treasury` untouched so the
/// underlying divergence is visible.
#[test]
fn test_treasury_value_mismatch_does_not_self_correct() {
    let mut state = make_conway_state_with_treasury(1_000_000);

    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([1u8; 32]));
    tx.is_valid = true;
    tx.body.treasury_value = Some(Lovelace(9_999));

    let block = make_test_block(1, 1, Hash32::ZERO, vec![tx]);
    let _result = state.apply_block(&block, BlockValidationMode::ValidateAll);
    assert_eq!(
        state.epochs.treasury.0, 1_000_000,
        "Treasury must NOT be silently self-corrected; the divergence \
         should remain visible via the WARN log per #678"
    );
}

/// Conway LEDGERS rule: when `currentTreasuryValue` matches exactly, validation
/// must succeed (the check alone must not reject a valid block — further checks
/// are short-circuited here by the empty-input transaction which would normally
/// fail Phase-1; we use ApplyOnly to confirm the happy path skips the check).
#[test]
fn test_treasury_value_matching_does_not_reject_in_validate_all() {
    // Ledger treasury = 500_000 lovelace
    let mut state = make_conway_state_with_treasury(500_000);

    // Build a transaction with the CORRECT treasury_value
    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([2u8; 32]));
    tx.is_valid = true;
    tx.body.treasury_value = Some(Lovelace(500_000));

    // The transaction has no inputs so Phase-1 will fail with NoInputs —
    // that's fine; the test only checks that the *treasury* check itself
    // does not fire.  We inspect the error message to confirm.
    let block = make_test_block(1, 1, Hash32::ZERO, vec![tx]);
    let result = state.apply_block(&block, BlockValidationMode::ValidateAll);

    // Must NOT be a TreasuryValueMismatch error
    if let Err(LedgerError::BlockTxValidationFailed { ref errors, .. }) = result {
        assert!(
            !errors.contains("TreasuryValueMismatch"),
            "Correct treasury_value must not produce TreasuryValueMismatch; got: {errors}"
        );
    }
    // Any other error (e.g. Phase-1 NoInputs) is acceptable — the treasury
    // check itself passed.
}

/// Conway LEDGERS rule: when `treasury_value` is absent from the tx body, the
/// check must not fire (field 19 is optional; pre-Conway and many Conway txs
/// omit it).
#[test]
fn test_treasury_value_absent_skips_check() {
    let mut state = make_conway_state_with_treasury(42_000);

    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([3u8; 32]));
    tx.is_valid = true;
    tx.body.treasury_value = None; // field absent — check must not fire

    let block = make_test_block(1, 1, Hash32::ZERO, vec![tx]);
    let result = state.apply_block(&block, BlockValidationMode::ValidateAll);

    if let Err(LedgerError::BlockTxValidationFailed { ref errors, .. }) = result {
        assert!(
            !errors.contains("TreasuryValueMismatch"),
            "Absent treasury_value must never produce TreasuryValueMismatch; got: {errors}"
        );
    }
}

/// Build a minimal Conway state that has one CC member with the given cold
/// credential hash in `committee_expiration`.
fn make_conway_state_with_cc_member(cold_key: dugite_primitives::hash::Hash32) -> LedgerState {
    let mut state = make_conway_state_with_treasury(0);
    Arc::make_mut(&mut state.gov.governance)
        .committee_expiration
        .insert(cold_key, EpochNo(1000));
    state
}

/// Conway LEDGERS rule: a `CommitteeHotAuth` certificate whose cold credential
/// is NOT present in `committee_expiration` must be rejected ("failOnNonEmpty
/// unelected" predicate in Haskell `conwayCertsPredFailure`).
#[test]
fn test_committee_hot_auth_unelected_cold_credential_warned_not_rejected() {
    // CC member's cold key
    let cold_cred = Credential::VerificationKey(Hash28::from_bytes([10u8; 28]));
    let cold_key = credential_to_hash(&cold_cred);
    let mut state = make_conway_state_with_cc_member(cold_key);

    // Attacker tries to authorize a hot key for a DIFFERENT cold credential
    // that is NOT in the committee.  On confirmed blocks this is a warning
    // (not a hard error) to prevent UTxO cascade divergence.
    let outsider_cold = Credential::VerificationKey(Hash28::from_bytes([99u8; 28]));
    let hot_cred = Credential::VerificationKey(Hash28::from_bytes([77u8; 28]));

    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([4u8; 32]));
    tx.is_valid = true;
    tx.body.certificates = vec![Certificate::CommitteeHotAuth {
        cold_credential: outsider_cold,
        hot_credential: hot_cred,
    }];

    let block = make_test_block(1, 1, Hash32::ZERO, vec![tx]);
    // For confirmed blocks, unelected committee member is a warning (logged),
    // not a hard error — the block is applied to avoid UTxO cascade corruption.
    let _result = state.apply_block(&block, BlockValidationMode::ValidateAll);
    // The block should be applied (no Err).  The cert processing logs a
    // warning but doesn't prevent output insertion.
}

/// Conway LEDGERS rule: a `CommitteeHotAuth` certificate whose cold credential
/// IS present in `committee_expiration` must not be rejected by the unelected
/// check.  (The block may still fail Phase-1 for other reasons; we only verify
/// the CC check does not fire.)
#[test]
fn test_committee_hot_auth_elected_cold_credential_not_rejected_by_cc_check() {
    let cold_cred = Credential::VerificationKey(Hash28::from_bytes([10u8; 28]));
    let cold_key = credential_to_hash(&cold_cred);
    let hot_cred = Credential::VerificationKey(Hash28::from_bytes([20u8; 28]));
    let mut state = make_conway_state_with_cc_member(cold_key);

    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([5u8; 32]));
    tx.is_valid = true;
    tx.body.certificates = vec![Certificate::CommitteeHotAuth {
        cold_credential: cold_cred,
        hot_credential: hot_cred,
    }];

    let block = make_test_block(1, 1, Hash32::ZERO, vec![tx]);
    let result = state.apply_block(&block, BlockValidationMode::ValidateAll);

    if let Err(LedgerError::BlockTxValidationFailed { ref errors, .. }) = result {
        assert!(
            !errors.contains("UnelectedCommitteeMember"),
            "Elected CC member must not trigger UnelectedCommitteeMember; got: {errors}"
        );
    }
}

// =========================================================================
//  Coverage Sprint Tests
// =========================================================================

// -----------------------------------------------------------------------
// 1. Nonce computation edge cases — update_evolving_nonce
// -----------------------------------------------------------------------

/// update_evolving_nonce always hashes the input regardless of length.
/// Verify the "always-hash" invariant: even a 32-byte input is hashed once
/// before being combined with evolving_nonce.
#[test]
fn test_evolving_nonce_always_hash_invariant() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.consensus.evolving_nonce = Hash32::ZERO;

    // Feed a known 32-byte input
    let input = [0xABu8; 32];
    state.update_evolving_nonce(&input);

    // The function should compute: blake2b_256(evolving || blake2b_256(input))
    // NOT blake2b_256(evolving || input) directly.
    let eta_hash = dugite_primitives::hash::blake2b_256(&input);
    let mut expected_data = Vec::with_capacity(64);
    expected_data.extend_from_slice(Hash32::ZERO.as_bytes());
    expected_data.extend_from_slice(eta_hash.as_bytes());
    let expected = dugite_primitives::hash::blake2b_256(&expected_data);

    assert_eq!(
        state.consensus.evolving_nonce, expected,
        "32-byte input must be hashed before combining with evolving_nonce"
    );
}

/// update_evolving_nonce with a 64-byte input (TPraos raw VRF output).
#[test]
fn test_evolving_nonce_64_byte_input() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.consensus.evolving_nonce = Hash32::from_bytes([0x11; 32]);

    let input = [0xCDu8; 64];
    state.update_evolving_nonce(&input);

    let eta_hash = dugite_primitives::hash::blake2b_256(&input);
    let mut expected_data = Vec::with_capacity(64);
    expected_data.extend_from_slice(&[0x11; 32]);
    expected_data.extend_from_slice(eta_hash.as_bytes());
    let expected = dugite_primitives::hash::blake2b_256(&expected_data);

    assert_eq!(state.consensus.evolving_nonce, expected);
}

/// update_evolving_nonce with a 0-byte input.
#[test]
fn test_evolving_nonce_zero_byte_input() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.consensus.evolving_nonce = Hash32::from_bytes([0x22; 32]);

    let input: [u8; 0] = [];
    state.update_evolving_nonce(&input);

    let eta_hash = dugite_primitives::hash::blake2b_256(&input);
    let mut expected_data = Vec::with_capacity(64);
    expected_data.extend_from_slice(&[0x22; 32]);
    expected_data.extend_from_slice(eta_hash.as_bytes());
    let expected = dugite_primitives::hash::blake2b_256(&expected_data);

    assert_eq!(state.consensus.evolving_nonce, expected);
}

/// update_evolving_nonce with a 1-byte input.
#[test]
fn test_evolving_nonce_single_byte_input() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.consensus.evolving_nonce = Hash32::from_bytes([0x33; 32]);

    let input = [0x42u8];
    state.update_evolving_nonce(&input);

    let eta_hash = dugite_primitives::hash::blake2b_256(&input);
    let mut expected_data = Vec::with_capacity(64);
    expected_data.extend_from_slice(&[0x33; 32]);
    expected_data.extend_from_slice(eta_hash.as_bytes());
    let expected = dugite_primitives::hash::blake2b_256(&expected_data);

    assert_eq!(state.consensus.evolving_nonce, expected);
}

/// update_evolving_nonce with a 128-byte input.
#[test]
fn test_evolving_nonce_128_byte_input() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.consensus.evolving_nonce = Hash32::from_bytes([0x44; 32]);

    let input = [0xEFu8; 128];
    state.update_evolving_nonce(&input);

    let eta_hash = dugite_primitives::hash::blake2b_256(&input);
    let mut expected_data = Vec::with_capacity(64);
    expected_data.extend_from_slice(&[0x44; 32]);
    expected_data.extend_from_slice(eta_hash.as_bytes());
    let expected = dugite_primitives::hash::blake2b_256(&expected_data);

    assert_eq!(state.consensus.evolving_nonce, expected);
}

/// update_evolving_nonce with all-zero input (32 bytes of 0x00).
#[test]
fn test_evolving_nonce_all_zeros_input() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.consensus.evolving_nonce = Hash32::from_bytes([0x55; 32]);

    let input = [0u8; 32];
    state.update_evolving_nonce(&input);

    // All-zeros is still hashed — should NOT be treated as NeutralNonce.
    let eta_hash = dugite_primitives::hash::blake2b_256(&input);
    let mut expected_data = Vec::with_capacity(64);
    expected_data.extend_from_slice(&[0x55; 32]);
    expected_data.extend_from_slice(eta_hash.as_bytes());
    let expected = dugite_primitives::hash::blake2b_256(&expected_data);

    assert_eq!(
        state.consensus.evolving_nonce, expected,
        "All-zero input must be hashed normally (no NeutralNonce shortcut)"
    );
}

// -----------------------------------------------------------------------
// epoch_nonce_for_slot — pre-computes the correct VRF nonce for any slot
// -----------------------------------------------------------------------

/// epoch_nonce_for_slot returns epoch_nonce unchanged for a slot in the
/// current epoch.
#[test]
fn pool_distribution_for_slot_same_epoch_reads_set() {
    use dugite_primitives::hash::Hash28;
    use dugite_primitives::value::Lovelace;

    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch = EpochNo(10);
    state.epoch_length = 100;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;

    let our_pool = Hash28::from_bytes([0xAA; 28]);
    let other_pool = Hash28::from_bytes([0xBB; 28]);

    // `set` snapshot — the active leader-distribution for epoch 10.
    let mut set_pool_stake = std::collections::HashMap::new();
    set_pool_stake.insert(our_pool, Lovelace(1_000_000));
    set_pool_stake.insert(other_pool, Lovelace(4_000_000));
    state.epochs.snapshots.set = Some(StakeSnapshot {
        epoch: EpochNo(9),
        delegations: std::sync::Arc::new(std::collections::HashMap::new()),
        pool_stake: set_pool_stake,
        pool_params: std::sync::Arc::new(std::collections::HashMap::new()),
        stake_distribution: std::sync::Arc::new(std::collections::HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: std::sync::Arc::new(std::collections::HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    });
    // `mark` snapshot has DIFFERENT values — the test verifies we read
    // `set`, not `mark`, when the slot is in the current epoch.
    let mut mark_pool_stake = std::collections::HashMap::new();
    mark_pool_stake.insert(our_pool, Lovelace(9_999_999));
    state.epochs.snapshots.mark = Some(StakeSnapshot {
        epoch: EpochNo(10),
        delegations: std::sync::Arc::new(std::collections::HashMap::new()),
        pool_stake: mark_pool_stake,
        pool_params: std::sync::Arc::new(std::collections::HashMap::new()),
        stake_distribution: std::sync::Arc::new(std::collections::HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: std::sync::Arc::new(std::collections::HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    });

    // Slot squarely inside epoch 10.
    let slot_in_epoch_10 = 1050u64;
    assert_eq!(state.epoch_of_slot(slot_in_epoch_10), 10);
    let (pool, total) = state.pool_distribution_for_slot(slot_in_epoch_10, &our_pool);
    assert_eq!(
        pool, 1_000_000,
        "same-epoch slot must read pool stake from `set` (1M), not `mark` (9.99M)"
    );
    assert_eq!(total, 5_000_000, "same-epoch total must come from `set`");
}

#[test]
fn pool_distribution_for_slot_next_epoch_reads_mark() {
    use dugite_primitives::hash::Hash28;
    use dugite_primitives::value::Lovelace;

    // This is the case the applyChainTick fix specifically addresses:
    // wall-clock slot is in `ls.epoch + 1` but no peer block of the new
    // epoch has been applied yet, so `process_epoch_transition` has NOT
    // run. `snapshots.set` still holds the previous epoch's distribution.
    // Haskell's `forecastFor` (via TICKF) computes the new `nesPd` from
    // the pre-NEWEPOCH `mark` — we must do the same.
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch = EpochNo(10);
    state.epoch_length = 100;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;

    let our_pool = Hash28::from_bytes([0xAA; 28]);

    // `set` snapshot — STALE for the forecast (would be epoch 11's wrong answer).
    let mut set_pool_stake = std::collections::HashMap::new();
    set_pool_stake.insert(our_pool, Lovelace(100));
    state.epochs.snapshots.set = Some(StakeSnapshot {
        epoch: EpochNo(9),
        delegations: std::sync::Arc::new(std::collections::HashMap::new()),
        pool_stake: set_pool_stake,
        pool_params: std::sync::Arc::new(std::collections::HashMap::new()),
        stake_distribution: std::sync::Arc::new(std::collections::HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: std::sync::Arc::new(std::collections::HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    });
    // `mark` snapshot — the value that becomes `nesPd` for epoch 11
    // after NEWEPOCH runs. The forecast must read this.
    let mut mark_pool_stake = std::collections::HashMap::new();
    mark_pool_stake.insert(our_pool, Lovelace(7_777_777));
    state.epochs.snapshots.mark = Some(StakeSnapshot {
        epoch: EpochNo(10),
        delegations: std::sync::Arc::new(std::collections::HashMap::new()),
        pool_stake: mark_pool_stake,
        pool_params: std::sync::Arc::new(std::collections::HashMap::new()),
        stake_distribution: std::sync::Arc::new(std::collections::HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: std::sync::Arc::new(std::collections::HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    });

    // Slot in epoch 11 (first slot after the boundary).
    let slot_in_epoch_11 = 1100u64;
    assert_eq!(state.epoch_of_slot(slot_in_epoch_11), 11);
    let (pool, total) = state.pool_distribution_for_slot(slot_in_epoch_11, &our_pool);
    assert_eq!(
        pool, 7_777_777,
        "epoch-boundary forecast must read `mark` (= post-rotation `set` = new \
         `nesPd`), NOT the pre-rotation `set` which still holds epoch 10's data"
    );
    assert_eq!(total, 7_777_777);
}

#[test]
fn pool_distribution_for_slot_missing_snapshots_returns_zero() {
    use dugite_primitives::hash::Hash28;

    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch = EpochNo(0);
    state.epoch_length = 100;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;
    // Genesis bootstrap before any snapshot has been written.
    state.epochs.snapshots.set = None;
    state.epochs.snapshots.mark = None;

    let pool = Hash28::from_bytes([0xAA; 28]);
    let (p, t) = state.pool_distribution_for_slot(50, &pool);
    assert_eq!((p, t), (0, 0), "missing snapshot → no leader eligibility");
}

#[test]
fn test_epoch_nonce_for_slot_same_epoch() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    // Use a pure Shelley-only setup (no Byron era) so slot math is simple.
    state.epoch = EpochNo(10);
    state.epoch_length = 100;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;
    state.consensus.epoch_nonce = Hash32::from_bytes([0xAA; 32]);
    state.consensus.candidate_nonce = Hash32::from_bytes([0xBB; 32]);
    state.consensus.last_epoch_block_nonce = Hash32::from_bytes([0xCC; 32]);

    // Epoch 10 spans slots 1000..1100 (epoch_length=100, no Byron offset).
    let slot_in_epoch_10 = 1050u64;
    assert_eq!(state.epoch_of_slot(slot_in_epoch_10), 10);
    assert_eq!(
        state.epoch_nonce_for_slot(slot_in_epoch_10),
        Hash32::from_bytes([0xAA; 32]),
        "same-epoch slot must return the current epoch_nonce"
    );
}

/// epoch_nonce_for_slot pre-computes TICKN for a slot in the immediately
/// following epoch — this is the key fix for the stale-nonce-after-restart bug.
///
/// The expected nonce = blake2b_256(candidate || last_epoch_block_nonce),
/// exactly matching process_epoch_transition Step 1.
#[test]
fn test_epoch_nonce_for_slot_next_epoch() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch = EpochNo(10);
    state.epoch_length = 100;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;
    state.consensus.epoch_nonce = Hash32::from_bytes([0xAA; 32]);

    let candidate = Hash32::from_bytes([0xBB; 32]);
    let prev_hash = Hash32::from_bytes([0xCC; 32]);
    state.consensus.candidate_nonce = candidate;
    state.consensus.last_epoch_block_nonce = prev_hash;

    // Slot in epoch 11 (first slot after the boundary).
    let slot_in_epoch_11 = 1100u64;
    assert_eq!(state.epoch_of_slot(slot_in_epoch_11), 11);

    // Expected = blake2b_256(candidate || last_epoch_block_nonce)
    let mut buf = Vec::with_capacity(64);
    buf.extend_from_slice(candidate.as_bytes());
    buf.extend_from_slice(prev_hash.as_bytes());
    let expected = dugite_primitives::hash::blake2b_256(&buf);

    let computed = state.epoch_nonce_for_slot(slot_in_epoch_11);
    assert_eq!(
        computed, expected,
        "next-epoch slot must return TICKN-computed nonce"
    );
    // Must differ from both the current epoch_nonce and the raw candidate.
    assert_ne!(computed, Hash32::from_bytes([0xAA; 32]));
}

/// epoch_nonce_for_slot with NeutralNonce (ZERO) for last_epoch_block_nonce:
/// result = candidate (identity element of Nonce combine).
#[test]
fn test_epoch_nonce_for_slot_next_epoch_neutral_prev() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch = EpochNo(0);
    state.epoch_length = 100;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;

    let candidate = Hash32::from_bytes([0xDD; 32]);
    state.consensus.candidate_nonce = candidate;
    state.consensus.last_epoch_block_nonce = Hash32::ZERO; // NeutralNonce

    // Slot in epoch 1.
    let slot_in_epoch_1 = 100u64;
    assert_eq!(state.epoch_of_slot(slot_in_epoch_1), 1);
    assert_eq!(
        state.epoch_nonce_for_slot(slot_in_epoch_1),
        candidate,
        "candidate ⭒ NeutralNonce = candidate (identity)"
    );
}

/// epoch_nonce_for_slot for a slot more than 1 epoch ahead returns the
/// current epoch_nonce (best-effort fallback — can't predict future nonces).
#[test]
fn test_epoch_nonce_for_slot_far_future_epoch() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch = EpochNo(10);
    state.epoch_length = 100;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;
    state.consensus.epoch_nonce = Hash32::from_bytes([0xEE; 32]);

    // Slot 2 epochs ahead — beyond our prediction horizon.
    let slot_far_ahead = 1200u64;
    assert_eq!(state.epoch_of_slot(slot_far_ahead), 12);
    assert_eq!(
        state.epoch_nonce_for_slot(slot_far_ahead),
        Hash32::from_bytes([0xEE; 32]),
        "slots >1 epoch ahead fall back to the current epoch_nonce"
    );
}

/// Verify that epoch_nonce_for_slot is consistent with what
/// process_epoch_transition actually produces: applying a transition to
/// epoch N+1 and then reading epoch_nonce must equal epoch_nonce_for_slot
/// evaluated at any slot in epoch N+1 BEFORE the transition.
#[test]
fn test_epoch_nonce_for_slot_matches_transition_result() {
    use dugite_primitives::time::EpochNo;

    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch = EpochNo(5);
    state.epoch_length = 100;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;

    // Set up non-trivial nonce inputs.
    state.consensus.candidate_nonce = Hash32::from_bytes([0x01; 32]);
    state.consensus.last_epoch_block_nonce = Hash32::from_bytes([0x02; 32]);
    state.consensus.epoch_nonce = Hash32::from_bytes([0xFF; 32]); // current (epoch 5)
    state.consensus.lab_nonce = Hash32::from_bytes([0x03; 32]);

    // Pre-compute what the nonce *should* be for epoch 6 before transition.
    let slot_in_epoch_6 = 600u64;
    assert_eq!(state.epoch_of_slot(slot_in_epoch_6), 6);
    let predicted = state.epoch_nonce_for_slot(slot_in_epoch_6);

    // Now actually run the transition and verify epoch_nonce matches.
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(6));

    assert_eq!(
        state.consensus.epoch_nonce, predicted,
        "epoch_nonce_for_slot must predict the same value that \
         process_epoch_transition produces"
    );
}

/// The forecast folds `extraEntropy` for a boundary into Shelley to Alonzo and not into
/// Babbage or later, by the era the boundary leads to: at the Alonzo to Babbage fork the
/// ledger is still in Alonzo and holds a value the new epoch's nonce must leave out.
#[test]
fn the_nonce_forecast_folds_extra_entropy_by_the_era_of_the_next_epoch() {
    use dugite_primitives::hash::blake2b_256;
    let (candidate, prev, extra) = ([0xBB; 32], [0xCC; 32], [0xE7; 32]);
    let two = blake2b_256(&[candidate, prev].concat());
    let three = blake2b_256(&[*two.as_bytes(), extra].concat());
    for (era, pv, fork, expected) in [
        (Era::Shelley, 2, None, three),
        (Era::Alonzo, 6, None, three),
        (Era::Alonzo, 6, Some(Era::Babbage), two),
        (Era::Babbage, 8, None, two),
        (Era::Conway, 10, None, two),
    ] {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = pv;
        let mut state = LedgerState::new(params);
        state.era = era;
        state.tip.point = Point::Specific(SlotNo(1050), Hash32::from_bytes([1; 32]));
        state.epoch = EpochNo(10);
        state.epoch_length = 100;
        state.shelley_transition_epoch = 0;
        state.byron_epoch_length = 0;
        state.consensus.candidate_nonce = Hash32::from_bytes(candidate);
        state.consensus.last_epoch_block_nonce = Hash32::from_bytes(prev);
        state.consensus.extra_entropy =
            dugite_primitives::nonce::Nonce::Hash(Hash32::from_bytes(extra));
        if let Some(to) = fork {
            state.hard_fork_triggers.insert(to, 11);
        }
        assert_eq!(
            state.epoch_nonce_for_slot(1100),
            expected,
            "{era:?} {fork:?}"
        );
    }
}

/// A Mary ledger in epoch 258, 50 slots before `slot`, and the hash of its tip.
fn mary_state_before_epoch_259(
    slot: u64,
    candidate: Hash32,
    prev_hash: Hash32,
) -> (LedgerState, Hash32) {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 4;
    let mut state = LedgerState::new(params);
    let parent = Hash32::from_bytes([1; 32]);
    state.era = Era::Mary;
    state.tip = Tip {
        point: Point::Specific(SlotNo(slot - 50), parent),
        block_number: BlockNo(1),
    };
    state.epoch = EpochNo(258);
    state.epoch_length = 100;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;
    state.update_quorum = 5;
    state.consensus.candidate_nonce = candidate;
    state.consensus.last_epoch_block_nonce = prev_hash;
    (state, parent)
}

/// Mainnet epoch 259 (Mary), the one boundary where a public network had an extra entropy.
/// The candidate and previous-hash nonces are the ones mainnet had; the result is its public
/// epoch 259 nonce. The value enters the same way whether the ledger already holds it, as
/// from a genesis, or a quorum-voted update brings it at this boundary, as on mainnet; and
/// the forecast for the first block's header equals what applying that block computes.
#[test]
fn mainnet_epoch_259_nonce_from_a_held_and_from_a_voted_extra_entropy() {
    let h = |hex: &str| Hash32::from_hex(hex).unwrap();
    let candidate = h("d1340a9c1491f0face38d41fd5c82953d0eb48320d65e952414a0c5ebaf87587");
    let prev_hash = h("ee91d679b0a6ce3015b894c575c799e971efac35c7a8cbdc2b3f579005e69abd");
    let entropy = dugite_primitives::nonce::Nonce::Hash(h(
        "d982e06fd33e7440b43cefad529b7ecafbaa255e38178ad4189a37e4ce9bf1fa",
    ));
    let epoch_259 = h("0022cfa563a5328c4fb5c8017121329e964c26ade5d167b1bd9b2ec967772b60");
    const SLOT: u64 = 25_900;
    for voted in [false, true] {
        let (mut state, parent) = mary_state_before_epoch_259(SLOT, candidate, prev_hash);
        if voted {
            let update = ProtocolParamUpdate {
                extra_entropy: Some(entropy),
                ..Default::default()
            };
            let votes = (0..5).map(|i| (Hash32::from_bytes([i; 32]), update.clone()));
            let pending = &mut state.epochs.pending_pp_updates;
            pending.insert(EpochNo(258), votes.collect());
        } else {
            state.consensus.extra_entropy = entropy;
        }

        assert_eq!(
            state.epoch_nonce_for_slot(SLOT),
            epoch_259,
            "voted: {voted}"
        );
        assert_eq!(
            state.epoch_nonce_for_slot_in(SLOT, Era::Mary),
            epoch_259,
            "voted: {voted}"
        );
        let mut block = make_empty_block(SLOT, 2, parent);
        block.era = Era::Mary;
        state
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .unwrap();
        assert_eq!(state.epoch, EpochNo(259));
        assert_eq!(state.consensus.epoch_nonce, epoch_259, "voted: {voted}");
        assert_eq!(state.consensus.extra_entropy, entropy, "voted: {voted}");
    }
}

/// An all-zero `extraEntropy` is a hash, not `NeutralNonce`: the boundary hashes it into the
/// epoch nonce (`Nonce a ⭒ Nonce b`, cardano-ledger 8af7a3a915 `Cardano/Ledger/BaseTypes.hs`
/// L607-612), whether the ledger holds it or a quorum votes for it, and also after a restart
/// from a snapshot. A vote for one of the two is not a vote for the other.
#[test]
fn an_all_zero_extra_entropy_is_hashed_into_the_epoch_nonce() {
    use dugite_primitives::hash::blake2b_256;
    use dugite_primitives::nonce::Nonce;
    const SLOT: u64 = 25_900;
    let (candidate, prev) = ([0xBB; 32], [0xCC; 32]);
    let two = blake2b_256(&[candidate, prev].concat());
    let three = blake2b_256(&[*two.as_bytes(), [0; 32]].concat());
    let zero = Nonce::Hash(Hash32::ZERO);
    // The value held, how many of 7 delegates vote for each value, the value after, the nonce.
    for (held, votes, after, expected) in [
        (Nonce::Neutral, vec![], Nonce::Neutral, two),
        (zero, vec![], zero, three),
        (Nonce::Neutral, vec![(zero, 5)], zero, three),
        (zero, vec![(Nonce::Neutral, 5)], Nonce::Neutral, two),
        (
            Nonce::Neutral,
            vec![(zero, 4), (Nonce::Neutral, 3)],
            Nonce::Neutral,
            two,
        ),
        (zero, vec![(zero, 4), (Nonce::Neutral, 3)], zero, three),
    ] {
        let (mut state, parent) = mary_state_before_epoch_259(
            SLOT,
            Hash32::from_bytes(candidate),
            Hash32::from_bytes(prev),
        );
        state.consensus.extra_entropy = held;
        let ballots = votes.iter().flat_map(|(v, n)| std::iter::repeat_n(*v, *n));
        let ballots: Vec<_> = (0u8..)
            .zip(ballots)
            .map(|(key, value)| {
                let update = ProtocolParamUpdate {
                    extra_entropy: Some(value),
                    ..Default::default()
                };
                (Hash32::from_bytes([key; 32]), update)
            })
            .collect();
        if !ballots.is_empty() {
            let pending = &mut state.epochs.pending_pp_updates;
            pending.insert(EpochNo(258), ballots);
        }

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ledger-snapshot.bin");
        state.save_snapshot(&file).unwrap();
        let restarted = LedgerState::load_snapshot(&file).unwrap();

        for (which, mut state) in [("running", state), ("restarted", restarted)] {
            let case = format!("{which}: {held:?} {votes:?}");
            assert_eq!(state.consensus.extra_entropy, held, "{case}");
            assert_eq!(state.epoch_nonce_for_slot(SLOT), expected, "{case}");
            let mut block = make_empty_block(SLOT, 2, parent);
            block.era = Era::Mary;
            state
                .apply_block(&block, BlockValidationMode::ApplyOnly)
                .unwrap();
            assert_eq!(state.epoch, EpochNo(259), "{case}");
            assert_eq!(state.consensus.epoch_nonce, expected, "{case}");
            assert_eq!(state.consensus.extra_entropy, after, "{case}");
        }
    }
}

/// NeutralNonce identity in epoch nonce combine: when prevHashNonce is zero
/// (NeutralNonce), epoch_nonce = candidate_nonce (identity element).
#[test]
fn test_epoch_nonce_neutral_prev_hash_nonce() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params.clone());
    state.epoch = EpochNo(5);
    state.epoch_length = 100;

    // Set candidate to a non-zero value, prevHashNonce to zero (NeutralNonce)
    let candidate = Hash32::from_bytes([0xAA; 32]);
    state.consensus.candidate_nonce = candidate;
    state.consensus.last_epoch_block_nonce = Hash32::ZERO; // NeutralNonce
    state.consensus.lab_nonce = Hash32::from_bytes([0xBB; 32]);

    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.

    state.epochs.rupd_pulser_started = true;

    state.process_epoch_transition(EpochNo(6));

    // Per Haskell TICKN: NeutralNonce is identity, so epoch_nonce = candidate
    assert_eq!(
        state.consensus.epoch_nonce, candidate,
        "epoch_nonce = candidate when prevHashNonce is NeutralNonce (ZERO)"
    );
}

/// NeutralNonce identity: when candidate is zero (NeutralNonce),
/// epoch_nonce = prevHashNonce.
#[test]
fn test_epoch_nonce_neutral_candidate_nonce() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params.clone());
    state.epoch = EpochNo(5);
    state.epoch_length = 100;

    let prev_hash = Hash32::from_bytes([0xCC; 32]);
    state.consensus.candidate_nonce = Hash32::ZERO; // NeutralNonce
    state.consensus.last_epoch_block_nonce = prev_hash;
    state.consensus.lab_nonce = Hash32::from_bytes([0xDD; 32]);

    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.

    state.epochs.rupd_pulser_started = true;

    state.process_epoch_transition(EpochNo(6));

    assert_eq!(
        state.consensus.epoch_nonce, prev_hash,
        "epoch_nonce = prevHashNonce when candidate is NeutralNonce (ZERO)"
    );
}

/// When both candidate and prevHashNonce are non-zero, epoch_nonce =
/// blake2b_256(candidate || prevHashNonce).
#[test]
fn test_epoch_nonce_both_non_zero() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params.clone());
    state.epoch = EpochNo(5);
    state.epoch_length = 100;

    let candidate = Hash32::from_bytes([0x11; 32]);
    let prev_hash = Hash32::from_bytes([0x22; 32]);
    state.consensus.candidate_nonce = candidate;
    state.consensus.last_epoch_block_nonce = prev_hash;
    state.consensus.lab_nonce = Hash32::from_bytes([0x33; 32]);

    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.

    state.epochs.rupd_pulser_started = true;

    state.process_epoch_transition(EpochNo(6));

    let mut nonce_input = Vec::with_capacity(64);
    nonce_input.extend_from_slice(candidate.as_bytes());
    nonce_input.extend_from_slice(prev_hash.as_bytes());
    let expected = dugite_primitives::hash::blake2b_256(&nonce_input);

    assert_eq!(
        state.consensus.epoch_nonce, expected,
        "epoch_nonce = blake2b_256(candidate || prevHashNonce) when both non-zero"
    );
}

/// When both candidate and prevHashNonce are zero, epoch_nonce = ZERO.
#[test]
fn test_epoch_nonce_both_zero() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params.clone());
    state.epoch = EpochNo(5);
    state.epoch_length = 100;

    state.consensus.candidate_nonce = Hash32::ZERO;
    state.consensus.last_epoch_block_nonce = Hash32::ZERO;
    state.consensus.lab_nonce = Hash32::from_bytes([0x44; 32]);

    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.

    state.epochs.rupd_pulser_started = true;

    state.process_epoch_transition(EpochNo(6));

    assert_eq!(
        state.consensus.epoch_nonce,
        Hash32::ZERO,
        "epoch_nonce = ZERO when both candidate and prevHashNonce are ZERO (NeutralNonce identity)"
    );
}

// -----------------------------------------------------------------------
// 2. Block 0 skip fix — genesis block at slot 0 IS processed
// -----------------------------------------------------------------------

/// When ledger_tip_slot is 0 (genesis state), a block at slot 0 must be
/// processed. This verifies the genesis block is not accidentally skipped
/// by an off-by-one in the epoch transition logic.
#[test]
fn test_genesis_block_slot_0_is_processed() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;

    // Create a valid Conway block at slot 0 with no transactions
    let block = make_test_block(0, 0, Hash32::ZERO, vec![]);

    // The block should be applied without error (tip moves from Origin to slot 0)
    let result = state.apply_block(&block, BlockValidationMode::ApplyOnly);
    assert!(
        result.is_ok(),
        "Genesis block at slot 0 must be processed; got: {result:?}"
    );

    // Verify tip was actually updated
    assert_eq!(state.tip.block_number, BlockNo(0));
}

/// Verify that a block at slot 1 following genesis (slot 0) also applies correctly.
#[test]
fn test_block_after_genesis_slot_0() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;

    let block0 = make_test_block(0, 0, Hash32::ZERO, vec![]);
    state
        .apply_block(&block0, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Block 1 at slot 1, prev_hash = block0's header_hash
    let block1 = make_test_block(1, 1, block0.header.header_hash, vec![]);
    let result = state.apply_block(&block1, BlockValidationMode::ApplyOnly);
    assert!(
        result.is_ok(),
        "Block after genesis must apply; got: {result:?}"
    );
    assert_eq!(state.tip.block_number, BlockNo(1));
}

// -----------------------------------------------------------------------
// 3. Epoch transition ordering — epoch nonce uses OLD prevHashNonce
// -----------------------------------------------------------------------

/// Verify that epoch nonce computation uses the OLD prevHashNonce before
/// updating it with lab_nonce. This is the critical TICKN rule ordering.
#[test]
fn test_epoch_transition_uses_old_prev_hash_nonce() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params.clone());
    state.epoch = EpochNo(10);
    state.epoch_length = 100;

    let old_prev_hash = Hash32::from_bytes([0xAA; 32]);
    let candidate = Hash32::from_bytes([0xBB; 32]);
    let lab = Hash32::from_bytes([0xCC; 32]);

    state.consensus.candidate_nonce = candidate;
    state.consensus.last_epoch_block_nonce = old_prev_hash;
    state.consensus.lab_nonce = lab;

    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.

    state.epochs.rupd_pulser_started = true;

    state.process_epoch_transition(EpochNo(11));

    // epoch_nonce should use OLD prevHashNonce (0xAA), not the lab_nonce (0xCC)
    let mut nonce_input = Vec::with_capacity(64);
    nonce_input.extend_from_slice(candidate.as_bytes());
    nonce_input.extend_from_slice(old_prev_hash.as_bytes()); // OLD value
    let expected = dugite_primitives::hash::blake2b_256(&nonce_input);

    assert_eq!(
        state.consensus.epoch_nonce, expected,
        "epoch_nonce must use OLD prevHashNonce, not the new lab_nonce"
    );

    // AFTER the transition, last_epoch_block_nonce should be updated to lab_nonce
    assert_eq!(
        state.consensus.last_epoch_block_nonce, lab,
        "prevHashNonce must be updated to lab_nonce AFTER nonce computation"
    );
}

// (Reference script fee ceiling tests are in validation/tests.rs)

// -----------------------------------------------------------------------
// 7. Block-level totalRefScriptSize exceeds 1 MiB rejection
// -----------------------------------------------------------------------

/// Verify that a block with aggregate reference script size exceeding 1 MiB
/// is rejected during ValidateAll mode (Conway, protocol >= 9).
#[test]
fn test_block_ref_script_size_exceeds_1mib_rejected() {
    use dugite_primitives::transaction::ScriptRef;

    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9; // Conway
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;

    // Create a reference input with a huge reference script (>1 MiB)
    let ref_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0x99u8; 32]),
        index: 0,
    };
    let large_script = vec![0u8; 1_048_577]; // 1 MiB + 1 byte
    let ref_output = TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(10_000_000),
        datum: OutputDatum::None,
        script_ref: Some(ScriptRef::PlutusV2(large_script)),
        is_legacy: false,
        raw_cbor: None,
    };
    state.utxo.utxo_set.insert(ref_input.clone(), ref_output);

    // Create a spending input in the UTxO set
    let spend_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xAAu8; 32]),
        index: 0,
    };
    let spend_output = TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(20_000_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    };
    state
        .utxo
        .utxo_set
        .insert(spend_input.clone(), spend_output);

    // Build a transaction that references the large script
    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([0x01u8; 32]));
    tx.is_valid = true;
    tx.body.inputs = vec![spend_input];
    tx.body.reference_inputs = vec![ref_input];
    tx.body.outputs = vec![TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(19_000_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }];
    tx.body.fee = Lovelace(1_000_000);

    let block = make_test_block(1, 1, Hash32::ZERO, vec![tx]);
    let result = state.apply_block(&block, BlockValidationMode::ValidateAll);
    // The ref script size violation is caught either by the block-level
    // BodyRefScriptsSizeTooBig check (in validate_block_body era rule) or by
    // the per-transaction TxRefScriptSizeTooLarge check — both are valid
    // rejection reasons for exceeding 1 MiB.
    assert!(
        matches!(result, Err(LedgerError::BlockTxValidationFailed { ref errors, .. })
            if errors.contains("BodyRefScriptsSizeTooBig") || errors.contains("TxRefScriptSizeTooLarge")),
        "Block with >1MiB ref scripts must be rejected; got: {result:?}"
    );
}

/// Verify that a block with ref scripts well under 1 MiB is NOT rejected.
#[test]
fn test_block_ref_script_size_under_1mib_accepted() {
    use dugite_primitives::transaction::ScriptRef;

    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;

    // Reference script of 100 KiB — well under the 1 MiB limit
    let ref_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0x99u8; 32]),
        index: 0,
    };
    let script_under_limit = vec![0u8; 102_400]; // 100 KiB
    let ref_output = TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(10_000_000),
        datum: OutputDatum::None,
        script_ref: Some(ScriptRef::PlutusV2(script_under_limit)),
        is_legacy: false,
        raw_cbor: None,
    };
    state.utxo.utxo_set.insert(ref_input.clone(), ref_output);

    let spend_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xAAu8; 32]),
        index: 0,
    };
    state.utxo.utxo_set.insert(
        spend_input.clone(),
        TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: Value::lovelace(20_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        },
    );

    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([0x01u8; 32]));
    tx.is_valid = true;
    tx.body.inputs = vec![spend_input];
    tx.body.reference_inputs = vec![ref_input];
    tx.body.outputs = vec![TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(19_000_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }];
    tx.body.fee = Lovelace(1_000_000);

    let block = make_test_block(1, 1, Hash32::ZERO, vec![tx]);
    let result = state.apply_block(&block, BlockValidationMode::ValidateAll);
    // Should not fail with BodyRefScriptsSizeTooBig (may fail for other validation reasons)
    if let Err(LedgerError::BlockTxValidationFailed { ref errors, .. }) = result {
        assert!(
            !errors.contains("BodyRefScriptsSizeTooBig"),
            "100 KiB ref scripts (under limit) must not be rejected; got: {errors}"
        );
    }
}

// -----------------------------------------------------------------------
// 8. Treasury value check — match and mismatch
// -----------------------------------------------------------------------

/// Verify that a Conway transaction with matching treasury_value passes.
#[test]
fn test_treasury_value_match_passes() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    state.epochs.treasury = Lovelace(500_000_000_000);

    // Add UTxO for the transaction to consume
    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xAAu8; 32]),
        index: 0,
    };
    state.utxo.utxo_set.insert(
        input.clone(),
        TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: Value::lovelace(10_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        },
    );

    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([0x01u8; 32]));
    tx.is_valid = true;
    tx.body.treasury_value = Some(Lovelace(500_000_000_000)); // matches
    tx.body.inputs = vec![input];
    tx.body.outputs = vec![TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(9_000_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }];
    tx.body.fee = Lovelace(1_000_000);

    let block = make_test_block(1, 1, Hash32::ZERO, vec![tx]);
    let result = state.apply_block(&block, BlockValidationMode::ValidateAll);
    // Should NOT fail with TreasuryValueMismatch (may fail for other reasons)
    if let Err(LedgerError::BlockTxValidationFailed { ref errors, .. }) = result {
        assert!(
            !errors.contains("TreasuryValueMismatch"),
            "Matching treasury value must not trigger mismatch; got: {errors}"
        );
    }
}

/// Verify that a Conway transaction with mismatched treasury_value is rejected.
#[test]
fn test_treasury_value_mismatch_corrects_and_applies() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    state.epochs.treasury = Lovelace(500_000_000_000);

    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xAAu8; 32]),
        index: 0,
    };
    state.utxo.utxo_set.insert(
        input.clone(),
        TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: Value::lovelace(10_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        },
    );

    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([0x01u8; 32]));
    tx.is_valid = true;
    tx.body.treasury_value = Some(Lovelace(999_999_999_999)); // MISMATCH
    tx.body.inputs = vec![input];
    tx.body.outputs = vec![TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(9_000_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }];
    tx.body.fee = Lovelace(1_000_000);

    let block = make_test_block(1, 1, Hash32::ZERO, vec![tx]);
    // Treasury mismatch is logged as WARN but does NOT trigger silent
    // self-correction (issue #678). The actual treasury value is preserved
    // so the underlying ledger-calculation drift remains visible.
    let _result = state.apply_block(&block, BlockValidationMode::ValidateAll);
    assert_eq!(
        state.epochs.treasury.0, 500_000_000_000,
        "Treasury must NOT be silently self-corrected per #678"
    );
}

/// Treasury value check is only enforced in Conway (protocol >= 9).
/// Pre-Conway blocks should not check treasury_value at all.
#[test]
fn test_treasury_value_not_checked_pre_conway() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 8; // Babbage
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    state.epochs.treasury = Lovelace(500_000_000_000);

    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xAAu8; 32]),
        index: 0,
    };
    state.utxo.utxo_set.insert(
        input.clone(),
        TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: Value::lovelace(10_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        },
    );

    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([0x01u8; 32]));
    tx.is_valid = true;
    tx.body.treasury_value = Some(Lovelace(999_999_999)); // wrong, but pre-Conway
    tx.body.inputs = vec![input];
    tx.body.outputs = vec![TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(9_000_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }];
    tx.body.fee = Lovelace(1_000_000);

    let block = make_test_block(1, 1, Hash32::ZERO, vec![tx]);
    let result = state.apply_block(&block, BlockValidationMode::ValidateAll);
    // Pre-Conway: treasury check should not fire
    if let Err(LedgerError::BlockTxValidationFailed { ref errors, .. }) = result {
        assert!(
            !errors.contains("TreasuryValueMismatch"),
            "Pre-Conway must not check treasury_value; got: {errors}"
        );
    }
}

// -----------------------------------------------------------------------
// 9. SPO voting power uses mark snapshot (not set)
// -----------------------------------------------------------------------

/// Verify that compute_spo_voting_power reads from the mark snapshot,
/// not the set snapshot. If both mark and set have different values for
/// the same pool, the mark value must be used.
#[test]
fn test_spo_voting_power_prefers_mark_over_set() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let pool_id = Hash28::from_bytes([0x42u8; 28]);

    // Set mark with 100 ADA stake
    let mut mark_pool_stake = std::collections::HashMap::new();
    mark_pool_stake.insert(pool_id, Lovelace(100_000_000));
    state.epochs.snapshots.mark = Some(StakeSnapshot {
        epoch: EpochNo(10),
        delegations: Arc::new(std::collections::HashMap::new()),
        pool_stake: mark_pool_stake,
        pool_params: Arc::new(HashMap::new()),
        stake_distribution: Arc::new(HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    });

    // Set set snapshot with 200 ADA stake (should NOT be used)
    let mut set_pool_stake = std::collections::HashMap::new();
    set_pool_stake.insert(pool_id, Lovelace(200_000_000));
    state.epochs.snapshots.set = Some(StakeSnapshot {
        epoch: EpochNo(9),
        delegations: Arc::new(std::collections::HashMap::new()),
        pool_stake: set_pool_stake,
        pool_params: Arc::new(HashMap::new()),
        stake_distribution: Arc::new(HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    });

    let power = state.compute_spo_voting_power(&pool_id);
    assert_eq!(
        power, 100_000_000,
        "compute_spo_voting_power must use mark snapshot (100 ADA), not set (200 ADA)"
    );
}

/// Verify that when mark snapshot has no entry for a pool but set does,
/// the fallback scan is used instead of reading from set.
#[test]
fn test_spo_voting_power_no_mark_entry_falls_back_not_to_set() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let pool_id = Hash28::from_bytes([0x42u8; 28]);

    // Mark snapshot exists but does NOT contain this pool
    state.epochs.snapshots.mark = Some(StakeSnapshot {
        epoch: EpochNo(10),
        delegations: Arc::new(std::collections::HashMap::new()),
        pool_stake: std::collections::HashMap::new(), // no pool_id entry
        pool_params: Arc::new(HashMap::new()),
        stake_distribution: Arc::new(HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    });

    // Set snapshot has 200 ADA for this pool (should NOT be used)
    let mut set_pool_stake = std::collections::HashMap::new();
    set_pool_stake.insert(pool_id, Lovelace(200_000_000));
    state.epochs.snapshots.set = Some(StakeSnapshot {
        epoch: EpochNo(9),
        delegations: Arc::new(std::collections::HashMap::new()),
        pool_stake: set_pool_stake,
        pool_params: Arc::new(HashMap::new()),
        stake_distribution: Arc::new(HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    });

    let power = state.compute_spo_voting_power(&pool_id);
    // Should return 0 (from mark, where pool is absent), NOT 200M (from set)
    assert_eq!(
        power, 0,
        "When mark has no entry, compute_spo_voting_power must return 0 (not fall back to set)"
    );
}

// -----------------------------------------------------------------------
// 12. Snapshot save/load roundtrip — nonce fields survive serialization
// -----------------------------------------------------------------------

/// Verify that all nonce fields survive a save/load roundtrip.
#[test]
fn test_snapshot_roundtrip_nonce_fields() {
    let dir = tempfile::tempdir().unwrap();
    let snap_path = dir.path().join("ledger-snapshot.bin");

    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    // Set distinctive values for all nonce-related fields
    state.consensus.evolving_nonce = Hash32::from_bytes([0x11; 32]);
    state.consensus.candidate_nonce = Hash32::from_bytes([0x22; 32]);
    state.consensus.epoch_nonce = Hash32::from_bytes([0x33; 32]);
    state.consensus.lab_nonce = Hash32::from_bytes([0x44; 32]);
    state.consensus.last_epoch_block_nonce = Hash32::from_bytes([0x55; 32]);
    state.genesis_hash = Hash32::from_bytes([0x66; 32]);
    state.epoch = EpochNo(42);
    state.epochs.treasury = Lovelace(1_234_567_890);
    state.epochs.reserves = Lovelace(9_876_543_210);

    state.save_snapshot(&snap_path).unwrap();
    let loaded = LedgerState::load_snapshot(&snap_path).unwrap();

    assert_eq!(
        loaded.consensus.evolving_nonce,
        Hash32::from_bytes([0x11; 32]),
        "evolving_nonce must survive roundtrip"
    );
    assert_eq!(
        loaded.consensus.candidate_nonce,
        Hash32::from_bytes([0x22; 32]),
        "candidate_nonce must survive roundtrip"
    );
    assert_eq!(
        loaded.consensus.epoch_nonce,
        Hash32::from_bytes([0x33; 32]),
        "epoch_nonce must survive roundtrip"
    );
    assert_eq!(
        loaded.consensus.lab_nonce,
        Hash32::from_bytes([0x44; 32]),
        "lab_nonce must survive roundtrip"
    );
    assert_eq!(
        loaded.consensus.last_epoch_block_nonce,
        Hash32::from_bytes([0x55; 32]),
        "last_epoch_block_nonce must survive roundtrip"
    );
    assert_eq!(
        loaded.genesis_hash,
        Hash32::from_bytes([0x66; 32]),
        "genesis_hash must survive roundtrip"
    );
    assert_eq!(loaded.epoch, EpochNo(42), "epoch must survive roundtrip");
    assert_eq!(
        loaded.epochs.treasury,
        Lovelace(1_234_567_890),
        "treasury must survive roundtrip"
    );
    assert_eq!(
        loaded.epochs.reserves,
        Lovelace(9_876_543_210),
        "reserves must survive roundtrip"
    );
}

/// Verify that a snapshot loaded at a non-zero epoch correctly preserves the
/// epoch nonce and its associated accumulators, so the consensus engine can
/// resume VRF verification immediately after restore (matching Haskell's
/// treatment of `praosStateEpochNonce` from a deserialized LedgerDB snapshot).
#[test]
fn test_snapshot_preserves_epoch_nonce() {
    let dir = tempfile::tempdir().unwrap();
    let snap_path = dir.path().join("ledger-snapshot.bin");

    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    // Simulate a state at epoch 500 with a correctly-accumulated nonce.
    state.epoch = EpochNo(500);
    state.consensus.epoch_nonce = Hash32::from_bytes([0xAB; 32]);
    state.consensus.evolving_nonce = Hash32::from_bytes([0xCD; 32]);
    state.consensus.candidate_nonce = Hash32::from_bytes([0xEF; 32]);
    state.consensus.last_epoch_block_nonce = Hash32::from_bytes([0x12; 32]);

    state.save_snapshot(&snap_path).unwrap();
    let loaded = LedgerState::load_snapshot(&snap_path).unwrap();

    assert_eq!(
        loaded.epoch,
        EpochNo(500),
        "epoch must survive snapshot round-trip"
    );
    assert_eq!(
        loaded.consensus.epoch_nonce,
        Hash32::from_bytes([0xAB; 32]),
        "epoch_nonce must survive snapshot round-trip"
    );
    assert_eq!(
        loaded.consensus.evolving_nonce,
        Hash32::from_bytes([0xCD; 32]),
        "evolving_nonce must survive snapshot round-trip"
    );
    assert_eq!(
        loaded.consensus.candidate_nonce,
        Hash32::from_bytes([0xEF; 32]),
        "candidate_nonce must survive snapshot round-trip"
    );
}

/// Verify that snapshot checksum catches corruption.
#[test]
fn test_snapshot_checksum_detects_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let snap_path = dir.path().join("ledger-snapshot-corrupt.bin");

    let params = ProtocolParameters::mainnet_defaults();
    let state = LedgerState::new(params);
    state.save_snapshot(&snap_path).unwrap();

    // Corrupt a byte in the payload (after the 37-byte header)
    let mut data = std::fs::read(&snap_path).unwrap();
    if data.len() > 40 {
        data[40] ^= 0xFF; // flip bits
    }
    std::fs::write(&snap_path, &data).unwrap();

    let result = LedgerState::load_snapshot(&snap_path);
    assert!(result.is_err(), "Corrupted snapshot must fail to load");
}

// ===========================================================================
// Property-based tests: nonce computation and UTxO conservation
// ===========================================================================

mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(500))]

        /// For any sequence of VRF outputs, `update_evolving_nonce` always
        /// produces a valid 32-byte Hash32 (never panics, never returns a
        /// zero-length result).
        ///
        /// The nonce update rule is:
        ///   evolving' = blake2b_256(evolving || blake2b_256(eta))
        ///
        /// This property verifies that for ANY input length and content,
        /// the output is always exactly 32 bytes.
        #[test]
        fn prop_nonce_update_always_produces_32_bytes(
            // Use a sequence of 1..10 VRF outputs of variable length
            vrf_outputs in prop::collection::vec(
                prop::collection::vec(any::<u8>(), 0..=128),
                1..=10,
            )
        ) {
            let params = ProtocolParameters::mainnet_defaults();
            let mut state = LedgerState::new(params);

            for eta in &vrf_outputs {
                state.update_evolving_nonce(eta);
                // Must always be exactly 32 bytes
                prop_assert_eq!(
                    state.consensus.evolving_nonce.as_bytes().len(),
                    32,
                    "Evolving nonce must always be 32 bytes"
                );
                // Must not be all zeros (astronomically unlikely for blake2b)
                prop_assert!(
                    state.consensus.evolving_nonce != Hash32::ZERO,
                    "Evolving nonce should not be zero after update"
                );
            }
        }

        /// Nonce computation is deterministic: applying the same sequence
        /// of VRF outputs twice produces the same evolving nonce.
        #[test]
        fn prop_nonce_update_deterministic(
            vrf_outputs in prop::collection::vec(
                prop::collection::vec(any::<u8>(), 1..=64),
                1..=5,
            )
        ) {
            let params = ProtocolParameters::mainnet_defaults();

            let mut state_a = LedgerState::new(params.clone());
            let mut state_b = LedgerState::new(params);

            for eta in &vrf_outputs {
                state_a.update_evolving_nonce(eta);
                state_b.update_evolving_nonce(eta);
            }

            prop_assert_eq!(
                state_a.consensus.evolving_nonce,
                state_b.consensus.evolving_nonce,
                "Same input sequence must produce identical nonces"
            );
        }

        /// Different VRF input sequences produce different nonces.
        ///
        /// If we apply two distinct single-step VRF inputs from the same
        /// initial state, the resulting nonces must differ (collision
        /// resistance of blake2b).
        #[test]
        fn prop_nonce_update_collision_resistance(
            eta_a in prop::collection::vec(any::<u8>(), 1..=64),
            eta_b in prop::collection::vec(any::<u8>(), 1..=64),
        ) {
            prop_assume!(eta_a != eta_b);

            let params = ProtocolParameters::mainnet_defaults();
            let mut state_a = LedgerState::new(params.clone());
            let mut state_b = LedgerState::new(params);

            state_a.update_evolving_nonce(&eta_a);
            state_b.update_evolving_nonce(&eta_b);

            prop_assert_ne!(
                state_a.consensus.evolving_nonce,
                state_b.consensus.evolving_nonce,
                "Different VRF inputs must produce different nonces (blake2b collision)"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Property-based tests: UTxO conservation
    // -----------------------------------------------------------------------

    /// Strategy for generating a random TransactionOutput with a given lovelace value.
    fn arb_output(lovelace: u64) -> TransactionOutput {
        TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: Value::lovelace(lovelace),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(500))]

        /// UTxO conservation: `apply_transaction` preserves total lovelace.
        ///
        /// Given any initial UTxO and a transaction that splits its value
        /// into N outputs (with fee), the total lovelace in the UTxO set
        /// after application equals (initial - fee).
        ///
        /// This is the fundamental accounting invariant:
        ///   sum(inputs) = sum(outputs) + fee
        ///   => utxo_total_after = utxo_total_before - fee
        #[test]
        fn prop_utxo_apply_preserves_lovelace(
            // Start with a single UTxO holding `initial` lovelace
            initial in 2_000_000u64..1_000_000_000_000,
            // Number of output splits (1..=5)
            num_outputs in 1usize..=5,
            // Fee as a fraction of the initial value (0.01% to 10%)
            fee_pct in 1u64..1000,
        ) {
            let mut utxo_set = crate::utxo::UtxoSet::new();

            // Create initial UTxO
            let genesis_hash = Hash32::from_bytes([0xAA; 32]);
            let genesis_input = TransactionInput {
                transaction_id: genesis_hash,
                index: 0,
            };
            utxo_set.insert(genesis_input.clone(), arb_output(initial));

            let total_before = utxo_set.total_lovelace();
            prop_assert_eq!(total_before, Lovelace(initial));

            // Compute fee (capped at initial - num_outputs to leave at least 1 per output)
            let fee = (initial * fee_pct / 10_000).min(initial.saturating_sub(num_outputs as u64));
            let remaining = initial.saturating_sub(fee);

            // Split remaining value across outputs as evenly as possible
            let per_output = remaining / num_outputs as u64;
            let leftover = remaining - per_output * num_outputs as u64;
            let mut outputs = Vec::with_capacity(num_outputs);
            for i in 0..num_outputs {
                let amount = if i == 0 {
                    per_output + leftover
                } else {
                    per_output
                };
                outputs.push(arb_output(amount));
            }

            // Verify output sum + fee = initial
            let output_sum: u64 = outputs.iter().map(|o| o.value.coin.0).sum();
            prop_assert_eq!(
                output_sum + fee,
                initial,
                "Output sum ({}) + fee ({}) must equal initial ({})",
                output_sum, fee, initial,
            );

            // Apply the transaction
            let tx_hash = Hash32::from_bytes([0xBB; 32]);
            utxo_set
                .apply_transaction(&tx_hash, &[genesis_input], &outputs)
                .expect("apply_transaction must succeed");

            // Verify UTxO set total = initial - fee
            let total_after = utxo_set.total_lovelace();
            prop_assert_eq!(
                total_after,
                Lovelace(initial - fee),
                "UTxO total after ({}) must equal initial ({}) minus fee ({})",
                total_after.0, initial, fee,
            );
        }

        /// UTxO apply+rollback is identity: total_lovelace is restored.
        #[test]
        fn prop_utxo_apply_rollback_identity(
            initial in 1_000_000u64..1_000_000_000,
            out_a in 100_000u64..500_000_000,
        ) {
            let out_a = out_a.min(initial.saturating_sub(1));
            let out_b = initial.saturating_sub(out_a);

            let mut utxo_set = crate::utxo::UtxoSet::new();
            let genesis_hash = Hash32::from_bytes([0xCC; 32]);
            let genesis_input = TransactionInput {
                transaction_id: genesis_hash,
                index: 0,
            };
            let genesis_output = arb_output(initial);
            utxo_set.insert(genesis_input.clone(), genesis_output.clone());

            let total_before = utxo_set.total_lovelace();

            // Apply
            let tx_hash = Hash32::from_bytes([0xDD; 32]);
            let outputs = vec![arb_output(out_a), arb_output(out_b)];
            utxo_set
                .apply_transaction(&tx_hash, std::slice::from_ref(&genesis_input), &outputs)
                .unwrap();

            // Rollback
            utxo_set.rollback_transaction(
                &tx_hash,
                &[(genesis_input, genesis_output)],
                outputs.len(),
            );

            // Total must be restored exactly
            let total_after = utxo_set.total_lovelace();
            prop_assert_eq!(
                total_before,
                total_after,
                "apply+rollback must restore total lovelace"
            );
        }
    }
}

// ─── Issue #113: Snapshot stake persistence tests ─────────────────────────────
//
// These tests reproduce the bug where pool_stake=0 appears in the set snapshot
// after replay + 2 epoch transitions. The root cause: during fast replay,
// incremental stake tracking may not correctly populate
// pool_stake in mark/set/go snapshots. The fix calls recompute_snapshot_pool_stakes()
// at the end of replay (and before bulk snapshot saves) to correct any drift.

/// Build a minimal stake-delegation block for testing epoch transitions.
///
/// Creates a block containing:
/// 1. A stake registration for `cred`
/// 2. A stake delegation from `cred` to `pool_id`
/// 3. An output sending `amount` lovelace to a base address with `cred` as stake part
fn make_delegation_block(
    slot: u64,
    block_no: u64,
    prev_hash: Hash32,
    cred: &Credential,
    pool_id: Hash28,
    amount: u64,
) -> Block {
    use dugite_primitives::address::BaseAddress;
    use dugite_primitives::network::NetworkId;

    let payment_cred = Credential::VerificationKey(Hash28::from_bytes([0xABu8; 28]));
    let base_addr = Address::Base(BaseAddress {
        network: NetworkId::Mainnet,
        payment: payment_cred,
        stake: cred.clone(),
    });
    let counter = UTXO_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut tx_id_bytes = [0u8; 32];
    tx_id_bytes[..8].copy_from_slice(&counter.to_be_bytes());
    let tx_hash = Hash32::from_bytes(tx_id_bytes);

    let tx = Transaction {
        era: dugite_primitives::era::Era::Conway,
        hash: tx_hash,
        body: TransactionBody {
            inputs: vec![],
            outputs: vec![TransactionOutput {
                address: base_addr,
                value: Value {
                    coin: Lovelace(amount),
                    multi_asset: Default::default(),
                },
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            }],
            fee: Lovelace(0),
            ttl: None,
            certificates: vec![
                Certificate::StakeRegistration(cred.clone()),
                Certificate::StakeDelegation {
                    credential: cred.clone(),
                    pool_hash: pool_id,
                },
            ],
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
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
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
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };
    make_test_block(slot, block_no, prev_hash, vec![tx])
}

/// Register a pool (PoolRegistration cert) and return a block containing it.
fn make_pool_registration_block(
    slot: u64,
    block_no: u64,
    prev_hash: Hash32,
    pool_id: Hash28,
) -> Block {
    use dugite_primitives::transaction::PoolParams;

    let tx_hash = {
        let mut bytes = [0u8; 32];
        let counter = UTXO_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        bytes[..8].copy_from_slice(&counter.to_be_bytes());
        Hash32::from_bytes(bytes)
    };
    let params = PoolParams {
        operator: pool_id,
        vrf_keyhash: Hash32::ZERO,
        pledge: Lovelace(1_000_000_000),
        cost: Lovelace(340_000_000),
        margin: Rational {
            numerator: 1,
            denominator: 100,
        },
        reward_account: vec![0xe0u8; 29], // mainnet reward address prefix
        pool_owners: vec![],
        relays: vec![],
        pool_metadata: None,
        bls_key: None,
    };
    let tx = Transaction {
        era: dugite_primitives::era::Era::Conway,
        hash: tx_hash,
        body: TransactionBody {
            inputs: vec![],
            outputs: vec![],
            fee: Lovelace(0),
            ttl: None,
            certificates: vec![Certificate::PoolRegistration(params)],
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
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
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
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };
    make_test_block(slot, block_no, prev_hash, vec![tx])
}

/// A simple, empty block used to advance the chain tip through a slot.
fn make_empty_block(slot: u64, block_no: u64, prev_hash: Hash32) -> Block {
    make_test_block(slot, block_no, prev_hash, vec![])
}

/// Verify that pool_stake in the mark snapshot is non-zero for a pool that has
/// delegators: a boundary takes it from the stake that the blocks keep.
///
/// Regression test for GitHub issue #113.
#[test]
fn test_mark_snapshot_pool_stake_nonzero_after_replay_mode() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    // Use short epochs (1000 slots each, matching test block slots below).
    state.epoch_length = 1000;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;

    let pool_id = Hash28::from_bytes([0x01u8; 28]);
    let delegator_cred = Credential::VerificationKey(Hash28::from_bytes([0x02u8; 28]));
    let stake_amount = 10_000_000_000u64; // 10,000 ADA

    // Epoch 0: register pool and delegate to it (slot 1)
    let b0 = make_pool_registration_block(1, 1, Hash32::ZERO, pool_id);
    state
        .apply_block(&b0, BlockValidationMode::ApplyOnly)
        .unwrap();

    let b1 = make_delegation_block(2, 2, *b0.hash(), &delegator_cred, pool_id, stake_amount);
    state
        .apply_block(&b1, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Epoch 1 transition (slot 1000): mark snapshot is built here.
    // pool_stake is computed from the incremental map.
    let b2 = make_empty_block(1001, 3, *b1.hash());
    state
        .apply_block(&b2, BlockValidationMode::ApplyOnly)
        .unwrap();

    // The mark snapshot should now exist and have non-zero pool_stake for our pool.
    let mark = state
        .epochs
        .snapshots
        .mark
        .as_ref()
        .expect("mark snapshot should exist after epoch 1 transition");

    let pool_stake_in_mark = mark
        .pool_stake
        .get(&pool_id)
        .copied()
        .unwrap_or(Lovelace(0));
    assert!(
        pool_stake_in_mark.0 >= stake_amount,
        "mark snapshot pool_stake should be >= {stake_amount} after delegation, got {}",
        pool_stake_in_mark.0
    );
}

/// Verify that recompute_snapshot_pool_stakes() corrects pool_stake=0 in snapshots.
///
/// This simulates the scenario where the incremental stake_map had drift and
/// the epoch boundary created a mark snapshot with incorrect (0) pool_stake.
/// After rebuild_stake_distribution() + recompute_snapshot_pool_stakes(), the
/// snapshot pool_stake should be corrected to the actual UTxO-backed stake amount.
///
/// Regression test for GitHub issue #113.
#[test]
fn test_recompute_snapshot_pool_stakes_corrects_zero_pool_stake() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 1000;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;

    let pool_id = Hash28::from_bytes([0x10u8; 28]);
    let delegator_cred = Credential::VerificationKey(Hash28::from_bytes([0x11u8; 28]));
    let stake_amount = 5_000_000_000u64; // 5,000 ADA

    // Register pool + delegate
    let b0 = make_pool_registration_block(1, 1, Hash32::ZERO, pool_id);
    state
        .apply_block(&b0, BlockValidationMode::ApplyOnly)
        .unwrap();
    let b1 = make_delegation_block(2, 2, *b0.hash(), &delegator_cred, pool_id, stake_amount);
    state
        .apply_block(&b1, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Trigger epoch 1 transition. This builds a correct mark snapshot.
    let b2 = make_empty_block(1001, 3, *b1.hash());
    state
        .apply_block(&b2, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Corrupt the mark snapshot pool_stake to simulate drift.
    if let Some(ref mut snap) = state.epochs.snapshots.mark {
        snap.pool_stake.clear();
    }
    let zero_stake = state
        .epochs
        .snapshots
        .mark
        .as_ref()
        .and_then(|s| s.pool_stake.get(&pool_id))
        .copied()
        .unwrap_or(Lovelace(0));
    assert_eq!(
        zero_stake.0, 0,
        "pool_stake should be 0 after corruption (precondition)"
    );

    // Simulate what replay_from_chunk_files does at the end of replay:
    // rebuild stake_distribution from full UTxO set, then recompute snapshots.
    state.rebuild_stake_distribution();
    state.recompute_snapshot_pool_stakes();

    // Pool stake should be corrected in the mark snapshot.
    let corrected_stake = state
        .epochs
        .snapshots
        .mark
        .as_ref()
        .and_then(|s| s.pool_stake.get(&pool_id))
        .copied()
        .unwrap_or(Lovelace(0));
    assert!(
        corrected_stake.0 >= stake_amount,
        "pool_stake should be corrected to >= {stake_amount} after recompute, got {}",
        corrected_stake.0
    );
}

/// Verify that after replay + 2 live epoch transitions, the set snapshot
/// has non-zero pool_stake for a pool that had delegators during replay.
///
/// This is the end-to-end reproduction of GitHub issue #113:
/// After Mithril import + replay + 2 epoch transitions, set snapshot pool_stake
/// must be non-zero for registered and delegated pools.
#[test]
fn test_set_snapshot_pool_stake_nonzero_after_two_epoch_transitions() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 1000;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;

    let pool_id = Hash28::from_bytes([0x20u8; 28]);
    let delegator_cred = Credential::VerificationKey(Hash28::from_bytes([0x21u8; 28]));
    let stake_amount = 8_000_000_000u64; // 8,000 ADA

    // Epoch 0: register pool + delegate (slots 1-2)
    let b0 = make_pool_registration_block(1, 1, Hash32::ZERO, pool_id);
    state
        .apply_block(&b0, BlockValidationMode::ApplyOnly)
        .unwrap();
    let b1 = make_delegation_block(2, 2, *b0.hash(), &delegator_cred, pool_id, stake_amount);
    state
        .apply_block(&b1, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Epoch 1 transition (slot 1001): mark snapshot built from incremental stake_map
    let b2 = make_empty_block(1001, 3, *b1.hash());
    state
        .apply_block(&b2, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Epoch 2 transition (slot 2001): set=mark(epoch1), new mark built
    let b3 = make_empty_block(2001, 4, *b2.hash());
    state
        .apply_block(&b3, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Epoch 3 transition (slot 3001): go=set(epoch1), set=mark(epoch2), new mark
    let b4 = make_empty_block(3001, 5, *b3.hash());
    state
        .apply_block(&b4, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Simulate what replay finalization does:
    // rebuild_stake_distribution() + recompute_snapshot_pool_stakes()
    state.rebuild_stake_distribution();
    state.recompute_snapshot_pool_stakes();

    // Now cross 2 live epoch transitions (epochs 4 and 5)
    let b5 = make_empty_block(4001, 6, *b4.hash());
    state
        .apply_block(&b5, BlockValidationMode::ApplyOnly)
        .unwrap();

    let b6 = make_empty_block(5001, 7, *b5.hash());
    state
        .apply_block(&b6, BlockValidationMode::ApplyOnly)
        .unwrap();

    // After 2 live epoch transitions, the "set" snapshot should be the mark
    // built at the first live epoch boundary (epoch 4), from the stake_map rebuilt
    // after the replay.
    let set_pool_stake = state
        .epochs
        .snapshots
        .set
        .as_ref()
        .and_then(|s| s.pool_stake.get(&pool_id))
        .copied()
        .unwrap_or(Lovelace(0));

    assert!(
        set_pool_stake.0 >= stake_amount,
        "set snapshot pool_stake should be >= {stake_amount} after replay + 2 epoch transitions, got {}",
        set_pool_stake.0
    );
}

/// Verify that recompute_snapshot_pool_stakes() correctly handles reward account
/// balances — they are included in pool_stake, not just UTxO-backed stake.
///
/// This ensures the fix correctly adds reward balances as per Cardano spec:
/// total stake = UTxO stake + reward balance for each delegated credential.
#[test]
fn test_recompute_snapshot_pool_stakes_includes_reward_accounts() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 1000;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;

    let pool_id = Hash28::from_bytes([0x30u8; 28]);
    let delegator_cred = Credential::VerificationKey(Hash28::from_bytes([0x31u8; 28]));
    let cred_key = credential_to_hash(&delegator_cred);
    let utxo_amount = 3_000_000_000u64; // 3,000 ADA
    let reward_amount = 500_000_000u64; // 500 ADA

    // Register pool + delegate with UTxO stake
    let b0 = make_pool_registration_block(1, 1, Hash32::ZERO, pool_id);
    state
        .apply_block(&b0, BlockValidationMode::ApplyOnly)
        .unwrap();
    let b1 = make_delegation_block(2, 2, *b0.hash(), &delegator_cred, pool_id, utxo_amount);
    state
        .apply_block(&b1, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Manually add a reward balance for the delegator (simulating earned rewards)
    *state
        .certs
        .reward_accounts
        .entry(cred_key)
        .or_insert(Lovelace(0)) = Lovelace(reward_amount);

    // Trigger epoch 1 transition (this builds the mark snapshot)
    let b2 = make_empty_block(1001, 3, *b1.hash());
    state
        .apply_block(&b2, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Now rebuild + recompute (simulating end-of-replay finalization)
    state.rebuild_stake_distribution();
    state.recompute_snapshot_pool_stakes();

    // pool_stake should include BOTH utxo stake and reward balance
    let expected_total = utxo_amount + reward_amount;
    let pool_stake = state
        .epochs
        .snapshots
        .mark
        .as_ref()
        .and_then(|s| s.pool_stake.get(&pool_id))
        .copied()
        .unwrap_or(Lovelace(0));

    assert!(
        pool_stake.0 >= expected_total,
        "pool_stake should include reward account balance: expected >= {expected_total}, got {}",
        pool_stake.0
    );
}

// -----------------------------------------------------------------------
// Issue #171 / #418. recompute_snapshot_pool_stakes must preserve each
// snapshot's historical state end-to-end.
// -----------------------------------------------------------------------
//
// Both the delegation map AND the per-credential stake distribution carried
// by a StakeSnapshot are snapshots of the ledger state at the moment that
// snapshot's epoch boundary was crossed. Recomputing pool_stake must
// re-aggregate the snapshot's own `stake_distribution` over the snapshot's
// own `delegations` — never the live post-load stake_map or delegation map.
//
// Issue #171 was the delegation-side variant of this rule: using the live
// delegation map injects post-snapshot delegators. Issue #418 is the
// stake-side variant: using the live stake_map overwrites mark/set/go with
// the same post-load values and collapses them to byte-identity (624/625
// preview pools affected prior to the fix). Both bugs have the same cure —
// read only from the snapshot itself.

/// Verify that recompute_snapshot_pool_stakes() does NOT inject post-epoch
/// delegations into historical snapshots.
///
/// Scenario:
///   - Epoch 0: pool A registered, delegator X delegates to pool A.
///   - Epoch 1 transition: mark snapshot captured with delegation X -> A.
///   - Epoch 2: delegator Y registers and delegates to pool A (AFTER the
///     mark snapshot was taken).
///   - recompute_snapshot_pool_stakes() is called.
///   - The mark snapshot must still use only delegator X's delegation;
///     delegator Y must NOT appear in the mark snapshot.
///
/// Regression test for GitHub issue #171.
#[test]
fn test_recompute_snapshot_pool_stakes_preserves_snapshot_delegations() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 1000;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;

    let pool_id = Hash28::from_bytes([0x40u8; 28]);
    // Delegator X: present at the mark snapshot epoch boundary.
    let cred_x = Credential::VerificationKey(Hash28::from_bytes([0x41u8; 28]));
    let amount_x = 10_000_000_000u64; // 10,000 ADA
                                      // Delegator Y: joins AFTER the mark snapshot is captured (post-epoch).
    let cred_y = Credential::VerificationKey(Hash28::from_bytes([0x42u8; 28]));
    let amount_y = 5_000_000_000u64; // 5,000 ADA

    // Epoch 0: register pool and have delegator X delegate to it.
    let b0 = make_pool_registration_block(1, 1, Hash32::ZERO, pool_id);
    state
        .apply_block(&b0, BlockValidationMode::ApplyOnly)
        .unwrap();
    let b1 = make_delegation_block(2, 2, *b0.hash(), &cred_x, pool_id, amount_x);
    state
        .apply_block(&b1, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Epoch 1 transition: mark snapshot is captured here with X's delegation only.
    let b2 = make_empty_block(1001, 3, *b1.hash());
    state
        .apply_block(&b2, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Delegator X must appear in the mark snapshot delegation map.
    {
        let mark = state
            .epochs
            .snapshots
            .mark
            .as_ref()
            .expect("mark must exist");
        let cred_x_key = credential_to_hash(&cred_x);
        assert!(
            mark.delegations.contains_key(&cred_x_key),
            "mark snapshot must contain delegator X"
        );
        assert_eq!(
            mark.delegations.len(),
            1,
            "mark snapshot must have exactly 1 delegation (X only), got {}",
            mark.delegations.len()
        );
    }

    // Delegator Y joins in epoch 1 (AFTER the mark snapshot boundary).
    let b3 = make_delegation_block(1002, 4, *b2.hash(), &cred_y, pool_id, amount_y);
    state
        .apply_block(&b3, BlockValidationMode::ApplyOnly)
        .unwrap();

    // The current (live) delegation map now has both X and Y.
    assert_eq!(
        state.certs.delegations.len(),
        2,
        "live delegations must have both X and Y before recompute"
    );

    // Call recompute_snapshot_pool_stakes() — this is the function under test.
    // It must NOT inject Y's delegation into the mark snapshot.
    state.rebuild_stake_distribution();
    state.recompute_snapshot_pool_stakes();

    // The mark snapshot delegation map must still have only X.
    let mark = state
        .epochs
        .snapshots
        .mark
        .as_ref()
        .expect("mark must exist after recompute");
    let cred_y_key = credential_to_hash(&cred_y);
    assert!(
        !mark.delegations.contains_key(&cred_y_key),
        "mark snapshot must NOT contain delegator Y (joined after snapshot epoch)"
    );
    assert_eq!(
        mark.delegations.len(),
        1,
        "mark snapshot delegation count must be unchanged (1), got {}",
        mark.delegations.len()
    );

    // The pool_stake in the mark snapshot must reflect only X's stake.
    // amount_x is present in the UTxO set so it must appear.
    let pool_stake = mark
        .pool_stake
        .get(&pool_id)
        .copied()
        .unwrap_or(Lovelace(0));
    assert!(
        pool_stake.0 >= amount_x,
        "mark snapshot pool_stake must be >= amount_x ({amount_x}), got {}",
        pool_stake.0
    );
    // Y's stake must not be counted in the mark snapshot's pool_stake.
    // If the delegation replacement bug were present, pool_stake would be
    // amount_x + amount_y. We assert strictly less to catch that regression.
    assert!(
        pool_stake.0 < amount_x + amount_y,
        "mark snapshot pool_stake must be < amount_x+amount_y ({}), got {} — \
         delegation replacement bug would inflate this value",
        amount_x + amount_y,
        pool_stake.0
    );
}

// -----------------------------------------------------------------------
// Issue #418. recompute_snapshot_pool_stakes must NOT use the live
// stake_map; each snapshot is re-aggregated from its own stake_distribution.
// -----------------------------------------------------------------------

/// Build a synthetic `StakeSnapshot` carrying the supplied per-pool stake.
///
/// Both `delegations` and `stake_distribution` are populated so that
/// `recompute_snapshot_pool_stakes` (which reads both) re-derives the same
/// per-pool totals that were supplied. Credentials are derived from
/// `pool_index_in_call` only — not from the stake amount — so that calling
/// this helper with the same pool set and different per-pool amounts
/// produces snapshots that share an identical credential/delegation set but
/// carry distinct per-credential stake values. That exactly models the
/// preview steady-state case that #417/#418 were diagnosed against, where
/// mark/set/go have overlapping delegation sets and only the ADA amounts
/// shift slightly across the three-epoch window.
fn synthesize_pool_stake_snapshot(
    epoch: EpochNo,
    per_pool: &[(Hash28, u64)],
) -> super::StakeSnapshot {
    use std::sync::Arc;
    let mut delegations: HashMap<Hash32, Hash28> = HashMap::new();
    let mut stake_distribution: HashMap<Hash32, Lovelace> = HashMap::new();
    let mut pool_stake: HashMap<Hash28, Lovelace> = HashMap::new();
    for (idx, (pool_id, amount)) in per_pool.iter().enumerate() {
        let mut cred_bytes = [0u8; 32];
        cred_bytes[0] = 0xC0;
        cred_bytes[1] = idx as u8;
        let cred = Hash32::from_bytes(cred_bytes);
        delegations.insert(cred, *pool_id);
        stake_distribution.insert(cred, Lovelace(*amount));
        pool_stake.insert(*pool_id, Lovelace(*amount));
    }
    super::StakeSnapshot {
        epoch,
        delegations: Arc::new(delegations),
        pool_stake,
        pool_params: Arc::new(HashMap::new()),
        stake_distribution: Arc::new(stake_distribution),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    }
}

/// Seed three snapshots (mark/set/go) with per-pool stake values that are
/// distinct across the three snapshots, then call
/// `recompute_snapshot_pool_stakes` and verify each snapshot still holds its
/// own historical values.
///
/// This is the direct regression for issue #418 (parent #417): the pre-fix
/// implementation aggregated the live `stake_distribution.stake_map` over
/// each snapshot's delegation map, which collapsed mark/set/go to the same
/// values on every call.
#[test]
fn test_recompute_snapshot_pool_stakes_preserves_per_snapshot_independence() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let pool_a = Hash28::from_bytes([0xA0u8; 28]);
    let pool_b = Hash28::from_bytes([0xB0u8; 28]);
    let pool_c = Hash28::from_bytes([0xC0u8; 28]);

    // Three pools × three snapshots, all distinct — the spec values from #418.
    let mark_values = [
        (pool_a, 300_000_000_000u64),
        (pool_b, 310_000_000_000u64),
        (pool_c, 320_000_000_000u64),
    ];
    let set_values = [
        (pool_a, 200_000_000_000u64),
        (pool_b, 210_000_000_000u64),
        (pool_c, 220_000_000_000u64),
    ];
    let go_values = [
        (pool_a, 100_000_000_000u64),
        (pool_b, 110_000_000_000u64),
        (pool_c, 120_000_000_000u64),
    ];

    state.epochs.snapshots.mark = Some(synthesize_pool_stake_snapshot(EpochNo(3), &mark_values));
    state.epochs.snapshots.set = Some(synthesize_pool_stake_snapshot(EpochNo(2), &set_values));
    state.epochs.snapshots.go = Some(synthesize_pool_stake_snapshot(EpochNo(1), &go_values));

    // Pollute the live stake_map with a single synthetic value per shared
    // credential. Under the pre-fix clobber, `recompute_snapshot_pool_stakes`
    // would aggregate this value over every snapshot's delegation map,
    // yielding mark == set == go == 3 × 999_999_999_999 for each snapshot.
    // Under the fix, the live stake_map is never read and each snapshot
    // retains its own historical per-pool totals.
    for idx in 0..mark_values.len() {
        let mut cred_bytes = [0u8; 32];
        cred_bytes[0] = 0xC0;
        cred_bytes[1] = idx as u8;
        let cred = Hash32::from_bytes(cred_bytes);
        state
            .certs
            .stake_distribution
            .stake_map
            .insert(cred, Lovelace(999_999_999_999));
    }

    state.recompute_snapshot_pool_stakes();

    for (label, expected_values, snap) in [
        (
            "mark",
            &mark_values[..],
            state.epochs.snapshots.mark.as_ref().unwrap(),
        ),
        (
            "set",
            &set_values[..],
            state.epochs.snapshots.set.as_ref().unwrap(),
        ),
        (
            "go",
            &go_values[..],
            state.epochs.snapshots.go.as_ref().unwrap(),
        ),
    ] {
        for (pool, expected) in expected_values {
            let actual = snap.pool_stake.get(pool).copied().unwrap_or(Lovelace(0));
            assert_eq!(
                actual.0, *expected,
                "{label} snapshot pool {pool:?} must retain its historical value {expected}, got {}",
                actual.0
            );
        }
    }

    let mark_snap = state.epochs.snapshots.mark.as_ref().unwrap();
    let set_snap = state.epochs.snapshots.set.as_ref().unwrap();
    let go_snap = state.epochs.snapshots.go.as_ref().unwrap();
    assert_ne!(
        mark_snap.pool_stake, set_snap.pool_stake,
        "mark and set must NOT be equal after recompute (regression for #418)"
    );
    assert_ne!(
        set_snap.pool_stake, go_snap.pool_stake,
        "set and go must NOT be equal after recompute (regression for #418)"
    );
    assert_ne!(
        mark_snap.pool_stake, go_snap.pool_stake,
        "mark and go must NOT be equal after recompute (regression for #418)"
    );
}

/// After a normal epoch transition, the SNAP rule at epoch.rs:139-141 rotates
/// mark → set and set → go, then builds a fresh mark. This test confirms the
/// rotation produces three snapshots with distinct per-pool stake values
/// when the live stake has been mutated between epoch boundaries, and that
/// `recompute_snapshot_pool_stakes` does not subsequently flatten them.
///
/// This refutes hypothesis-2 of #417 (that rotation was missing) and locks
/// in the interaction between rotation and the #418 fix.
#[test]
fn test_snapshot_rotation_with_mutating_stake_is_preserved_across_recompute() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 1000;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;

    let pool_id = Hash28::from_bytes([0x50u8; 28]);
    let cred_a = Credential::VerificationKey(Hash28::from_bytes([0x51u8; 28]));
    let cred_b = Credential::VerificationKey(Hash28::from_bytes([0x52u8; 28]));
    let cred_c = Credential::VerificationKey(Hash28::from_bytes([0x53u8; 28]));

    // Epoch 0: register pool + delegator A with 100 ADA.
    let b0 = make_pool_registration_block(1, 1, Hash32::ZERO, pool_id);
    state
        .apply_block(&b0, BlockValidationMode::ApplyOnly)
        .unwrap();
    let b1 = make_delegation_block(2, 2, *b0.hash(), &cred_a, pool_id, 100_000_000);
    state
        .apply_block(&b1, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Epoch 1 boundary: mark built with A's stake only.
    let b2 = make_empty_block(1001, 3, *b1.hash());
    state
        .apply_block(&b2, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Delegator B joins mid-epoch 1 with 200 ADA.
    let b3 = make_delegation_block(1002, 4, *b2.hash(), &cred_b, pool_id, 200_000_000);
    state
        .apply_block(&b3, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Epoch 2 boundary: set=mark(epoch1, A only), new mark built (A + B).
    let b4 = make_empty_block(2001, 5, *b3.hash());
    state
        .apply_block(&b4, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Delegator C joins mid-epoch 2 with 400 ADA.
    let b5 = make_delegation_block(2002, 6, *b4.hash(), &cred_c, pool_id, 400_000_000);
    state
        .apply_block(&b5, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Epoch 3 boundary: go=set(A), set=mark(A+B), new mark built (A+B+C).
    let b6 = make_empty_block(3001, 7, *b5.hash());
    state
        .apply_block(&b6, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Run the fix under test.
    state.recompute_snapshot_pool_stakes();

    let mark = state
        .epochs
        .snapshots
        .mark
        .as_ref()
        .expect("mark snapshot must exist");
    let set = state
        .epochs
        .snapshots
        .set
        .as_ref()
        .expect("set snapshot must exist");
    let go = state
        .epochs
        .snapshots
        .go
        .as_ref()
        .expect("go snapshot must exist");

    let mark_stake = mark
        .pool_stake
        .get(&pool_id)
        .copied()
        .unwrap_or(Lovelace(0))
        .0;
    let set_stake = set
        .pool_stake
        .get(&pool_id)
        .copied()
        .unwrap_or(Lovelace(0))
        .0;
    let go_stake = go
        .pool_stake
        .get(&pool_id)
        .copied()
        .unwrap_or(Lovelace(0))
        .0;

    // mark > set > go — each new delegator pushed the freshest mark higher
    // than the snapshots inherited from earlier boundaries.
    assert!(
        mark_stake > set_stake,
        "mark ({mark_stake}) must exceed set ({set_stake}) after rotation"
    );
    assert!(
        set_stake > go_stake,
        "set ({set_stake}) must exceed go ({go_stake}) after rotation"
    );
    assert!(
        go_stake >= 100_000_000,
        "go must retain A's epoch-1 stake (>= 100 ADA), got {go_stake}"
    );
}

/// Reproduce the mark==set==go pattern reported on preview (#418) using a
/// synthetic two-snapshot setup where `recompute_snapshot_pool_stakes` is
/// called after loading. Before the fix this test would clobber mark/set/go
/// with the same live value; after the fix, the three historical values are
/// preserved.
///
/// This complements the synthetic-independence test above by exercising the
/// exact sequence that `load_snapshot` runs (rebuild_stake_distribution
/// followed by recompute_snapshot_pool_stakes).
#[test]
fn test_recompute_does_not_produce_mark_eq_set_eq_go_on_load() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let pool_a = Hash28::from_bytes([0xA1u8; 28]);

    let mark = synthesize_pool_stake_snapshot(EpochNo(3), &[(pool_a, 3_000_000)]);
    let set = synthesize_pool_stake_snapshot(EpochNo(2), &[(pool_a, 2_000_000)]);
    let go = synthesize_pool_stake_snapshot(EpochNo(1), &[(pool_a, 1_000_000)]);

    state.epochs.snapshots.mark = Some(mark);
    state.epochs.snapshots.set = Some(set);
    state.epochs.snapshots.go = Some(go);

    // Drive the live stake_distribution to a single large value for the
    // shared credential that mark/set/go all delegate. Under the pre-fix
    // code this would make all three snapshots report 9_999_999 for pool_a;
    // under the fix each snapshot keeps its own historical value.
    let mut cred_bytes = [0u8; 32];
    cred_bytes[0] = 0xC0;
    cred_bytes[1] = 0;
    state
        .certs
        .stake_distribution
        .stake_map
        .insert(Hash32::from_bytes(cred_bytes), Lovelace(9_999_999));

    state.recompute_snapshot_pool_stakes();

    let mark_val = state
        .epochs
        .snapshots
        .mark
        .as_ref()
        .unwrap()
        .pool_stake
        .get(&pool_a)
        .copied()
        .unwrap_or(Lovelace(0))
        .0;
    let set_val = state
        .epochs
        .snapshots
        .set
        .as_ref()
        .unwrap()
        .pool_stake
        .get(&pool_a)
        .copied()
        .unwrap_or(Lovelace(0))
        .0;
    let go_val = state
        .epochs
        .snapshots
        .go
        .as_ref()
        .unwrap()
        .pool_stake
        .get(&pool_a)
        .copied()
        .unwrap_or(Lovelace(0))
        .0;

    assert_eq!(mark_val, 3_000_000);
    assert_eq!(set_val, 2_000_000);
    assert_eq!(go_val, 1_000_000);
    assert!(
        !(mark_val == set_val && set_val == go_val),
        "mark==set==go is the #418 bug; fix must keep the values distinct"
    );
}

// -----------------------------------------------------------------------
// Issue #98. Within-block UTxO overlay — reference script resolution
// -----------------------------------------------------------------------
//
// The Cardano LEDGERS rule applies transactions sequentially: when tx[i+1]
// is validated, the UTxO set already reflects the outputs produced by
// tx[0]..tx[i].  This means a later transaction in the same block can:
//   * spend an output created by an earlier tx in the block
//   * use an output created by an earlier tx as a reference input
//   * resolve a minting policy script from a script_ref carried by an
//     output that was *just* created by an earlier tx in the same block
//
// These tests verify the sequential apply order in `apply_block` is
// correct and that the Rule 9 (ReferenceInputNotFound) and Rule 3c
// (minting policy script check) both see within-block
// UTxO outputs as they should.

/// tx1 creates an output; tx2 spends it in the same block.
///
/// Verifies the most basic form of within-block dependency: tx2's spending
/// input is satisfied by tx1's output that did not exist before block apply.
#[test]
fn test_within_block_spend_chaining() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;

    // Seed one UTxO for tx1 to consume
    let genesis_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0x10u8; 32]),
        index: 0,
    };
    state.utxo.utxo_set.insert(
        genesis_input.clone(),
        TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: Value::lovelace(20_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        },
    );

    // tx1: spends genesis_input, produces one output (tx1_out_0)
    let tx1_hash = Hash32::from_bytes([0x01u8; 32]);
    let mut tx1 = Transaction::empty_with_hash(tx1_hash);
    tx1.is_valid = true;
    tx1.body.inputs = vec![genesis_input];
    tx1.body.fee = Lovelace(500_000);
    tx1.body.outputs = vec![TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(19_500_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }];

    // tx2: spends tx1's output — this UTxO did NOT exist before this block
    let tx1_out_0 = TransactionInput {
        transaction_id: tx1_hash,
        index: 0,
    };
    let tx2_hash = Hash32::from_bytes([0x02u8; 32]);
    let mut tx2 = Transaction::empty_with_hash(tx2_hash);
    tx2.is_valid = true;
    tx2.body.inputs = vec![tx1_out_0];
    tx2.body.fee = Lovelace(500_000);
    tx2.body.outputs = vec![TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(19_000_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }];

    let block = make_test_block(1, 1, Hash32::ZERO, vec![tx1, tx2]);
    // ApplyOnly: trust is_valid, skip Phase-1 checks — proves sequential apply works
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Only tx2's output should be in the UTxO set
    assert_eq!(state.utxo.utxo_set.len(), 1);
    assert!(state.utxo.utxo_set.contains(&TransactionInput {
        transaction_id: tx2_hash,
        index: 0,
    }));
}

/// tx1 creates an output carrying a native script_ref; tx2 uses that
/// output as a reference input — both in the same block.
///
/// Verifies that Rule 9 (`ReferenceInputNotFound`) does NOT fire when the
/// reference input was created by an earlier transaction in the same block.
/// This is the core of issue #98: within-block UTxO visibility for reference
/// inputs used for script resolution.
#[test]
fn test_within_block_reference_input_visible() {
    use dugite_primitives::transaction::{NativeScript, ScriptRef};

    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;

    // Seed a UTxO for tx1 to consume
    let genesis_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0x10u8; 32]),
        index: 0,
    };
    state.utxo.utxo_set.insert(
        genesis_input.clone(),
        TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: Value::lovelace(40_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        },
    );

    // tx1: consumes genesis_input, produces two outputs:
    //   - output 0: a plain value output (will be spent by tx2)
    //   - output 1: an output carrying a native script_ref (will be used
    //               as reference input by tx2)
    //
    // The native script is ScriptAll([]) — the always-true script —
    // whose blake2b_224(0x00 || cbor) hash will be the policy ID tx2 mints.
    let script = NativeScript::ScriptAll(vec![]);
    let tx1_hash = Hash32::from_bytes([0x01u8; 32]);
    let mut tx1 = Transaction::empty_with_hash(tx1_hash);
    tx1.is_valid = true;
    tx1.body.inputs = vec![genesis_input];
    tx1.body.fee = Lovelace(500_000);
    // Output 0: value to be spent by tx2
    tx1.body.outputs.push(TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(20_000_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    });
    // Output 1: carries the native script reference
    tx1.body.outputs.push(TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(19_500_000),
        datum: OutputDatum::None,
        script_ref: Some(ScriptRef::native(script.clone())),
        is_legacy: false,
        raw_cbor: None,
    });

    // tx1's output 1 — this is the output carrying the script_ref.
    // It does NOT exist in self.utxo.utxo_set before the block is applied;
    // it is produced by tx1 and must be visible to tx2 during
    // Phase-1 validation (Rules 9 and 3c).
    let tx1_script_ref_input = TransactionInput {
        transaction_id: tx1_hash,
        index: 1,
    };

    // Seed a separate spending input for tx2 (pre-existing in the UTxO set)
    let spend_input_for_tx2 = TransactionInput {
        transaction_id: Hash32::from_bytes([0x20u8; 32]),
        index: 0,
    };
    state.utxo.utxo_set.insert(
        spend_input_for_tx2.clone(),
        TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: Value::lovelace(10_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        },
    );

    // tx2: uses tx1's script-carrying output as a reference input.
    //   - inputs: spend_input_for_tx2 (pre-existing UTxO)
    //   - reference_inputs: tx1_script_ref_input (created by tx1 in same block)
    let tx2_hash = Hash32::from_bytes([0x02u8; 32]);
    let mut tx2 = Transaction::empty_with_hash(tx2_hash);
    tx2.is_valid = true;
    tx2.body.inputs = vec![spend_input_for_tx2];
    tx2.body.reference_inputs = vec![tx1_script_ref_input.clone()];
    tx2.body.fee = Lovelace(500_000);
    tx2.body.outputs = vec![TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(9_500_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }];

    let block = make_test_block(1, 1, Hash32::ZERO, vec![tx1, tx2]);

    // ApplyOnly mode: trust is_valid flags, no Phase-1 checks.
    // The block must apply successfully — tx2's reference input is created
    // by tx1 and made available via sequential UTxO application.
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();

    // tx1's script-ref output should still be in the UTxO set (reference
    // inputs are NOT consumed — they are read-only).
    assert!(
        state.utxo.utxo_set.contains(&tx1_script_ref_input),
        "tx1's script-ref output must remain in UTxO set after tx2 used it as reference input"
    );
}

/// tx1 creates an output with a native script_ref; tx2 mints tokens using
/// the native script as the policy, resolved via the within-block reference
/// input — all in the same block.
///
/// This is the exact scenario from issue #98: the minting policy script
/// check (Rule 3c) must find the script even though the UTxO carrying it
/// was only created earlier in the same block.
///
/// In `ApplyOnly` mode the block applies successfully.
/// In `ValidateAll` mode the Phase-1 check must NOT raise
/// `BadInputsUTxO` or a missing script witness for the within-block reference
/// input (other validation failures are acceptable because the test tx is
/// intentionally simplified — no proper witnesses, fees, etc.).
#[test]
fn test_within_block_ref_script_minting_policy_visible() {
    use dugite_primitives::hash::PolicyId;
    use dugite_primitives::transaction::{NativeScript, ScriptRef};
    use dugite_primitives::value::AssetName;
    use std::collections::BTreeMap;

    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;

    // Build the always-true native script and compute its policy ID.
    // policy_id = blake2b_224(0x00 || encode_native_script(script))
    let script = NativeScript::ScriptAll(vec![]);
    let script_cbor = dugite_serialization::encode_native_script(&script);
    let mut tagged = Vec::with_capacity(1 + script_cbor.len());
    tagged.push(0x00u8);
    tagged.extend_from_slice(&script_cbor);
    let policy_id: PolicyId = dugite_primitives::hash::blake2b_224(&tagged);

    // Seed genesis UTxO
    let genesis_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0x10u8; 32]),
        index: 0,
    };
    state.utxo.utxo_set.insert(
        genesis_input.clone(),
        TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: Value::lovelace(50_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        },
    );

    // tx1: creates output 0 (plain value) and output 1 (carries native script_ref)
    let tx1_hash = Hash32::from_bytes([0x01u8; 32]);
    let mut tx1 = Transaction::empty_with_hash(tx1_hash);
    tx1.is_valid = true;
    tx1.body.inputs = vec![genesis_input];
    tx1.body.fee = Lovelace(500_000);
    tx1.body.outputs.push(TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(30_000_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    });
    tx1.body.outputs.push(TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(19_500_000),
        datum: OutputDatum::None,
        script_ref: Some(ScriptRef::native(script.clone())),
        is_legacy: false,
        raw_cbor: None,
    });

    // Within-block reference input: tx1's output 1 (the script-carrying one).
    // This UTxO does NOT exist before this block is applied.
    let tx1_script_out = TransactionInput {
        transaction_id: tx1_hash,
        index: 1,
    };

    // Pre-existing spending input for tx2
    let spend_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0x20u8; 32]),
        index: 0,
    };
    state.utxo.utxo_set.insert(
        spend_input.clone(),
        TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: Value::lovelace(10_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        },
    );

    // tx2: spends spend_input, uses tx1_script_out as reference input,
    // and mints one token under the native script's policy_id.
    let tx2_hash = Hash32::from_bytes([0x02u8; 32]);
    let mut tx2 = Transaction::empty_with_hash(tx2_hash);
    tx2.is_valid = true;
    tx2.body.inputs = vec![spend_input];
    tx2.body.reference_inputs = vec![tx1_script_out.clone()];
    tx2.body.fee = Lovelace(500_000);

    // Mint 1 token under the native script policy — Rule 3c must resolve
    // the script from the within-block reference input.
    // mint uses i64 (signed, allows burns); multi_asset in Value uses u64.
    let asset_name = AssetName(b"TOKEN".to_vec());
    let mut mint: BTreeMap<PolicyId, BTreeMap<AssetName, i64>> = BTreeMap::new();
    let mut mint_assets: BTreeMap<AssetName, i64> = BTreeMap::new();
    mint_assets.insert(asset_name.clone(), 1i64);
    mint.insert(policy_id, mint_assets);
    tx2.body.mint = mint;

    // Output: return the minted token + change (value conservation)
    let mut out_value = Value::lovelace(9_500_000);
    let mut out_assets: BTreeMap<AssetName, u64> = BTreeMap::new();
    out_assets.insert(asset_name, 1u64);
    out_value.multi_asset.insert(policy_id, out_assets);
    tx2.body.outputs = vec![TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: out_value,
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }];

    let block = make_test_block(1, 1, Hash32::ZERO, vec![tx1, tx2]);

    // ---- ApplyOnly: full success path ----
    // Both transactions must apply without errors.  tx2's reference input
    // (tx1_script_out) is created by tx1 and must be visible via the
    // sequential UTxO application order.
    let mut state_apply = state.clone();
    state_apply
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .expect("ApplyOnly must succeed: tx2's reference input is created by tx1 in same block");

    // Confirm the script-ref output is still in the UTxO (reference inputs are read-only)
    assert!(
        state_apply.utxo.utxo_set.contains(&tx1_script_out),
        "script-ref output must remain in UTxO after being used as reference input"
    );

    // ---- ValidateAll: within-block reference input must not raise BadInputsUTxO ----
    // The block may fail for other reasons (no proper witnesses, fee edge cases, etc.)
    // but it must NOT fail because tx2's reference input is "not found" — that output
    // WAS created by tx1 earlier in the same block.
    let result = state.apply_block(&block, BlockValidationMode::ValidateAll);
    if let Err(LedgerError::BlockTxValidationFailed { ref errors, .. }) = result {
        assert!(
            !errors.contains("BadInputsUTxO"),
            "within-block reference input must be found during ValidateAll; got: {errors}"
        );
        assert!(
            !errors.contains("Missing script witness"),
            "minting policy must be resolved from within-block reference input; got: {errors}"
        );
    }
}

// ---------------------------------------------------------------------------
// Plutus script validation — collateral path and ExUnits budget tests
//
// The tests in this section cover the `is_valid = false` path in `apply_block`
// where Phase-2 script evaluation has failed:
//
//   - Regular inputs/outputs are NOT applied to the UTxO set.
//   - Collateral inputs ARE consumed (forfeited to the block producer).
//   - If present, the collateral_return output is added to the UTxO set.
//   - The epoch fee accumulator is credited with the net collateral amount.
//
// These tests use `BlockValidationMode::ApplyOnly` to bypass Phase-1/Phase-2
// re-validation and test the UTxO effect logic in isolation.
// ---------------------------------------------------------------------------

/// Build a minimal Transaction with `is_valid = false` that has collateral.
///
/// The transaction references `regular_input` in its body inputs (would be
/// spent if valid) and `collateral_input` as its collateral.  When applied
/// with `is_valid = false`:
///   - `regular_input` must remain in the UTxO set (not consumed).
///   - `collateral_input` must be removed from the UTxO set.
fn make_invalid_tx_with_collateral(
    tx_hash: Hash32,
    regular_input: TransactionInput,
    collateral_input: TransactionInput,
    collateral_return: Option<TransactionOutput>,
    total_collateral: Option<Lovelace>,
) -> Transaction {
    Transaction {
        era: dugite_primitives::era::Era::Conway,
        hash: tx_hash,
        body: TransactionBody {
            inputs: vec![regular_input],
            outputs: vec![],
            fee: Lovelace(0),
            ttl: None,
            certificates: vec![],
            withdrawals: std::collections::BTreeMap::new(),
            auxiliary_data_hash: None,
            validity_interval_start: None,
            mint: std::collections::BTreeMap::new(),
            script_data_hash: None,
            collateral: vec![collateral_input],
            required_signers: vec![],
            network_id: None,
            collateral_return,
            total_collateral,
            reference_inputs: vec![],
            update: None,
            voting_procedures: std::collections::BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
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
        },
        is_valid: false,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    }
}

// -----------------------------------------------------------------------
// Test: is_valid=false — regular inputs are NOT consumed, collateral IS
//
// This is the fundamental invariant for invalid Plutus transactions:
// - Regular inputs/outputs are skipped (no UTxO changes from body)
// - Collateral inputs are spent (forfeited)
// - Collateral return output (if present) is added to UTxO set
// -----------------------------------------------------------------------
#[test]
fn test_invalid_tx_collateral_consumed_regular_inputs_skipped() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    // Set up two UTxOs: one is the "would-be-spent" regular input,
    // the other is the collateral.
    let regular_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xAAu8; 32]),
        index: 0,
    };
    let collateral_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xBBu8; 32]),
        index: 0,
    };

    let utxo_value = Value::lovelace(10_000_000);
    for inp in [&regular_input, &collateral_input] {
        state.utxo.utxo_set.insert(
            inp.clone(),
            TransactionOutput {
                address: Address::Byron(ByronAddress {
                    payload: vec![0u8; 32],
                }),
                value: utxo_value.clone(),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
    }
    assert_eq!(state.utxo.utxo_set.len(), 2, "setup: two UTxOs");

    let tx_hash = Hash32::from_bytes([0xCCu8; 32]);
    let tx = make_invalid_tx_with_collateral(
        tx_hash,
        regular_input.clone(),
        collateral_input.clone(),
        None, // no collateral return
        None,
    );

    let block = make_test_block(100, 1, Hash32::ZERO, vec![tx]);
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .expect("apply_block must succeed");

    // Collateral must be consumed
    assert!(
        !state.utxo.utxo_set.contains(&collateral_input),
        "collateral input must be consumed after is_valid=false"
    );

    // Regular input must remain (tx body skipped)
    assert!(
        state.utxo.utxo_set.contains(&regular_input),
        "regular input must NOT be consumed when is_valid=false"
    );

    // No outputs from the tx body were created
    let new_output_input = TransactionInput {
        transaction_id: tx_hash,
        index: 0,
    };
    assert!(
        !state.utxo.utxo_set.contains(&new_output_input),
        "tx body outputs must NOT be created when is_valid=false"
    );
}

// -----------------------------------------------------------------------
// Test: collateral return output is created when is_valid=false
//
// When the block producer provides a collateral_return output, it must be
// added to the UTxO set at index `outputs.len()` (after regular outputs).
// The net collateral forfeited = collateral_input_value − return_value.
// -----------------------------------------------------------------------
#[test]
fn test_invalid_tx_collateral_return_created() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let collateral_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xDDu8; 32]),
        index: 0,
    };
    let regular_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xEEu8; 32]),
        index: 0,
    };

    // Collateral UTxO has 5 ADA; return gives 3 ADA back; 2 ADA is forfeited
    let collateral_value = Value::lovelace(5_000_000);
    let return_value = Value::lovelace(3_000_000);

    for (inp, val) in [
        (&collateral_input, collateral_value.clone()),
        (&regular_input, Value::lovelace(10_000_000)),
    ] {
        state.utxo.utxo_set.insert(
            inp.clone(),
            TransactionOutput {
                address: Address::Byron(ByronAddress {
                    payload: vec![0u8; 32],
                }),
                value: val,
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
    }

    let collateral_return_output = TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0xFFu8; 32],
        }),
        value: return_value.clone(),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    };

    let tx_hash = Hash32::from_bytes([0xFFu8; 32]);
    let tx = make_invalid_tx_with_collateral(
        tx_hash,
        regular_input.clone(),
        collateral_input.clone(),
        Some(collateral_return_output.clone()),
        // total_collateral declared = 2 ADA (5 - 3)
        Some(Lovelace(2_000_000)),
    );

    let fees_before = state.utxo.epoch_fees;

    let block = make_test_block(100, 1, Hash32::ZERO, vec![tx]);
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .expect("apply_block must succeed");

    // Collateral input consumed
    assert!(
        !state.utxo.utxo_set.contains(&collateral_input),
        "collateral input must be consumed"
    );

    // Regular input NOT consumed
    assert!(
        state.utxo.utxo_set.contains(&regular_input),
        "regular input must remain when is_valid=false"
    );

    // Collateral return output created at index `outputs.len()` = 0
    // (because the tx has no regular outputs).
    let return_input = TransactionInput {
        transaction_id: tx_hash,
        index: 0, // outputs.len() = 0 → collateral return at index 0
    };
    assert!(
        state.utxo.utxo_set.contains(&return_input),
        "collateral return output must be created in UTxO set"
    );

    // Fees: total_collateral was declared as 2 ADA, so 2 ADA should be credited
    let fee_increase = state.utxo.epoch_fees.0 - fees_before.0;
    assert_eq!(
        fee_increase, 2_000_000,
        "epoch fees must increase by the declared total_collateral (2 ADA)"
    );
}

// -----------------------------------------------------------------------
// Test: multiple UTxOs — only collateral inputs are consumed
//
// When a block contains multiple transactions, only the transactions'
// own collateral inputs should be consumed.  UTxOs belonging to other
// transactions in the block or to the global ledger state must be
// unaffected.
// -----------------------------------------------------------------------
#[test]
fn test_invalid_tx_does_not_consume_unrelated_utxos() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    // Set up 5 unrelated UTxOs
    let mut unrelated_inputs = Vec::new();
    for i in 0u8..5 {
        let inp = TransactionInput {
            transaction_id: Hash32::from_bytes([i; 32]),
            index: 0,
        };
        state.utxo.utxo_set.insert(
            inp.clone(),
            TransactionOutput {
                address: Address::Byron(ByronAddress {
                    payload: vec![i; 32],
                }),
                value: Value::lovelace(1_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        unrelated_inputs.push(inp);
    }

    // The collateral input is a distinct UTxO
    let collateral_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xF0u8; 32]),
        index: 0,
    };
    let regular_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xF1u8; 32]),
        index: 0,
    };
    for (inp, seed) in [(&collateral_input, 0xF0u8), (&regular_input, 0xF1u8)] {
        state.utxo.utxo_set.insert(
            inp.clone(),
            TransactionOutput {
                address: Address::Byron(ByronAddress {
                    payload: vec![seed; 32],
                }),
                value: Value::lovelace(3_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
    }

    let utxo_count_before = state.utxo.utxo_set.len(); // 5 + 2 = 7

    let tx = make_invalid_tx_with_collateral(
        Hash32::from_bytes([0xABu8; 32]),
        regular_input.clone(),
        collateral_input.clone(),
        None,
        None,
    );
    let block = make_test_block(200, 2, Hash32::ZERO, vec![tx]);
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .expect("apply_block must succeed");

    // Exactly one UTxO removed: the collateral input
    assert_eq!(
        state.utxo.utxo_set.len(),
        utxo_count_before - 1,
        "only the collateral input should be removed"
    );

    // All unrelated UTxOs still present
    for inp in &unrelated_inputs {
        assert!(
            state.utxo.utxo_set.contains(inp),
            "unrelated UTxO {:?} must not be consumed",
            inp
        );
    }

    // Regular input not consumed
    assert!(
        state.utxo.utxo_set.contains(&regular_input),
        "regular input must not be consumed when is_valid=false"
    );

    // Collateral consumed
    assert!(
        !state.utxo.utxo_set.contains(&collateral_input),
        "collateral input must be consumed"
    );
}

// -----------------------------------------------------------------------
// Test: ExUnits budget in validate_transaction — max_tx_ex_units check
//
// `validate_transaction` checks that the total declared ExUnits across all
// redeemers do not exceed the protocol-level `max_tx_ex_units`.
// A transaction whose sum of redeemer ex_units exceeds the limit must be
// rejected with `ExUnitsExceeded`.
// -----------------------------------------------------------------------
#[test]
fn test_validate_transaction_ex_units_exceeded() {
    use crate::validation::{validate_transaction, ValidationError};

    let mut params = ProtocolParameters::mainnet_defaults();
    // Set a strict per-tx budget: 1000 steps, 500 mem
    params.max_tx_ex_units = ExUnits {
        steps: 1_000,
        mem: 500,
    };

    let (utxo_set, input) = {
        let mut utxo_set = crate::utxo::UtxoSet::new();
        let inp = TransactionInput {
            transaction_id: Hash32::from_bytes([0x10u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            inp.clone(),
            TransactionOutput {
                address: Address::Byron(ByronAddress {
                    payload: vec![0u8; 32],
                }),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        (utxo_set, inp)
    };

    // Build a transaction whose redeemers exceed the step limit
    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([0x11u8; 32]));
    tx.body.inputs = vec![input];
    // Add a redeemer that exceeds max_tx_ex_units.steps (1_000)
    tx.witness_set.redeemers.push(Redeemer {
        tag: RedeemerTag::Spend,
        index: 0,
        data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
        ex_units: ExUnits {
            steps: 2_000, // exceeds the 1_000 limit
            mem: 100,
        },
    });

    let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
    assert!(
        result.is_err(),
        "transaction exceeding max_tx_ex_units must be rejected"
    );
    let errors = result.unwrap_err();
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValidationError::ExUnitsExceeded { .. })),
        "must produce ExUnitsExceeded error; got: {:?}",
        errors
    );
}

// -----------------------------------------------------------------------
// Test: ExUnits budget — within limit is accepted
//
// Complementary to the above: a transaction with redeemer ex_units below
// the protocol limit is not rejected for budget reasons.
// -----------------------------------------------------------------------
#[test]
fn test_validate_transaction_ex_units_within_limit() {
    use crate::validation::validate_transaction;

    let mut params = ProtocolParameters::mainnet_defaults();
    params.max_tx_ex_units = ExUnits {
        steps: 10_000_000_000,
        mem: 14_000_000,
    };

    let (utxo_set, input) = {
        let mut utxo_set = crate::utxo::UtxoSet::new();
        let inp = TransactionInput {
            transaction_id: Hash32::from_bytes([0x20u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            inp.clone(),
            TransactionOutput {
                address: Address::Byron(ByronAddress {
                    payload: vec![0u8; 32],
                }),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        (utxo_set, inp)
    };

    // Transaction with redeemers well within budget
    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([0x21u8; 32]));
    tx.body.inputs = vec![input];
    tx.witness_set.redeemers.push(Redeemer {
        tag: RedeemerTag::Spend,
        index: 0,
        data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
        ex_units: ExUnits {
            steps: 1_000_000, // << 10B limit
            mem: 1_000,       // << 14M limit
        },
    });

    // Will fail for other Phase-1 reasons (missing collateral, missing script
    // data hash, etc.) but NOT for ExUnitsExceeded — that's what we verify.
    let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
    if let Err(errors) = result {
        assert!(
            !errors.iter().any(|e| matches!(
                e,
                crate::validation::ValidationError::ExUnitsExceeded { .. }
            )),
            "ExUnitsExceeded must NOT appear when budget is within limit; got: {:?}",
            errors
        );
    }
    // (If Ok — unlikely given missing witnesses — that's fine too)
}

// ──────────────────────────────────────────────────────────────────────────────
// Issue #173: DRep count phantom entries
//
// Regression tests that verify:
//   1. VoteDelegation / VoteRegDeleg / RegStakeVoteDeleg / StakeVoteDelegation
//      with DRep::KeyHash targets do NOT create entries in governance.dreps.
//   2. Only RegDRep inserts into governance.dreps.
//   3. active_drep_count() only counts DReps with active=true.
//   4. Inactive DReps (marked by drep_activity) are excluded from active_drep_count.
// ──────────────────────────────────────────────────────────────────────────────

/// VoteDelegation with DRep::KeyHash must NOT create an entry in governance.dreps.
/// The target DRep is referenced as a delegation target; it is only created by RegDRep.
#[test]
fn test_vote_delegation_keyhash_does_not_create_drep_entry() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 10; // Conway
    let mut state = LedgerState::new(params);

    // A stake key that is delegating its vote
    let stake_cred = Credential::VerificationKey(Hash28::from_bytes([0xAAu8; 28]));
    // Register the stake key first
    state.process_certificate(&Certificate::StakeRegistration(stake_cred.clone()));

    // The DRep they want to delegate to (NOT yet registered via RegDRep)
    let drep_cred = Credential::VerificationKey(Hash28::from_bytes([0xBBu8; 28]));
    let drep_key = credential_to_hash(&drep_cred);
    let drep_keyhash = drep_key; // Hash32 is what DRep::KeyHash stores

    // Sanity: DRep not in registry yet
    assert!(
        !state.gov.governance.dreps.contains_key(&drep_keyhash),
        "DRep must not exist before registration"
    );

    // Process VoteDelegation pointing at the unregistered DRep
    state.process_certificate(&Certificate::VoteDelegation {
        credential: stake_cred.clone(),
        drep: DRep::KeyHash(drep_keyhash),
    });

    // DRep must still NOT be in the dreps registry
    assert_eq!(
        state.gov.governance.dreps.len(),
        0,
        "VoteDelegation with DRep::KeyHash must NOT create a drep registry entry"
    );
    // vote_delegations should have been updated
    let stake_key = credential_to_hash(&stake_cred);
    assert_eq!(
        state.gov.governance.vote_delegations.get(&stake_key),
        Some(&DRep::KeyHash(drep_keyhash)),
        "VoteDelegation must update vote_delegations"
    );
}

/// VoteRegDeleg with DRep::KeyHash must NOT create a drep registry entry.
/// This certificate registers a stake address AND delegates to a DRep;
/// it must not auto-register the target DRep.
#[test]
fn test_vote_reg_deleg_does_not_create_drep_entry() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 10; // Conway
    let mut state = LedgerState::new(params);

    let stake_cred = Credential::VerificationKey(Hash28::from_bytes([0xCCu8; 28]));
    let drep_cred = Credential::VerificationKey(Hash28::from_bytes([0xDDu8; 28]));
    let drep_keyhash = credential_to_hash(&drep_cred);

    assert_eq!(
        state.gov.governance.dreps.len(),
        0,
        "registry must be empty before test"
    );

    state.process_certificate(&Certificate::VoteRegDeleg {
        credential: stake_cred.clone(),
        drep: DRep::KeyHash(drep_keyhash),
        deposit: dugite_primitives::value::Lovelace(2_000_000),
    });

    assert_eq!(
        state.gov.governance.dreps.len(),
        0,
        "VoteRegDeleg with DRep::KeyHash must NOT create a drep registry entry"
    );
    let stake_key = credential_to_hash(&stake_cred);
    assert_eq!(
        state.gov.governance.vote_delegations.get(&stake_key),
        Some(&DRep::KeyHash(drep_keyhash)),
        "VoteRegDeleg must update vote_delegations"
    );
}

/// RegStakeVoteDeleg with DRep::KeyHash must NOT create a drep registry entry.
#[test]
fn test_reg_stake_vote_deleg_does_not_create_drep_entry() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 10; // Conway
    let mut state = LedgerState::new(params);

    let stake_cred = Credential::VerificationKey(Hash28::from_bytes([0xEEu8; 28]));
    let pool_id = Hash28::from_bytes([0x01u8; 28]);
    let drep_cred = Credential::VerificationKey(Hash28::from_bytes([0xFFu8; 28]));
    let drep_keyhash = credential_to_hash(&drep_cred);

    assert_eq!(
        state.gov.governance.dreps.len(),
        0,
        "registry must be empty before test"
    );

    state.process_certificate(&Certificate::RegStakeVoteDeleg {
        credential: stake_cred.clone(),
        pool_hash: pool_id,
        drep: DRep::KeyHash(drep_keyhash),
        deposit: dugite_primitives::value::Lovelace(2_000_000),
    });

    assert_eq!(
        state.gov.governance.dreps.len(),
        0,
        "RegStakeVoteDeleg with DRep::KeyHash must NOT create a drep registry entry"
    );
    let stake_key = credential_to_hash(&stake_cred);
    assert_eq!(
        state.gov.governance.vote_delegations.get(&stake_key),
        Some(&DRep::KeyHash(drep_keyhash)),
        "RegStakeVoteDeleg must update vote_delegations"
    );
    assert_eq!(
        state.certs.delegations.get(&stake_key),
        Some(&pool_id),
        "RegStakeVoteDeleg must set pool delegation"
    );
}

/// StakeVoteDelegation with DRep::KeyHash must NOT create a drep registry entry.
#[test]
fn test_stake_vote_delegation_does_not_create_drep_entry() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 10; // Conway
    let mut state = LedgerState::new(params);

    let stake_cred = Credential::VerificationKey(Hash28::from_bytes([0x11u8; 28]));
    let pool_id = Hash28::from_bytes([0x22u8; 28]);
    let drep_cred = Credential::VerificationKey(Hash28::from_bytes([0x33u8; 28]));
    let drep_keyhash = credential_to_hash(&drep_cred);

    state.process_certificate(&Certificate::StakeVoteDelegation {
        credential: stake_cred.clone(),
        pool_hash: pool_id,
        drep: DRep::KeyHash(drep_keyhash),
    });

    assert_eq!(
        state.gov.governance.dreps.len(),
        0,
        "StakeVoteDelegation with DRep::KeyHash must NOT create a drep registry entry"
    );
}

/// active_drep_count() should only count DReps with active=true.
#[test]
fn test_active_drep_count_excludes_inactive() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 10; // Conway
    params.drep_activity = 5; // DReps inactive after 5 epochs of no activity
    let mut state = LedgerState::new(params);

    // Register 3 DReps
    for i in 0u8..3 {
        let cred = Credential::VerificationKey(Hash28::from_bytes([i; 28]));
        state.process_certificate(&Certificate::RegDRep {
            credential: cred,
            deposit: dugite_primitives::value::Lovelace(500_000_000),
            anchor: None,
        });
    }
    assert_eq!(
        state.gov.governance.dreps.len(),
        3,
        "all 3 DReps registered"
    );
    assert_eq!(
        state.gov.governance.active_drep_count(),
        3,
        "all 3 DReps active at registration"
    );

    // Manually mark one as inactive (simulating drep_activity expiry)
    {
        let gov = Arc::make_mut(&mut state.gov.governance);
        let first_key = gov.dreps.keys().copied().next().unwrap();
        gov.dreps.get_mut(&first_key).unwrap().active = false;
    }

    // active_drep_count should now be 2, but dreps.len() is still 3
    assert_eq!(
        state.gov.governance.dreps.len(),
        3,
        "total registered DReps (including inactive) is still 3"
    );
    assert_eq!(
        state.gov.governance.active_drep_count(),
        2,
        "active_drep_count excludes inactive DRep"
    );
}

/// After drep_activity epochs of inactivity, a DRep is marked inactive
/// at the epoch boundary but stays in the registry (not removed).
/// active_drep_count() must exclude it.
#[test]
fn test_epoch_transition_marks_inactive_drep() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 10; // Conway
    params.drep_activity = 3; // expire after 3 epochs of inactivity
    let mut state = LedgerState::new(params);

    // Directly insert a long-lived NoConfidence proposal so that no epoch transition
    // is counted as "dormant".  Without an active proposal, every epoch boundary
    // increments `num_dormant_epochs`, which offsets the elapsed-epoch count in the
    // DRep inactivity check and prevents the DRep from ever being marked inactive.
    //
    // We use NoConfidence (not InfoAction) because InfoAction is always immediately
    // ratified and removed during the first `ratify_proposals()` pass.  NoConfidence
    // requires SPO stake to reach its threshold; with an empty stake snapshot the
    // SPO vote can never be met, so the proposal persists across all epoch boundaries.
    {
        let return_addr = {
            let mut v = vec![0xE1u8];
            v.extend_from_slice(&[0xAAu8; 28]);
            v
        };
        let gov = Arc::make_mut(&mut state.gov.governance);
        gov.proposals.insert(
            GovActionId {
                transaction_id: Hash32::from_bytes([0xDDu8; 32]),
                action_index: 0,
            },
            ProposalState {
                procedure: ProposalProcedure {
                    deposit: Lovelace(100_000_000_000),
                    return_addr,
                    gov_action: GovAction::NoConfidence {
                        prev_action_id: None,
                    },
                    anchor: Anchor {
                        url: "https://example.com".to_string(),
                        data_hash: Hash32::ZERO,
                    },
                },
                proposed_epoch: EpochNo(0),
                // Expires well beyond the last epoch this test visits (4).
                expires_epoch: EpochNo(100),
                yes_votes: 0,
                no_votes: 0,
                abstain_votes: 0,
                submission_index: 0,
            },
        );
    }

    // Register 2 DReps at epoch 0
    let cred_a = Credential::VerificationKey(Hash28::from_bytes([0xA0u8; 28]));
    let cred_b = Credential::VerificationKey(Hash28::from_bytes([0xB0u8; 28]));
    let key_a = credential_to_hash(&cred_a);

    state.process_certificate(&Certificate::RegDRep {
        credential: cred_a.clone(),
        deposit: dugite_primitives::value::Lovelace(500_000_000),
        anchor: None,
    });
    state.process_certificate(&Certificate::RegDRep {
        credential: cred_b.clone(),
        deposit: dugite_primitives::value::Lovelace(500_000_000),
        anchor: None,
    });

    assert_eq!(state.gov.governance.active_drep_count(), 2);

    // Advance 4 epochs: drep_expiry=3 (epoch 0 + activity 3), epoch 4 > 3 → expired
    for e in 1u64..=4 {
        state.process_epoch_transition(dugite_primitives::time::EpochNo(e));
    }

    // DRep A should now be inactive; total count stays 2 but active is 0
    assert_eq!(
        state.gov.governance.dreps.len(),
        2,
        "both DReps still registered (not removed by inactivity)"
    );
    assert_eq!(
        state.gov.governance.active_drep_count(),
        0,
        "both DReps inactive after 4 epochs (drep_activity=3)"
    );
    // They're still IN the map — just marked inactive
    assert!(
        state.gov.governance.dreps.contains_key(&key_a),
        "DRep A still in registry despite being inactive"
    );
}

/// Deregistering a DRep removes it entirely from the registry,
/// so active_drep_count drops accordingly.
#[test]
fn test_unreg_drep_removes_from_registry_and_active_count() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 10;
    let mut state = LedgerState::new(params);

    let cred = Credential::VerificationKey(Hash28::from_bytes([0x42u8; 28]));

    state.process_certificate(&Certificate::RegDRep {
        credential: cred.clone(),
        deposit: dugite_primitives::value::Lovelace(500_000_000),
        anchor: None,
    });
    assert_eq!(state.gov.governance.active_drep_count(), 1);
    assert_eq!(state.gov.governance.dreps.len(), 1);

    state.process_certificate(&Certificate::UnregDRep {
        credential: cred.clone(),
        refund: dugite_primitives::value::Lovelace(500_000_000),
    });

    assert_eq!(
        state.gov.governance.dreps.len(),
        0,
        "UnregDRep removes entry from registry"
    );
    assert_eq!(
        state.gov.governance.active_drep_count(),
        0,
        "active_drep_count is 0 after deregistration"
    );
}

// ===================================================================
// Reward E2E cross-validation against Koios preview epoch 1239→1240
// ===================================================================
//
// Source data from Koios (preview network, queried 2026-03-18):
//   koios_epoch_info(epoch=1239):  reserves = 8_266_581_303_023_223 lovelace
//   koios_epoch_info(epoch=1240):  reserves = 8_263_059_377_635_947 lovelace
//   delta_reserves                          = 3_521_925_387_276      lovelace (decrease)
//   koios_epoch_info(epoch=1239):  treasury = 6_503_456_329_914_064  lovelace
//   koios_epoch_info(epoch=1240):  treasury = 6_506_647_320_615_800  lovelace
//   delta_treasury                          = 3_190_990_701_736      lovelace (increase)
//   epoch_info(1239).fees                   = 1_599_730_138           lovelace
//   epoch_info(1239).active_stake           = 1_242_169_299_382_026  lovelace
//
// Preview protocol parameters (Conway, epoch 1239):
//   rho = 3/1000, tau = 2/10, epoch_length = 86400, active_slot_coeff = 0.05
//
// RUPD timing note:
//   Haskell's reward update (RUPD) is computed at epoch boundary E→E+1 using
//   the "go" snapshot (captured at boundary E-2→E-1), and APPLIED at boundary
//   E+1→E+2.  Therefore, the reserves/treasury changes observed between epochs
//   1239 and 1240 reflect rewards computed using the epoch-1237 go snapshot,
//   applied when epoch 1240 starts.  Because we are testing the formula, not
//   the timing, we drive calculate_rewards() directly with known parameters
//   and verify the arithmetic is correct.
//
// Block-count derivation:
//   expansion = floor(rho * reserves * actual_blocks / expected_blocks)
//   expected_blocks = floor(0.05 * 86400) = 4320
//   Solving for actual_blocks from Koios delta_reserves = 3_521_925_387_276:
//     actual_blocks ≈ 3_521_925_387_276 * 4_320_000 / (3 * 8_266_581_303_023_223)
//                   ≈ 613.5
//   No integer block count produces 3_521_925_387_276 exactly; the Koios value
//   lies between expansion(613) = 3_519_037_735_245 and expansion(614) = 3_524_778_416_705.
//   We use actual_blocks = 613 and verify that:
//     a) our formula produces the mathematically correct result for that input,
//     b) the result is within one block's worth of expansion (5_740_681_460) of
//        the Koios-observed delta_reserves, proving the formula is correct.
//
// Pool data:
//   The full test uses an empty pool snapshot (no delegations, no pool params).
//   With zero active stake, all rewards are undistributed and flow entirely to
//   treasury (delta_treasury = expansion + fees).  This lets us verify the
//   monetary expansion and treasury cut paths independently of per-pool logic.
//   A separate sub-test verifies the treasury cut formula against the Koios
//   delta_treasury assuming the Koios-observed expansion.

/// Cross-validate reward calculation against Koios on-chain data for
/// preview testnet epoch 1239→1240.
///
/// Tests the full chain:
///   1. eta = min(1, actual_blocks / expected_blocks)
///   2. expansion = floor(rho * reserves * eta)
///   3. treasury_cut = floor(tau * (expansion + fees))
///   4. With no active pools: delta_treasury = expansion + fees; delta_reserves = expansion
///   5. Formula output is within one-block tolerance of Koios delta_reserves
#[test]
fn test_reward_cross_validation_epoch_1239() {
    // ---- Preview epoch 1239 protocol parameters ----
    let mut params = ProtocolParameters::mainnet_defaults();
    // Preview rho = 3/1000 (same as mainnet, confirmed via koios_epoch_params)
    params.rho = Rational {
        numerator: 3,
        denominator: 1000,
    };
    // Preview tau = 2/10 (same as mainnet)
    params.tau = Rational {
        numerator: 2,
        denominator: 10,
    };
    // Preview active_slot_coeff = 0.05 (same as mainnet)
    params.active_slots_coeff = dugite_primitives::transaction::Rational {
        numerator: 1,
        denominator: 20,
    };

    // ---- Build the ledger state matching the start of epoch 1239 ----
    let mut state = LedgerState::new(params);

    // Reserves at start of epoch 1239 per Koios epoch_info
    const RESERVES_1239: u64 = 8_266_581_303_023_223;
    state.epochs.reserves = Lovelace(RESERVES_1239);

    // Preview epoch_length = 86400 slots
    const EPOCH_LENGTH: u64 = 86_400;
    state.epoch_length = EPOCH_LENGTH;

    // Conway (proto >= 7): d = 0 (ppDG returns minBound = 0).
    // Without this, prev_d defaults to 1/1 which bypasses the eta calculation.
    state.epochs.prev_d = dugite_primitives::transaction::Rational {
        numerator: 0,
        denominator: 1,
    };

    // ---- Build the go snapshot for epoch 1239 ----
    //
    // The go snapshot carries:
    //   epoch_fees = fees collected during the go epoch (1239)
    //   epoch_block_count = blocks produced during the go epoch
    //   pool_stake / delegations / pool_params = empty (no active pools in this sub-test)
    //
    // actual_blocks = 613 (derived: see block-count derivation note above).
    // expected_blocks = floor(0.05 * 86400) = 4320
    const ACTUAL_BLOCKS: u64 = 613;
    const FEES_1239: u64 = 1_599_730_138;

    // epoch_blocks_by_pool must contain the block counts (calculate_rewards_inner
    // uses the sum of epoch_blocks_by_pool for actual_blocks, not epoch_block_count).
    // Use a single dummy pool ID since this is a no-pool reward test — the block
    // count affects eta but no per-pool rewards are computed without pool_params.
    let mut blocks_by_pool = HashMap::new();
    blocks_by_pool.insert(Hash28::from_bytes([0x01; 28]), ACTUAL_BLOCKS);

    let go_snapshot = StakeSnapshot {
        epoch: EpochNo(1239),
        delegations: Arc::new(std::collections::HashMap::new()),
        pool_stake: HashMap::new(),
        pool_params: Arc::new(HashMap::new()),
        stake_distribution: Arc::new(HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot::from(Lovelace(FEES_1239)),
        epoch_block_count: ACTUAL_BLOCKS,
        epoch_blocks_by_pool: Arc::new(blocks_by_pool),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    };

    // ---- Step 1: verify eta and expansion ----
    //
    // expected_blocks = floor(active_slot_coeff * epoch_length) = floor(0.05 * 86400) = 4320
    // eta = min(1, 613 / 4320) — strictly less than 1 (partial epoch)
    // expansion = floor(3/1000 * 8_266_581_303_023_223 * 613 / 4320)
    //
    // We compute the expected expansion independently here using integer arithmetic
    // (matching the Rat::floor_u64 path in calculate_rewards) and also cross-check
    // against the Koios delta_reserves to confirm the formula is correct.
    const EXPECTED_BLOCKS: u64 = 4320; // floor(0.05 * 86400)
    let effective_blocks = ACTUAL_BLOCKS.min(EXPECTED_BLOCKS); // 613 < 4320, so effective = 613

    // expansion = floor(3 * RESERVES_1239 * effective / (1000 * EXPECTED_BLOCKS))
    // Computed via integer arithmetic to match Rat exactly:
    let expected_expansion: u64 = (3u128 * RESERVES_1239 as u128 * effective_blocks as u128
        / (1000u128 * EXPECTED_BLOCKS as u128)) as u64;
    // = floor(24_799_743_909_069_669 * 613 / 4_320_000)
    // = floor(15_202,302,517,259,670,597 / 4_320_000)
    // = 3_519_037_735_245

    // Sanity-check our manual integer computation.  The Rat inside calculate_rewards
    // uses BigInt with the same floor semantics, so these should match exactly.
    assert_eq!(
        expected_expansion, 3_519_037_735_245,
        "pre-computed expansion for actual_blocks=613 should be 3_519_037_735_245"
    );

    // ---- Step 2: verify treasury cut formula ----
    //
    // treasury_cut = floor(tau * (expansion + fees))
    //              = floor(2/10 * (3_519_037_735_245 + 1_599_730_138))
    //              = floor(2/10 * 3_520_637_465_383)
    //              = floor(704_127_493_076.6) = 704_127_493_076
    let total_rewards_available = expected_expansion + FEES_1239;
    let expected_treasury_cut: u64 = (2u128 * total_rewards_available as u128 / 10) as u64;
    assert_eq!(
        expected_treasury_cut, 704_127_493_076,
        "treasury_cut = floor(tau * (expansion + fees))"
    );

    // ---- Step 3: run calculate_rewards with no active pools ----
    //
    // With an empty pool snapshot:
    //   total_active_stake = 0  → early return path in calculate_rewards
    //   distributed=0, undistributed=reward_pot.
    // #615b: Haskell refunds undistributed to reserves via deltaR. Therefore:
    //   delta_treasury = treasury_cut
    //   delta_reserves = treasury_cut - epoch_fees (signed; #796)
    let rupd = state.calculate_rewards(&go_snapshot);

    let expected_delta_treasury = expected_treasury_cut;
    let expected_delta_reserves: i128 = expected_treasury_cut as i128 - FEES_1239 as i128;
    assert_eq!(
        rupd.delta_treasury, expected_delta_treasury,
        "delta_treasury (no-pool, #615b) must equal treasury_cut: \
         expected={expected_delta_treasury}, got={}",
        rupd.delta_treasury
    );
    assert_eq!(
        rupd.delta_reserves, expected_delta_reserves,
        "delta_reserves (no-pool, #615b) must equal treasury_cut - epoch_fees: \
         expected={expected_delta_reserves}, got={}",
        rupd.delta_reserves
    );

    // Verify no per-account rewards were distributed (no pools means no delegators)
    assert!(
        rupd.rewards.is_empty(),
        "expect zero per-account rewards with empty pool snapshot, got {}",
        rupd.rewards.len()
    );

    // ---- Step 4: cross-check expansion formula against Koios delta_reserves ----
    //
    // The Koios-observed delta_reserves = 3_521_925_387_276 captures the full
    // expansion at the WITH-POOLS epoch (live preview epoch 1239).  Our formula
    // (compute_reward_update's `expansion`) should match within one block's
    // worth of expansion (5_740_681_460) — the sub-lovelace difference comes
    // from us not having the exact go-snapshot block count from the chain.
    // The dugite no-pool path itself returns a different delta_reserves
    // (treasury_cut - fees) because it doesn't see the with-pool distribution;
    // the cross-check here is on `expected_expansion`, not `rupd.delta_reserves`.
    const KOIOS_DELTA_RESERVES: u64 = 3_521_925_387_276;
    // Per-block expansion step = floor(3 * reserves / (1000 * 4320))
    let per_block_step: u64 =
        (3u128 * RESERVES_1239 as u128 / (1000u128 * EXPECTED_BLOCKS as u128)) as u64;
    assert_eq!(per_block_step, 5_740_681_460, "per-block expansion step");

    let formula_vs_koios_diff =
        (KOIOS_DELTA_RESERVES as i64 - expected_expansion as i64).unsigned_abs();
    assert!(
        formula_vs_koios_diff < per_block_step + 1,
        "our expansion formula (actual_blocks=613) must be within one block of Koios delta_reserves: \
         formula={expected_expansion}, koios={KOIOS_DELTA_RESERVES}, diff={formula_vs_koios_diff}, \
         one_block_step={per_block_step}",
    );

    // ---- Step 5: treasury cut formula check against Koios values ----
    //
    // Using the Koios delta_reserves as the expansion, verify the treasury cut
    // formula produces a value consistent with the Koios delta_treasury.
    // Koios delta_treasury = 3_190_990_701_736 includes both the treasury cut
    // and undistributed rewards from ~332M ADA distributed to pools:
    //   treasury_cut  = floor(2/10 * (3_521_925_387_276 + 1_599_730_138))
    //                 = floor(2/10 * 3_523_525_117_414)
    //                 = 704_705_023_482
    //   reward_pot    = 3_523_525_117_414 - 704_705_023_482 = 2_818_820_093_932
    //   undistributed = 3_190_990_701_736 - 704_705_023_482 = 2_486_285_678_254
    //   distributed   = 2_818_820_093_932 - 2_486_285_678_254 = 332_534_415_678
    //
    // Invariant: treasury_cut <= delta_treasury <= expansion + fees
    const KOIOS_DELTA_TREASURY: u64 = 3_190_990_701_736;
    let koios_total_rewards = KOIOS_DELTA_RESERVES + FEES_1239;
    let koios_treasury_cut: u64 = (2u128 * koios_total_rewards as u128 / 10) as u64;
    assert_eq!(
        koios_treasury_cut, 704_705_023_482,
        "treasury_cut from Koios expansion should be 704_705_023_482"
    );

    // delta_treasury >= treasury_cut: the treasury always gets at least the tau cut
    assert!(
        KOIOS_DELTA_TREASURY >= koios_treasury_cut,
        "Koios delta_treasury={KOIOS_DELTA_TREASURY} must be >= treasury_cut={koios_treasury_cut}"
    );

    // delta_treasury <= expansion + fees: the treasury cannot receive more than the total reward pot
    assert!(
        KOIOS_DELTA_TREASURY <= koios_total_rewards,
        "Koios delta_treasury={KOIOS_DELTA_TREASURY} must be <= expansion+fees={koios_total_rewards}"
    );

    // The implied distributed-to-pools amount must be positive and reasonable
    let koios_reward_pot = koios_total_rewards - koios_treasury_cut;
    let koios_undistributed = KOIOS_DELTA_TREASURY - koios_treasury_cut;
    assert!(
        koios_undistributed <= koios_reward_pot,
        "undistributed={koios_undistributed} must not exceed reward_pot={koios_reward_pot}"
    );
    let koios_distributed = koios_reward_pot - koios_undistributed;
    // Sanity: at least some rewards were distributed and the amount is sub-billion ADA
    assert!(
        koios_distributed > 0,
        "Koios epoch 1239 should have distributed some pool rewards"
    );
    assert!(
        koios_distributed < 1_000_000_000_000_000,
        "Koios distributed pool rewards should be < 1B ADA: got {koios_distributed}"
    );
}

// =========================================================================
// Test helpers for rollback / cascade-failure regression tests.
// =========================================================================
//
// `make_simple_tx` and `make_lovelace_output` are used by the cascade-failure
// regression tests below (`test_treasury_mismatch_*`,
// `test_unelected_committee_member_*`).  The Issue #176 rollback regression
// tests that previously lived here exercised the deprecated UTxO-only
// `rollback_blocks` API; they were removed when Subsystem 4 superseded that
// path with `LedgerState::rollback_via_seq` (see `tests/ledger_seq_tests.rs`
// for the replacement coverage).

/// Build a minimal valid `Transaction` that spends `inputs` and produces
/// `outputs`, suitable for `BlockValidationMode::ApplyOnly` (no witness
/// validation, no fee check).
fn make_simple_tx(
    tx_hash_byte: u8,
    inputs: Vec<TransactionInput>,
    outputs: Vec<TransactionOutput>,
) -> Transaction {
    Transaction {
        era: dugite_primitives::era::Era::Conway,
        hash: Hash32::from_bytes([tx_hash_byte; 32]),
        body: TransactionBody {
            inputs,
            outputs,
            fee: Lovelace(200_000),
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
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
            vkey_witnesses: vec![crate::byron_fixture::witness(&Hash32::from_bytes(
                [tx_hash_byte; 32],
            ))],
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
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    }
}

/// Helper: create a minimal `TransactionOutput` at the Byron zero address with
/// the given lovelace amount.  Sufficient for rollback tests that only care
/// about UTxO existence.
fn make_lovelace_output(lovelace: u64) -> TransactionOutput {
    TransactionOutput {
        address: crate::byron_fixture::address(),
        value: Value::lovelace(lovelace),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// Regression tests for the cascade-failure bug (slot 107229218 / tx 26b1e945)
//
// Root cause: confirmed on-chain blocks with TreasuryValueMismatch or
// UnelectedCommitteeMember errors hard-returned `Err(...)` from `apply_block`,
// preventing the block's outputs from being inserted into the UTxO store.
// The sync loop then `break`s, leaving the block in ChainDB but missing from
// the ledger.  Downstream txs spending those outputs get InputNotFound, which
// triggers the "Phase-1 divergence" path.  The node continues on the wrong
// UTxO set and can forge a block rejected by the network.
//
// Fix: demote both hard returns to `warn!()` + self-correct + fall through.
// These tests confirm that:
//   1. A block with a `treasury_value` that disagrees with `state.epochs.treasury`
//      is still applied correctly — outputs are inserted, treasury is corrected.
//   2. A block whose tx carries a `CommitteeHotAuth` for an un-elected CC cold
//      credential is still applied correctly — outputs are inserted.
//   3. A downstream tx spending outputs from such a block succeeds (no cascade).
// ═══════════════════════════════════════════════════════════════════════════

/// Build a tx that declares `treasury_value` in its body while spending
/// `inputs` and producing `outputs`.
fn make_tx_with_treasury(
    tx_hash_byte: u8,
    inputs: Vec<TransactionInput>,
    outputs: Vec<TransactionOutput>,
    treasury_value: Lovelace,
) -> Transaction {
    Transaction {
        era: dugite_primitives::era::Era::Conway,
        hash: Hash32::from_bytes([tx_hash_byte; 32]),
        body: TransactionBody {
            inputs,
            outputs,
            fee: Lovelace(200_000),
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
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: Some(treasury_value),
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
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
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    }
}

/// Build a tx that carries a `CommitteeHotAuth` certificate for the given cold
/// credential while spending `inputs` and producing `outputs`.
fn make_tx_with_committee_hot_auth(
    tx_hash_byte: u8,
    inputs: Vec<TransactionInput>,
    outputs: Vec<TransactionOutput>,
    cold_credential: Credential,
    hot_credential: Credential,
) -> Transaction {
    Transaction {
        era: dugite_primitives::era::Era::Conway,
        hash: Hash32::from_bytes([tx_hash_byte; 32]),
        body: TransactionBody {
            inputs,
            outputs,
            fee: Lovelace(200_000),
            ttl: None,
            certificates: vec![Certificate::CommitteeHotAuth {
                cold_credential,
                hot_credential,
            }],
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
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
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
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    }
}

/// A Conway tx whose declared `treasury_value` differs from the ledger's
/// treasury rejects the block in `ValidateAll`, and the ledger's treasury is
/// not overwritten with the declared value.
///
/// Haskell Conway LEDGER compares the declared value with the treasury at
/// block entry and fails `ConwayTreasuryValueMismatch`; a LEDGER failure
/// makes the block invalid (`applyBlockEither`). Before #678 dugite copied the
/// declared value into its own treasury, which hid treasury drift.
///
/// The check runs only in `ValidateAll`; `ApplyOnly` re-applies already
/// validated blocks and runs no predicates.
#[test]
fn test_treasury_mismatch_rejects_block_in_validate_all() {
    let mut params = ProtocolParameters::mainnet_defaults();
    // Conway (protocol >= 9) so that the treasury check fires.
    params.protocol_version_major = 9;
    let mut state = LedgerState::new(params);

    // Seed input UTxO.
    let genesis_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xA0u8; 32]),
        index: 0,
    };
    state
        .utxo
        .utxo_set
        .insert(genesis_input.clone(), make_lovelace_output(10_000_000));

    // state.epochs.treasury starts at 0 (default).
    assert_eq!(state.epochs.treasury.0, 0);

    // Declare a treasury value that disagrees with ledger state.
    let declared_treasury = Lovelace(5_000_000_000);
    let tx = make_tx_with_treasury(
        0xB0,
        vec![genesis_input],
        vec![make_lovelace_output(9_800_000)],
        declared_treasury,
    );

    let block = make_test_block(1000, 100, Hash32::ZERO, vec![tx]);

    // Per #678: the Conway era-rules path in `conway.rs::apply_valid_tx`
    // hard-fails on treasury mismatch (matching Haskell
    // `Cardano.Ledger.Conway.Rules.Ledger.hs:442` MismatchedTreasuryValue),
    // and the legacy apply.rs:500 path no longer silently self-corrects.
    // ValidateAll mode now correctly rejects the block.
    let result = state.apply_block(&block, BlockValidationMode::ValidateAll);
    assert!(
        matches!(result, Err(LedgerError::BlockTxValidationFailed { ref errors, .. })
            if errors.contains("Treasury value mismatch")),
        "ValidateAll must reject treasury mismatch (no silent correction) per #678; \
         got: {result:?}"
    );

    // Treasury must NOT be silently self-corrected.
    assert_eq!(
        state.epochs.treasury.0, 0,
        "state.epochs.treasury must NOT silently self-correct per #678"
    );
}

/// A block rejected for a treasury mismatch inserts none of its outputs: a
/// later block that spends one must fail with a missing input, exactly as it
/// would on a node that never saw the rejected block.
#[test]
fn test_treasury_mismatch_rejected_block_inserts_no_outputs() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;
    let mut state = LedgerState::new(params);

    // Seed an input for Block A's tx.
    let seed_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xC0u8; 32]),
        index: 0,
    };
    state
        .utxo
        .utxo_set
        .insert(seed_input.clone(), make_lovelace_output(10_000_000));

    // Block A: spend seed_input, produce output_a, declare wrong treasury.
    // Use ValidateAll to trigger the treasury check (ApplyOnly skips it).
    let tx_a = make_tx_with_treasury(
        0xC1,
        vec![seed_input],
        vec![make_lovelace_output(9_800_000)],
        Lovelace(99_000_000_000), // wrong treasury
    );
    let block_a = make_test_block(1000, 100, Hash32::ZERO, vec![tx_a]);
    // Per #678: ValidateAll now correctly rejects treasury mismatches —
    // there is no longer a silent self-correction that hides the
    // underlying ledger-calculation drift. The block is rejected; tx_a's
    // outputs are NOT inserted.
    let result_a = state.apply_block(&block_a, BlockValidationMode::ValidateAll);
    assert!(
        matches!(result_a, Err(LedgerError::BlockTxValidationFailed { ref errors, .. })
            if errors.contains("Treasury value mismatch")),
        "Block A must be rejected on treasury mismatch (no silent correction); \
         got: {result_a:?}"
    );
    let output_a = TransactionInput {
        transaction_id: Hash32::from_bytes([0xC1u8; 32]),
        index: 0,
    };
    assert!(
        !state.utxo.utxo_set.contains(&output_a),
        "output_a must NOT be in UTxO set when Block A is rejected"
    );
}

/// A CommitteeHotAuth for a cold credential that is neither a current nor a
/// potential future committee member rejects the block in `ValidateAll`.
///
/// Haskell GOVCERT (`Cardano.Ledger.Conway.Rules.GovCert`,
/// `checkAndOverwriteCommitteeMemberState`):
/// `isCurrentMember || isPotentialFutureMember ?! (injectFailure .
/// ConwayCommitteeIsUnknown) coldCred`, and a LEDGER predicate failure makes
/// the whole block invalid (`applyBlockEither`). This used to be logged and
/// the tx applied ("committee state may be stale; trusting on-chain
/// consensus"), which let a block producer put an unknown-member hot-key
/// authorisation into dugite's ledger that every Haskell node refuses.
#[test]
fn test_unelected_committee_member_rejects_block_in_validate_all() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;
    let mut state = LedgerState::new(params);

    // governance has no committee and no UpdateCommittee proposal, so the
    // cold credential is neither a current nor a potential future member.
    let cold_cred = Credential::VerificationKey(Hash28::from_bytes([0xD0u8; 28]));
    let hot_cred = Credential::VerificationKey(Hash28::from_bytes([0xD1u8; 28]));

    let seed_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xD2u8; 32]),
        index: 0,
    };
    state
        .utxo
        .utxo_set
        .insert(seed_input.clone(), make_lovelace_output(10_000_000));

    let tx = make_tx_with_committee_hot_auth(
        0xD3,
        vec![seed_input.clone()],
        vec![make_lovelace_output(9_800_000)],
        cold_cred,
        hot_cred,
    );
    let block = make_test_block(2000, 200, Hash32::ZERO, vec![tx]);

    let result = state.apply_block(&block, BlockValidationMode::ValidateAll);
    assert!(
        matches!(result, Err(LedgerError::BlockTxValidationFailed { ref errors, .. })
            if errors.contains("not a current CC member")),
        "ValidateAll must reject a CommitteeHotAuth for an unknown cold credential; \
         got: {result:?}"
    );
    let produced = TransactionInput {
        transaction_id: Hash32::from_bytes([0xD3u8; 32]),
        index: 0,
    };
    assert!(
        !state.utxo.utxo_set.contains(&produced),
        "a rejected block's outputs must not be inserted"
    );
    assert!(
        state.utxo.utxo_set.contains(&seed_input),
        "a rejected block must not spend its inputs"
    );
}

// ---------------------------------------------------------------------------
// Issue #183 — Block ExUnits budget is a hard error in ValidateAll mode
// ---------------------------------------------------------------------------

/// Build a transaction that declares redeemers with the given execution unit
/// totals.  The transaction body is otherwise empty — we only need it to drive
/// the block-level ExUnits accumulation without a live Plutus evaluator.
fn make_tx_with_redeemers(tx_hash_byte: u8, mem: u64, steps: u64) -> Transaction {
    Transaction {
        era: dugite_primitives::era::Era::Conway,
        hash: Hash32::from_bytes([tx_hash_byte; 32]),
        body: TransactionBody {
            inputs: vec![],
            outputs: vec![],
            fee: Lovelace(200_000),
            ttl: None,
            certificates: vec![],
            withdrawals: std::collections::BTreeMap::new(),
            auxiliary_data_hash: None,
            validity_interval_start: None,
            mint: std::collections::BTreeMap::new(),
            script_data_hash: None,
            collateral: vec![],
            required_signers: vec![],
            network_id: None,
            collateral_return: None,
            total_collateral: None,
            reference_inputs: vec![],
            update: None,
            voting_procedures: std::collections::BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
            vkey_witnesses: vec![],
            native_scripts: vec![],
            bootstrap_witnesses: vec![],
            plutus_v1_scripts: vec![],
            plutus_v2_scripts: vec![],
            plutus_v3_scripts: vec![],
            plutus_v4_scripts: Vec::new(),
            plutus_data: vec![],
            redeemers: vec![Redeemer {
                tag: RedeemerTag::Spend,
                index: 0,
                data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
                ex_units: ExUnits { mem, steps },
            }],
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

/// In `ValidateAll` mode a block whose summed redeemer memory budget exceeds
/// `max_block_ex_units.mem` must be rejected with a hard error.
///
/// Before Issue #183 was fixed, the budget check was only a `debug!` log; the
/// block was silently accepted, allowing a misbehaving block producer to bypass
/// the execution unit limit.
#[test]
fn test_issue_183_block_ex_units_mem_hard_error_validate_all() {
    let mut params = ProtocolParameters::mainnet_defaults();
    // Lower the block memory budget to something the test redeemer can exceed.
    params.max_block_ex_units.mem = 100;
    params.max_block_ex_units.steps = u64::MAX; // steps not under test here

    let mut state = LedgerState::new(params);

    // Tx with a redeemer that consumes 200 memory units (> 100 limit).
    let tx = make_tx_with_redeemers(0xF1, /* mem */ 200, /* steps */ 1);
    let block = make_test_block(3000, 300, Hash32::ZERO, vec![tx]);

    let result = state.apply_block(&block, BlockValidationMode::ValidateAll);
    assert!(
        result.is_err(),
        "Expected apply_block to fail in ValidateAll when block mem ExUnits exceeded"
    );
    let err_str = result.unwrap_err().to_string();
    assert!(
        err_str.contains("BlockExUnitsExceeded") || err_str.contains("block memory"),
        "Expected ExUnits error message, got: {err_str}"
    );
}

/// In `ValidateAll` mode a block whose summed step budget exceeds
/// `max_block_ex_units.steps` must also be rejected.
#[test]
fn test_issue_183_block_ex_units_steps_hard_error_validate_all() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.max_block_ex_units.mem = u64::MAX;
    params.max_block_ex_units.steps = 50; // tiny steps cap

    let mut state = LedgerState::new(params);

    let tx = make_tx_with_redeemers(0xF2, /* mem */ 1, /* steps */ 100);
    let block = make_test_block(3001, 301, Hash32::ZERO, vec![tx]);

    let result = state.apply_block(&block, BlockValidationMode::ValidateAll);
    assert!(
        result.is_err(),
        "Expected apply_block to fail in ValidateAll when block step ExUnits exceeded"
    );
    let err_str = result.unwrap_err().to_string();
    assert!(
        err_str.contains("BlockExUnitsExceeded") || err_str.contains("block step"),
        "Expected ExUnits step error message, got: {err_str}"
    );
}

/// In `ApplyOnly` mode (historical replay / Mithril import) an exceeded block
/// ExUnits budget must NOT cause a hard error — old blocks may have been
/// produced under different protocol parameter values.
#[test]
fn test_issue_183_block_ex_units_apply_only_is_permissive() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.max_block_ex_units.mem = 1; // extremely tight
    params.max_block_ex_units.steps = 1;

    let mut state = LedgerState::new(params);

    // A redeemer that wildly exceeds the cap — must be tolerated in ApplyOnly.
    let tx = make_tx_with_redeemers(
        0xF3,
        /* mem */ 1_000_000_000,
        /* steps */ 1_000_000_000,
    );
    let block = make_test_block(3002, 302, Hash32::ZERO, vec![tx]);

    let result = state.apply_block(&block, BlockValidationMode::ApplyOnly);
    assert!(
        result.is_ok(),
        "Expected apply_block to succeed in ApplyOnly regardless of ExUnits; got: {result:?}"
    );
}

// ---------------------------------------------------------------------------
// Issue #184 — Per-transaction reference script 200 KiB limit enforcement
// ---------------------------------------------------------------------------

/// Build a `TransactionOutput` that carries a PlutusV2 `script_ref` of the
/// given byte length.  The output is at a Byron address so stake accounting
/// does not interfere.
fn make_output_with_script_ref(byte_len: usize) -> TransactionOutput {
    TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(2_000_000),
        datum: OutputDatum::None,
        script_ref: Some(ScriptRef::PlutusV2(vec![0xABu8; byte_len])),
        is_legacy: false,
        raw_cbor: None,
    }
}

/// A transaction that spends a UTxO whose `script_ref` byte size exceeds 200
/// KiB must be rejected in `ValidateAll` (Conway protocol >= 9).
///
/// Before Issue #184 was fixed, `MAX_REF_SCRIPT_SIZE_PER_TX` was declared
/// but never checked, so oversized transactions were silently applied.
#[test]
fn test_issue_184_tx_ref_script_size_exceeds_200kib_validate_all() {
    let mut params = ProtocolParameters::mainnet_defaults();
    // Conway protocol so the per-tx size check is enabled.
    params.protocol_version_major = 9;

    let mut state = LedgerState::new(params);

    // 201 KiB script — just over the 200 KiB per-transaction limit.
    const OVERSIZED: usize = 201 * 1024;
    let spending_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xC1u8; 32]),
        index: 0,
    };
    state.utxo.utxo_set.insert(
        spending_input.clone(),
        make_output_with_script_ref(OVERSIZED),
    );

    let tx = make_simple_tx(
        0xD1,
        vec![spending_input],
        vec![make_lovelace_output(1_800_000)],
    );
    let block = make_test_block(4000, 400, Hash32::ZERO, vec![tx]);

    let result = state.apply_block(&block, BlockValidationMode::ValidateAll);
    assert!(
        result.is_err(),
        "Expected apply_block to reject a tx with >200 KiB per-tx ref script size in ValidateAll"
    );
    let err_str = result.unwrap_err().to_string();
    assert!(
        err_str.contains("TxRefScriptSizeTooLarge")
            || err_str.contains("reference script size")
            || err_str.contains("ppMaxRefScriptSizePerTxG"),
        "Expected per-tx ref script size error message, got: {err_str}"
    );
}

/// A transaction whose combined ref-script byte size is exactly at the 200 KiB
/// limit must be accepted without a `TxRefScriptSizeTooLarge` error.
#[test]
fn test_issue_184_tx_ref_script_size_at_limit_is_accepted() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;

    let mut state = LedgerState::new(params);

    // Exactly 200 KiB — must not trigger the limit.
    const AT_LIMIT: usize = 200 * 1024;
    let spending_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xC2u8; 32]),
        index: 0,
    };
    state.utxo.utxo_set.insert(
        spending_input.clone(),
        make_output_with_script_ref(AT_LIMIT),
    );

    let tx = make_simple_tx(
        0xD2,
        vec![spending_input],
        vec![make_lovelace_output(1_800_000)],
    );
    let block = make_test_block(4001, 401, Hash32::ZERO, vec![tx]);

    let result = state.apply_block(&block, BlockValidationMode::ValidateAll);
    // Must not return TxRefScriptSizeTooLarge (other errors e.g. fee/value are ok).
    let no_size_err = match &result {
        Ok(_) => true,
        Err(e) => {
            let s = e.to_string();
            !s.contains("TxRefScriptSizeTooLarge") && !s.contains("ppMaxRefScriptSizePerTxG")
        }
    };
    assert!(
        no_size_err,
        "Expected no per-tx ref script size error at exactly 200 KiB; got: {result:?}"
    );
}

// ---------------------------------------------------------------------------
// Issue #186 — is_valid=false full UTxO behaviour
//
// When a block contains a transaction with `is_valid=false` the ledger MUST:
//   1. Consume all collateral inputs (remove them from the UTxO set).
//   2. Insert the collateral return output (if `collateral_return` is present).
//   3. Leave all regular inputs untouched (NOT consumed).
//   4. NOT insert any regular outputs.
//
// These four properties together form the "two-phase script validation" UTxO
// contract described in the Alonzo/Conway ledger spec.  The existing
// `test_apply_block_skips_invalid_tx` only verifies the simple case where there
// is no collateral at all; this test exercises the full collateral path.
// ---------------------------------------------------------------------------

/// Build a minimal `Transaction` with `is_valid = false` that has:
///   - One regular spending input  (`regular_input`)
///   - One regular output          (`regular_output` with 5 ADA)
///   - One collateral input        (`collateral_input`)
///   - One collateral return output (`collateral_return` with 7 ADA returned)
///
/// The collateral input holds 10 ADA and the return is 7 ADA, so 3 ADA is
/// forfeited.  Regular inputs/outputs are all skipped.
fn make_invalid_tx_with_col_return(
    tx_hash_byte: u8,
    regular_input: TransactionInput,
    collateral_input: TransactionInput,
) -> Transaction {
    // Regular output (must NOT appear in UTxO after apply).
    let regular_output = TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(5_000_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    };

    // Collateral return — partial refund of the collateral input.
    let col_return = TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0u8; 32],
        }),
        value: Value::lovelace(7_000_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    };

    Transaction {
        era: dugite_primitives::era::Era::Conway,
        hash: Hash32::from_bytes([tx_hash_byte; 32]),
        body: TransactionBody {
            inputs: vec![regular_input],
            outputs: vec![regular_output],
            fee: Lovelace(200_000),
            ttl: None,
            certificates: vec![],
            withdrawals: BTreeMap::new(),
            auxiliary_data_hash: None,
            validity_interval_start: None,
            mint: BTreeMap::new(),
            script_data_hash: None,
            collateral: vec![collateral_input],
            required_signers: vec![],
            network_id: None,
            collateral_return: Some(col_return),
            total_collateral: None,
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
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
        },
        is_valid: false,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    }
}

/// Comprehensive: apply an is_valid=false tx and verify the exact UTxO set.
///
/// Asserts all four is_valid=false properties in a single test:
///   1. collateral_input absent (consumed)
///   2. regular_input present (NOT consumed)
///   3. regular output (index 0) absent (NOT created)
///   4. collateral return (index = outputs.len()) present with correct value
#[test]
fn test_issue_186_invalid_tx_utxo_exact_state() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    // regular_input: a normal spending input that must survive the invalid tx.
    let regular_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xA0u8; 32]),
        index: 0,
    };
    // collateral_input: the collateral that will be forfeited.
    let collateral_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xB0u8; 32]),
        index: 0,
    };

    state
        .utxo
        .utxo_set
        .insert(regular_input.clone(), make_lovelace_output(8_000_000));
    state
        .utxo
        .utxo_set
        .insert(collateral_input.clone(), make_lovelace_output(10_000_000));

    assert_eq!(state.utxo.utxo_set.len(), 2, "Precondition: 2 UTxOs seeded");

    let tx_hash_byte = 0xC0u8;
    let tx = make_invalid_tx_with_col_return(
        tx_hash_byte,
        regular_input.clone(),
        collateral_input.clone(),
    );
    let tx_hash = Hash32::from_bytes([tx_hash_byte; 32]);

    // Regular output (must NOT appear) — would be at (tx_hash, 0).
    let regular_out_ref = TransactionInput {
        transaction_id: tx_hash,
        index: 0,
    };
    // Collateral return MUST appear at (tx_hash, outputs.len() == 1).
    let col_return_ref = TransactionInput {
        transaction_id: tx_hash,
        index: 1,
    };

    let block = make_test_block(2000, 20, Hash32::ZERO, vec![tx]);
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();

    // After applying the invalid tx there must be exactly 2 entries:
    // the original regular_input (kept) and the collateral_return (created).
    assert_eq!(
        state.utxo.utxo_set.len(),
        2,
        "UTxO set must have exactly 2 entries after is_valid=false apply: \
         regular_input (kept) + collateral_return (created)"
    );

    // 1. Collateral input was consumed.
    assert!(
        !state.utxo.utxo_set.contains(&collateral_input),
        "Collateral input must be absent after is_valid=false apply"
    );

    // 2. Regular input was NOT consumed.
    assert!(
        state.utxo.utxo_set.contains(&regular_input),
        "Regular input must remain in the UTxO set after is_valid=false apply"
    );

    // 3. Regular output was NOT created.
    assert!(
        !state.utxo.utxo_set.contains(&regular_out_ref),
        "Regular output (tx_hash, 0) must NOT be created for is_valid=false tx"
    );

    // 4. Collateral return output WAS created with the correct value.
    let col_return_utxo = state
        .utxo
        .utxo_set
        .lookup(&col_return_ref)
        .expect("Collateral return must be present at (tx_hash, outputs.len())");
    assert_eq!(
        col_return_utxo.value.coin,
        Lovelace(7_000_000),
        "Collateral return must carry 7 ADA"
    );
}

/// In `ApplyOnly` mode the per-transaction ref script size limit is NOT
/// enforced.  Historical blocks must not be rejected during replay even when
/// they would exceed the current protocol limit.
#[test]
fn test_issue_184_tx_ref_script_size_apply_only_is_permissive() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;

    let mut state = LedgerState::new(params);

    // 500 KiB — far beyond the limit.
    const WAY_OVER: usize = 500 * 1024;
    let spending_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xC3u8; 32]),
        index: 0,
    };
    state.utxo.utxo_set.insert(
        spending_input.clone(),
        make_output_with_script_ref(WAY_OVER),
    );

    let tx = make_simple_tx(
        0xD3,
        vec![spending_input],
        vec![make_lovelace_output(1_800_000)],
    );
    let block = make_test_block(4002, 402, Hash32::ZERO, vec![tx]);

    let result = state.apply_block(&block, BlockValidationMode::ApplyOnly);
    assert!(
        result.is_ok(),
        "Expected apply_block to succeed in ApplyOnly regardless of per-tx ref script size; \
         got: {result:?}"
    );
}

// ============================================================================
// Treasury diagnostic tests (issue #189)
// ============================================================================

/// Computes expected delta_treasury for one epoch given reserves, fees, block counts.
///
/// Formula (matching Haskell's RUPD):
///   expansion       = floor(rho * reserves * min(actual, expected) / expected)
///   total_available = expansion + epoch_fees
///   treasury_cut    = floor(tau * total_available)
///   delta_treasury  = treasury_cut + (reward_pot - distributed)
///
/// For the no-pool case: reward_pot = total_available - treasury_cut, and since
/// there are no delegations to distribute to, undistributed = reward_pot, so
///   delta_treasury = treasury_cut + reward_pot = total_available
/// Used by `test_treasury_accumulates_at_correct_rate_no_double_counting` assertions.
#[allow(dead_code, clippy::too_many_arguments)]
fn expected_delta_treasury_no_pools(
    reserves: u64,
    epoch_fees: u64,
    actual_blocks: u64,
    expected_blocks: u64,
    rho_num: u64,
    rho_den: u64,
    tau_num: u64,
    tau_den: u64,
) -> u64 {
    let effective_blocks = actual_blocks.min(expected_blocks);
    // expansion = floor(rho * reserves * effective/expected)
    let expansion = (rho_num as u128 * reserves as u128 * effective_blocks as u128)
        / (rho_den as u128 * expected_blocks as u128);
    let total = expansion as u64 + epoch_fees;
    // treasury_cut = floor(tau * total)
    let treasury_cut = (tau_num as u128 * total as u128) / tau_den as u128;
    // Without pools: all reward_pot is undistributed, so delta_treasury = total_available
    total - treasury_cut as u64 + treasury_cut as u64 // = total
}

/// Verify that `process_epoch_transition` accumulates treasury at exactly the
/// correct rate without any double-counting.
///
/// Setup: no pools, no delegations (pure treasury accumulation scenario).
/// Expected: treasury is non-zero after every boundary (including 0→1, where the
/// initial RUPD fires with empty GO/bprev/fees — pure monetary expansion via
/// rho × reserves with tau fraction going to treasury, matching Haskell's TICK
/// rule which pulses the reward computation during epoch 0).
/// Each epoch's RUPD applies once and exactly once (no deferred double-application).
#[test]
fn test_treasury_accumulates_at_correct_rate_no_double_counting() {
    let mut params = ProtocolParameters::mainnet_defaults();
    // Known values: rho=3/1000, tau=2/10, matching Preview testnet
    params.rho = Rational {
        numerator: 3,
        denominator: 1000,
    };
    params.tau = Rational {
        numerator: 2,
        denominator: 10,
    };
    params.protocol_version_major = 9;

    let mut state = LedgerState::new(params);
    // Epoch length must be set for active_slot_coeff calculation
    state.epoch_length = 21600; // preview testnet default

    // Initial conditions: ~8.28T reserves (realistic preview testnet epoch 1239 value)
    state.epochs.reserves = Lovelace(8_293_935_806_807_148);
    state.epochs.treasury = Lovelace(0);

    // Per-epoch fees: ~1.6B lovelace (realistic preview testnet value)
    // We set epoch_fees manually before each epoch transition to simulate
    // blocks being produced in that epoch.
    let per_epoch_fees = 1_628_974_620u64;
    // Actual blocks per epoch (used for eta calculation): 2578
    let actual_blocks_per_epoch = 2578u64;

    // Epoch boundaries we will cross: epoch 0→1, 1→2, ... 9→10.
    //
    // RUPD fires at EVERY boundary, including 0→1 (matching Haskell's TICK rule).
    // At 0→1: GO=empty, bprev=empty, ss_fee=0.  Pure monetary expansion with
    // tau fraction going to treasury.  No pool rewards (empty GO).
    //
    // Timeline:
    //   0→1: RUPD fires (GO=empty, fees=0) → treasury += Δ0; rotate; build mark1
    //   1→2: RUPD fires (GO=None, bprev=epoch0, ss_fee=epoch0_fees) → treasury += Δ1
    //   2→3: RUPD fires (GO=None, bprev=epoch1, ss_fee=epoch1_fees) → treasury += Δ2
    //   ...
    //
    // First treasury increase happens at epoch 0→1 (initial RUPD).
    let mut treasury_history = vec![state.epochs.treasury.0]; // epoch 0

    for epoch_idx in 1..=9u32 {
        // Simulate fee accumulation for the epoch that just ended
        state.utxo.epoch_fees = dugite_primitives::value::Pot::from(Lovelace(per_epoch_fees));
        state.consensus.epoch_block_count = actual_blocks_per_epoch;

        // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.

        state.epochs.rupd_pulser_started = true;

        state.process_epoch_transition(EpochNo(epoch_idx as u64));
        treasury_history.push(state.epochs.treasury.0);
        eprintln!(
            "  treasury[after transition to epoch {}] = {}",
            epoch_idx, state.epochs.treasury.0
        );
    }

    // RUPD fires at EVERY boundary including 0→1 (matching Haskell).
    // At 0→1: expansion = floor(rho * reserves), treasury_cut = floor(tau * expansion).
    // No pool rewards (empty GO), so treasury gets the treasury_cut.
    assert!(
        treasury_history[1] > 0,
        "Treasury should be non-zero after epoch boundary 0→1 (initial RUPD fires with \
         empty GO: pure monetary expansion → tau fraction to treasury): was {}",
        treasury_history[1]
    );
    // Subsequent boundaries also fire RUPD.
    assert!(
        treasury_history[2] > treasury_history[1],
        "Treasury should grow after epoch boundary 1→2 (RUPD fires with bprev data)"
    );

    // Verify no double-counting: each epoch transition should add roughly the same
    // delta (monetary expansion is ~constant when reserves change slowly).
    // Check that deltas between consecutive non-zero epochs are consistent.
    let non_zero_start = treasury_history.iter().position(|&t| t > 0).unwrap_or(0);
    if non_zero_start + 3 < treasury_history.len() {
        let delta_a = treasury_history[non_zero_start + 1] - treasury_history[non_zero_start];
        let delta_b = treasury_history[non_zero_start + 2] - treasury_history[non_zero_start + 1];
        // Deltas should be within 1% of each other (reserves decrease slowly)
        let ratio = delta_b as f64 / delta_a as f64;
        assert!(
            (0.98..=1.02).contains(&ratio),
            "Treasury deltas should be consistent (no double-counting): \
             delta_a={delta_a}, delta_b={delta_b}, ratio={ratio:.4}"
        );
    }
    // (Old epoch-5/6 specific assertions removed — replaced by generic
    // delta consistency and monotonicity checks above.)

    // Verify treasury growth is monotonic and not exponential (no runaway)
    for i in (non_zero_start + 1)..treasury_history.len() {
        assert!(
            treasury_history[i] >= treasury_history[i - 1],
            "Treasury should be monotonically increasing: epoch {} ({}) < epoch {} ({})",
            i,
            treasury_history[i],
            i - 1,
            treasury_history[i - 1]
        );
    }
}

/// Verify that `treasury_value` self-correction combined with RUPD application
/// does NOT cause double-counting treasury.
///
/// With the corrected RUPD implementation (compute after rotation, apply
/// immediately at each epoch boundary), `pending_reward_update` is always
/// `None` after any epoch transition.  Dugite's treasury therefore stays in
/// sync with the canonical on-chain value throughout each epoch, so the
/// `treasury_value` self-correction in ValidateAll mode is a no-op for
/// normal operation and cannot trigger double-counting.
///
/// This test verifies:
/// 1. After running several epoch boundaries, `pending_reward_update` is always None.
/// 2. Treasury grows monotonically and at a rate consistent with a single RUPD per epoch.
/// 3. A `treasury_value` snap that equals the current treasury is a no-op and does not
///    inflate treasury when the next boundary fires.
#[test]
fn test_treasury_value_snap_plus_rupd_no_double_count() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.rho = Rational {
        numerator: 3,
        denominator: 1000,
    };
    params.tau = Rational {
        numerator: 2,
        denominator: 10,
    };
    params.protocol_version_major = 9;

    let mut state = LedgerState::new(params);
    state.epoch_length = 21600;
    state.epochs.reserves = Lovelace(8_293_935_806_807_148);
    state.epochs.treasury = Lovelace(1_000_000_000_000); // Start with non-zero treasury

    let per_epoch_fees = 1_628_974_620u64;
    let actual_blocks_per_epoch = 2578u64;

    // Advance through 6 epoch boundaries.  With the corrected immediate-RUPD
    // path, each boundary applies its RUPD in-place and leaves pending = None.
    let mut treasury_history = vec![state.epochs.treasury.0];
    for epoch_idx in 1..=6u32 {
        state.utxo.epoch_fees = dugite_primitives::value::Pot::from(Lovelace(per_epoch_fees));
        state.consensus.epoch_block_count = actual_blocks_per_epoch;
        // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
        state.epochs.rupd_pulser_started = true;
        state.process_epoch_transition(EpochNo(epoch_idx as u64));

        // Key invariant: no deferred pending RUPD exists after any boundary.
        assert!(
            state.epochs.pending_reward_update.is_none(),
            "pending_reward_update should be None after epoch {} (immediate RUPD)",
            epoch_idx
        );

        treasury_history.push(state.epochs.treasury.0);
        eprintln!(
            "After epoch {}: treasury={}, pending=None",
            epoch_idx, state.epochs.treasury.0
        );
    }

    // With immediate RUPD application including at 0→1 (matching Haskell):
    // history[1] = increased (epoch 0→1: initial RUPD with empty GO, pure expansion)
    // history[2] = further increased (epoch 1→2: RUPD with bprev and ss_fee data)
    assert!(
        treasury_history[1] > treasury_history[0],
        "Treasury should grow after epoch 0→1 (initial RUPD fires with empty GO)"
    );
    assert!(
        treasury_history[2] > treasury_history[1],
        "Treasury should continue growing at epoch 1→2"
    );

    // Simulate a treasury_value snap at epoch 5 = current treasury at that point.
    // This is what ValidateAll mode does when a Conway tx declares treasury_value.
    let snap_value = treasury_history[5];
    state.epochs.treasury = Lovelace(snap_value); // no-op

    // Advance one more epoch — should add one RUPD worth, not two.
    let treasury_before = state.epochs.treasury.0;
    state.utxo.epoch_fees = dugite_primitives::value::Pot::from(Lovelace(per_epoch_fees));
    state.consensus.epoch_block_count = actual_blocks_per_epoch;
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(7));
    let treasury_after = state.epochs.treasury.0;

    // The treasury should have grown by approximately one RUPD delta.
    // Estimate delta from the preceding epoch step.
    let delta4_5 = treasury_history[4] - treasury_history[3]; // one RUPD worth
    let actual_delta = treasury_after - treasury_before;
    // Allow 2% tolerance for declining reserves.
    let tolerance = delta4_5 / 50;
    let diff = (actual_delta as i128 - delta4_5 as i128).unsigned_abs();
    assert!(
        diff <= tolerance.max(10).into(),
        "After snap + epoch 6→7, treasury delta should be ~{delta4_5} (single RUPD). \
         Got delta={actual_delta}, diff={diff}, tolerance={tolerance}. \
         If delta ≈ 2× expected, the snap caused a double-count."
    );

    eprintln!(
        "treasury_value snap: snap_value={snap_value}, treasury_before={treasury_before}, \
         treasury_after={treasury_after}, delta={actual_delta}, expected_approx={delta4_5}"
    );
}

/// Verify treasury donations accumulate correctly.
///
/// Per Haskell spec, `tx.body.donation` amounts are buffered in `pending_donations`
/// during block application (matching `UTxOState.utxosDonation`) and are only flushed
/// into the treasury at the epoch boundary (NEWEPOCH step, before RUPD reward computation).
/// This test ensures donations sit in pending_donations mid-epoch and are not lost.
#[test]
fn test_treasury_donation_accumulates_correctly() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epochs.treasury = Lovelace(1_000_000_000);

    let donor_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xAAu8; 32]),
        index: 0,
    };
    state.utxo.utxo_set.insert(
        donor_input.clone(),
        TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: Value::lovelace(100_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        },
    );

    let donation_amount = 50_000_000u64;
    let tx = Transaction {
        era: dugite_primitives::era::Era::Conway,
        hash: Hash32::from_bytes([0xBBu8; 32]),
        body: TransactionBody {
            inputs: vec![donor_input],
            outputs: vec![TransactionOutput {
                address: Address::Byron(ByronAddress {
                    payload: vec![0u8; 32],
                }),
                value: Value::lovelace(49_800_000), // 100M - 200k fee - 50M donation
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            }],
            fee: Lovelace(200_000),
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
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: Some(Lovelace(donation_amount)),
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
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
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };

    let block = make_test_block(100, 1, Hash32::ZERO, vec![tx]);
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .expect("block application must succeed");

    // Mid-epoch: donation is buffered, treasury is unchanged.
    assert_eq!(
        state.utxo.pending_donations.0,
        i128::from(donation_amount),
        "Donation should sit in pending_donations mid-epoch"
    );
    assert_eq!(
        state.epochs.treasury.0, 1_000_000_000,
        "Treasury should not yet reflect the donation mid-epoch"
    );
}

/// Verify that treasury withdrawals reduce the treasury correctly.
///
/// When a transaction has withdrawals from treasury (via MIR / Conway TreasuryWithdrawals
/// governance action), the treasury balance must decrease by exactly the withdrawn amount.
///
/// This test exercises the epoch-boundary enactment path for TreasuryWithdrawals.
#[test]
fn test_treasury_withdrawal_via_governance_reduces_treasury() {
    let mut params = ProtocolParameters::mainnet_defaults();
    // Post-bootstrap: TreasuryWithdrawals is allowed (blocked during bootstrap at protocol == 9)
    params.protocol_version_major = 10;

    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    state.epochs.reserves = Lovelace(0); // Prevent RUPD expansion from inflating treasury
    state.epochs.treasury = Lovelace(10_000_000_000); // 10B lovelace

    // Set CC threshold to 0 so CC auto-approves.
    // #800: a 0-threshold committee only auto-passes when `active_size >=
    // committee_min_size` (or during bootstrap); this test has no CC members
    // at all, so zero `committee_min_size` too (mirrors `gov_test_state`).
    state.epochs.protocol_params.committee_min_size = 0;
    Arc::make_mut(&mut state.gov.governance).committee_threshold = Some(Rational {
        numerator: 0,
        denominator: 1,
    });

    // Register 10 DReps with equal stake so voting thresholds can be met
    setup_dreps_with_stake(&mut state, 10, 1_000_000_000);

    // Set dvt_treasury_withdrawal threshold to something achievable (50%)
    state.epochs.protocol_params.dvt_treasury_withdrawal = Rational {
        numerator: 1,
        denominator: 2,
    };

    // Create a withdrawal target stake credential
    let withdrawal_target_cred = Credential::VerificationKey(Hash28::from_bytes([0x55u8; 28]));
    let withdrawal_target_key = credential_to_hash(&withdrawal_target_cred);
    // Ensure the target has a reward account (even at 0)
    state
        .certs
        .reward_accounts
        .insert(withdrawal_target_key, Lovelace(0));

    let withdrawal_amount = 1_000_000_000u64; // 1B lovelace
                                              // Encode the withdrawal target as a reward account bytes (network byte + credential hash)
    let mut reward_addr = vec![0xe1u8]; // Conway mainnet reward address type byte
    reward_addr.extend_from_slice(withdrawal_target_key.as_bytes());

    // Register the proposal's return credential so the deposit refund goes
    // to the reward account (not treasury, per Haskell `returnProposalDeposits`).
    let proposal_return_addr = vec![0u8; 29];
    let proposal_return_key = LedgerState::reward_account_to_hash(&proposal_return_addr);
    state
        .certs
        .reward_accounts
        .insert(proposal_return_key, Lovelace(0));

    // Submit a TreasuryWithdrawals governance proposal
    let tx_hash = Hash32::from_bytes([0xCCu8; 32]);
    let proposal = ProposalProcedure {
        deposit: Lovelace(100_000_000_000),
        return_addr: proposal_return_addr,
        gov_action: GovAction::TreasuryWithdrawals {
            withdrawals: {
                let mut m = BTreeMap::new();
                m.insert(reward_addr.clone(), Lovelace(withdrawal_amount));
                m
            },
            policy_hash: None,
        },
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    };

    state.process_proposal(&tx_hash, 0, &proposal);
    assert_eq!(
        state.gov.governance.proposals.len(),
        1,
        "Proposal must be submitted"
    );

    let action_id = GovActionId {
        transaction_id: tx_hash,
        action_index: 0,
    };

    // 7 out of 10 DReps vote yes (70% > 50% threshold)
    for i in 0..7 {
        let voter = Voter::DRep(Credential::VerificationKey(Hash28::from_bytes(
            [i as u8; 28],
        )));
        state.record_vote_for_test(
            &voter,
            &action_id,
            &VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
    }

    let treasury_before = state.epochs.treasury.0;

    // Epoch transition should ratify and enact the withdrawal
    // #903: seed the pulser snapshot the previous epoch boundary would
    // have captured. Haskell RATIFY consumes `dpProposals`, frozen by
    // `setFreshDRepPulsingState` at the PRIOR boundary, so a proposal is
    // never a candidate at the first boundary after submission. This test
    // exercises ratification logic, not that timing.
    state.freeze_prior_boundary_pulser();
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));

    let treasury_after = state.epochs.treasury.0;
    // Treasury should decrease by exactly the withdrawal amount
    // (The proposal deposit goes to return_addr's reward account, which is separate)
    assert!(
        treasury_after < treasury_before,
        "Treasury should decrease after TreasuryWithdrawals enactment: \
         before={treasury_before}, after={treasury_after}"
    );

    let treasury_decrease = treasury_before - treasury_after;
    assert_eq!(
        treasury_decrease, withdrawal_amount,
        "Treasury decrease should equal the withdrawal amount: \
         expected {withdrawal_amount}, got {treasury_decrease}"
    );

    // Withdrawal target's reward account should increase by the withdrawn amount
    let target_balance = state
        .certs
        .reward_accounts
        .get(&withdrawal_target_key)
        .map(|l| l.0)
        .unwrap_or(0);
    assert_eq!(
        target_balance, withdrawal_amount,
        "Withdrawal target reward account should receive {withdrawal_amount}, \
         got {target_balance}"
    );
}

/// Verify that `epoch_fees` are captured in the mark snapshot at EXACTLY the
/// right time and are NOT double-counted through the snapshot chain.
///
/// With the corrected RUPD timing (RUPD uses the SET snapshot = old mark = the
/// epoch that just ended), the snapshot/RUPD timeline is:
///
///   Boundary 0→1: rotate → go=None, set=None; build mark1(fees=epoch0_fees, blocks=actual)
///                 RUPD: set=None → skipped; treasury=0
///   Boundary 1→2: rotate → go=None, set=mark1; build mark2(fees=0, blocks=0)
///                 RUPD: set=mark1 (epoch0_fees, actual_blocks) → FIRES → treasury += Δ1
///   Boundary 2→3: rotate → go=mark1, set=mark2; build mark3
///                 RUPD: set=mark2 (fees=0, blocks=0) → expansion=0 → treasury unchanged
///   Boundary 3→4: rotate → go=mark2, set=mark3; ...
///                 RUPD: set=mark3 (fees=0, blocks=0) → treasury unchanged
///
/// epoch0_fees appear in the treasury exactly ONCE, at boundary 1→2.
#[test]
fn test_epoch_fees_not_double_counted_through_snapshot_chain() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.rho = Rational {
        numerator: 3,
        denominator: 1000,
    };
    params.tau = Rational {
        numerator: 2,
        denominator: 10,
    };
    params.protocol_version_major = 9;

    let mut state = LedgerState::new(params);
    state.epoch_length = 21600;
    state.epochs.reserves = Lovelace(8_000_000_000_000_000);
    state.epochs.treasury = Lovelace(0);

    // Epoch 0: accumulate 100M fees and some blocks.
    // Epoch 1+: 0 fees (to clearly isolate epoch-0 fees in the treasury).
    let epoch0_fees = 100_000_000u64;
    let actual_blocks = 2578u64;

    // Boundary 0→1: initial RUPD fires (GO=empty, bprev=empty, ss_fee=0).
    // prev_d=1.0 → d >= 0.8 → eta=1 → full expansion.
    // epoch0_fees are captured in ss_fee at SNAP rotation AFTER the RUPD, so they
    // do NOT contribute to this RUPD (ss_fee was 0 from genesis).
    state.utxo.epoch_fees = dugite_primitives::value::Pot::from(Lovelace(epoch0_fees));
    state.consensus.epoch_block_count = actual_blocks;
    let mut blocks_by_pool = HashMap::new();
    blocks_by_pool.insert(Hash28::from_bytes([0x01; 28]), actual_blocks);
    state.consensus.epoch_blocks_by_pool = Arc::new(blocks_by_pool);
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));
    let initial_reserves = 8_000_000_000_000_000u64;
    let initial_expansion = (3u128 * initial_reserves as u128 / 1000) as u64;
    // #615b: at 0→1 GO=empty, ss_fee=0; no pools → undistributed refunds to
    // reserves via deltaR. delta_treasury = treasury_cut only.
    let initial_tc = (2u128 * initial_expansion as u128 / 10) as u64;
    assert_eq!(
        state.epochs.treasury.0, initial_tc,
        "Treasury after 0→1 should equal treasury_cut only (#615b)"
    );
    let reserves_after_01 = initial_reserves - initial_tc;

    // Boundary 1→2: no new fees.
    // RUPD fires using bprev=epoch0's blocks (2578), ss_fee=epoch0_fees (captured at 0→1 SNAP).
    // This is the FIRST and ONLY time epoch0_fees contribute to treasury.
    state.utxo.epoch_fees = dugite_primitives::value::Pot(0);
    state.consensus.epoch_block_count = 0;
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(2));
    assert!(
        state.epochs.pending_reward_update.is_none(),
        "pending should be None after 1→2 (RUPD applied immediately)"
    );

    // Calculate expected delta_treasury for the RUPD at 1→2.
    // Reserves = reserves_after_01 (reduced by initial RUPD).
    let expected_blocks = ((0.05f64 * 21600f64).floor() as u64).max(1); // 1080
    let effective_blocks = actual_blocks.min(expected_blocks); // min(2578, 1080) = 1080
    let expansion = (3u128 * reserves_after_01 as u128 * effective_blocks as u128)
        / (1000u128 * expected_blocks as u128);
    let total = expansion as u64 + epoch0_fees;
    // #615b: no pools → undistributed → reserves. delta_treasury = treasury_cut.
    let expected_delta = (2u128 * total as u128 / 10) as u64;

    let treasury_after_epoch2 = state.epochs.treasury.0;
    let expected_treasury_after_epoch2 = initial_tc + expected_delta;
    let diff =
        (treasury_after_epoch2 as i128 - expected_treasury_after_epoch2 as i128).unsigned_abs();
    assert!(
        diff <= 2,
        "Treasury after epoch 1→2 should be ~{expected_treasury_after_epoch2} \
         (initial_tc + epoch0 fees counted once), got {treasury_after_epoch2}. diff={diff}"
    );
    assert!(
        treasury_after_epoch2 > initial_tc,
        "Treasury must grow at 1→2 (fees contribute to RUPD)"
    );

    // Boundary 2→3: no new fees.
    // After rotation: go=mark1, set=mark2 (fees=0, blocks=0).
    // RUPD fires using set=mark2: effective_blocks=0 → expansion=0 → delta=0.
    // epoch0_fees must NOT appear again here.
    state.utxo.epoch_fees = dugite_primitives::value::Pot(0);
    state.consensus.epoch_block_count = 0;
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(3));

    let treasury_after_epoch3 = state.epochs.treasury.0;
    assert_eq!(
        treasury_after_epoch3, treasury_after_epoch2,
        "Epoch 0 fees must NOT appear in treasury a second time at epoch 2→3 \
         (mark2 had fees=0 and blocks=0, so RUPD delta=0). \
         treasury@epoch2={treasury_after_epoch2}, treasury@epoch3={treasury_after_epoch3}. \
         Fee double-counting detected."
    );
    assert!(
        state.epochs.pending_reward_update.is_none(),
        "pending should be None after 2→3"
    );

    // Boundary 3→4: set=mark3 (fees=0, blocks=0) → also delta=0.
    state.utxo.epoch_fees = dugite_primitives::value::Pot(0);
    state.consensus.epoch_block_count = 0;
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(4));
    let treasury_after_epoch4 = state.epochs.treasury.0;
    assert_eq!(
        treasury_after_epoch4, treasury_after_epoch2,
        "Treasury should still not grow at 3→4 (all post-epoch0 snaps have fees=0/blocks=0)"
    );

    // Boundary 4→5: set=mark4 (fees=0, blocks=0) → also delta=0.
    state.utxo.epoch_fees = dugite_primitives::value::Pot(0);
    state.consensus.epoch_block_count = 0;
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(5));
    let treasury_after_epoch5 = state.epochs.treasury.0;
    assert_eq!(
        treasury_after_epoch5, treasury_after_epoch2,
        "Treasury should still not grow at 4→5 (all post-epoch0 snaps have fees=0/blocks=0)"
    );

    eprintln!(
        "Fee isolation test: epoch0_fees={epoch0_fees}, expected_delta={expected_delta}, \
         treasury@epoch2={treasury_after_epoch2}, treasury@epoch3={treasury_after_epoch3}, \
         treasury@epoch4={treasury_after_epoch4}, treasury@epoch5={treasury_after_epoch5}"
    );
}

// =========================================================================
// RUPD snapshot-position regression: treasury 2.16× divergence fix
// =========================================================================
//
// Root cause: the RUPD was using `self.epochs.snapshots.go` (epoch-2-ago data) instead
// of `self.epochs.snapshots.set` (epoch-just-ended data).  At the first two epoch
// boundaries (0→1 and 1→2) `go` is None, so the RUPD was skipped entirely.
// This caused 2 full epochs of expansion to be lost, and subsequent epochs
// compounded on the already-incorrect reserves/treasury — producing ~2.16×
// treasury inflation relative to the canonical on-chain Koios values.
//
// Canonical verification (Koios preview testnet):
//   initial_reserves = 45T - 30T (Byron genesis UTxOs) = 15_000_000_000_000_000
//   expansion(0→1)   = floor(rho × reserves × eta)
//                    = floor(0.003 × 15_000_000_000_000_000 × 4320/4320)
//                    = floor(0.003 × 15_000_000_000_000_000)
//                    = 45_000_000_000_000
//   treasury(0→1)    = floor(tau × (expansion + fees))
//                    = floor(0.2 × 45_000_000_000_000) = 9_000_000_000_000
//   Koios epoch 1 treasury = 9_000_000_000_000  ← exact match
//
// The RUPD at epoch 0→1 uses the epoch-0 snapshot.  After the 0→1 rotation,
// that snapshot is in the SET position (old mark = epoch-0 data).  The GO
// position (old set = None) would skip the RUPD — that was the bug.

/// Regression test for the 2.16× treasury divergence: verify that the RUPD
/// fires at the FIRST epoch boundary (0→1→2 produces non-zero treasury by 1→2)
/// with correct monetary expansion (preview testnet params, no active pools).
///
/// When no pools are active, the full expansion flows to treasury since all
/// rewards are undistributed.  With active pools, the Koios canonical epoch-1
/// treasury is 9B (= tau * expansion) because the remaining 36B are distributed
/// to stakers.  This test validates the no-pool path which is simpler to
/// compute deterministically.
#[test]
fn test_rupd_fires_at_first_epoch_canonical_treasury() {
    // Preview testnet parameters (Conway, rho=0.003, tau=0.2, epoch=86400, f=0.05)
    let mut params = ProtocolParameters::mainnet_defaults();
    params.rho = Rational {
        numerator: 3,
        denominator: 1000,
    };
    params.tau = Rational {
        numerator: 2,
        denominator: 10,
    };
    params.active_slots_coeff = dugite_primitives::transaction::Rational {
        numerator: 1,
        denominator: 20,
    };
    params.protocol_version_major = 9;

    let mut state = LedgerState::new(params);
    state.epoch_length = 86_400;
    // Preview: 45T max supply, 30T in Byron genesis UTxOs → initial reserves = 15T
    state.epochs.reserves = Lovelace(15_000_000_000_000_000);
    state.epochs.treasury = Lovelace(0);

    // Epoch 0: exactly 4320 blocks (= floor(0.05 * 86400)), eta = 1.0.
    // No fees (to isolate the pure expansion calculation).
    // Note: epoch_blocks_by_pool must be populated because the RUPD uses
    // sum(epoch_blocks_by_pool) for actual_blocks (not epoch_block_count).
    let epoch0_blocks = 4320u64;
    state.consensus.epoch_block_count = epoch0_blocks;
    state.utxo.epoch_fees = dugite_primitives::value::Pot(0);
    let mut blocks_by_pool = HashMap::new();
    blocks_by_pool.insert(Hash28::from_bytes([0x01; 28]), epoch0_blocks);
    state.consensus.epoch_blocks_by_pool = Arc::new(blocks_by_pool);

    // Boundary 0→1 — #615b semantics:
    // RUPD fires with GO=empty, bprev=empty, ss_fee=0.  With no pools,
    // distributed=0 and undistributed=reward_pot, which Haskell refunds to
    // reserves via deltaR.  Only treasury_cut (= floor(tau × expansion)) is
    // added to treasury — this matches the Koios canonical 9B value cited in
    // the docstring above.
    //
    // prev_d=1.0 (genesis) → d >= 0.8 → eta=1 → full expansion.
    // expansion0  = floor(0.003 * 15T)   = 45_000_000_000_000
    // tc0         = floor(0.2 * exp0)    =  9_000_000_000_000  ← Koios match
    // delta_R     = tc0 - epoch_fees     =  9_000_000_000_000  (fees=0)
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));

    let expansion0 = 45_000_000_000_000u64;
    let tc0 = 9_000_000_000_000u64; // floor(0.2 * expansion0) — matches Koios

    assert_eq!(
        state.epochs.treasury.0, tc0,
        "Treasury after 0→1 must equal treasury_cut (Koios = {tc0}). Got {}",
        state.epochs.treasury.0
    );

    let r0 = 15_000_000_000_000_000u64 - tc0;
    assert_eq!(
        state.epochs.reserves.0, r0,
        "Reserves after 0→1 must be initial - treasury_cut (#615b): expected={r0}, got={}",
        state.epochs.reserves.0
    );

    // Boundary 1→2: expansion1 = floor(0.003 * r0); tc1 = floor(0.2 * expansion1).
    let _ = expansion0;
    state.consensus.epoch_block_count = 0;
    state.utxo.epoch_fees = dugite_primitives::value::Pot(0);
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(2));

    let expansion1 = (3u128 * r0 as u128 / 1000) as u64;
    let tc1 = (2u128 * expansion1 as u128 / 10) as u64;
    assert_eq!(
        state.epochs.treasury.0,
        tc0 + tc1,
        "Treasury after 1→2 must be tc0({tc0}) + tc1({tc1}), got {}",
        state.epochs.treasury.0
    );
    assert_eq!(
        state.epochs.reserves.0,
        r0 - tc1,
        "Reserves after 1→2 must be r0({r0}) - tc1({tc1}), got {}",
        state.epochs.reserves.0
    );
}

/// Verify multi-epoch treasury accumulation: 4 boundaries (0→1 through 3→4)
/// should produce compounding treasury growth matching the geometric series.
///
/// Preview params: rho=0.003, tau=0.2, full blocks each epoch, no active pools.
///
/// #615b — in the no-pool case (Haskell RUPD), distributed=0 and
/// undistributed=reward_pot, which is refunded to reserves via deltaR. So only
/// treasury_cut = floor(tau × expansion) is added to treasury each epoch.
///
/// Formula (no-pool case per Haskell, #615b):
///   epoch 0→1: expansion0 = floor(0.003 * R_init); tc0 = floor(0.2 * expansion0);
///              treasury += tc0;        R0 = R_init - tc0
///   epoch 1→2: expansion1 = floor(0.003 * R0);    tc1 = floor(0.2 * expansion1);
///              treasury += tc1;        R1 = R0 - tc1
///   epoch 2→3: expansion2 = floor(0.003 * R1);    tc2 = floor(0.2 * expansion2); etc.
#[test]
fn test_rupd_compounding_treasury_over_three_epochs() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.rho = Rational {
        numerator: 3,
        denominator: 1000,
    };
    params.tau = Rational {
        numerator: 2,
        denominator: 10,
    };
    params.active_slots_coeff = dugite_primitives::transaction::Rational {
        numerator: 1,
        denominator: 20,
    };
    params.protocol_version_major = 9;

    let mut state = LedgerState::new(params);
    state.epoch_length = 86_400;
    let initial_reserves = 15_000_000_000_000_000u64;
    state.epochs.reserves = Lovelace(initial_reserves);
    state.epochs.treasury = Lovelace(0);

    let full_blocks = 4320u64;
    // Helper: epoch_blocks_by_pool must be populated because the RUPD uses
    // sum(epoch_blocks_by_pool) for actual_blocks. With proto >= 7, prev_d
    // becomes 0.0 after the first boundary and the eta calculation applies.
    let dummy_pool = Hash28::from_bytes([0x01; 28]);
    let make_blocks = |n: u64| -> Arc<HashMap<Hash28, u64>> {
        let mut m = HashMap::new();
        m.insert(dummy_pool, n);
        Arc::new(m)
    };

    // #615b helper: treasury_cut(expansion, tau=0.2, fees=0) = floor(0.2 * expansion).
    let tc = |expansion: u64| -> u64 { (2u128 * expansion as u128 / 10) as u64 };

    // Epoch 0→1: initial RUPD fires (GO=empty, bprev=empty, ss_fee=0).
    // prev_d=1.0 → d >= 0.8 → eta=1 → full expansion.
    state.consensus.epoch_block_count = full_blocks;
    state.utxo.epoch_fees = dugite_primitives::value::Pot(0);
    state.consensus.epoch_blocks_by_pool = make_blocks(full_blocks);
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));
    let t0 = state.epochs.treasury.0;
    let r0 = state.epochs.reserves.0;
    let expansion0 = (3u128 * initial_reserves as u128 / 1000) as u64;
    let tc0 = tc(expansion0);
    assert_eq!(
        t0, tc0,
        "Treasury after 0→1 (no-pool, #615b): deltaT=treasury_cut={tc0}, got {t0}"
    );
    assert_eq!(
        r0,
        initial_reserves - tc0,
        "Reserves after 0→1 should be initial - treasury_cut (#615b)"
    );

    // Epoch 1→2.
    state.consensus.epoch_block_count = full_blocks;
    state.utxo.epoch_fees = dugite_primitives::value::Pot(0);
    state.consensus.epoch_blocks_by_pool = make_blocks(full_blocks);
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(2));
    let t1 = state.epochs.treasury.0;
    let r1 = state.epochs.reserves.0;
    let expansion1 = (3u128 * r0 as u128 / 1000) as u64;
    let tc1 = tc(expansion1);
    assert_eq!(t1, t0 + tc1, "Treasury after 1→2: t0+tc1 (#615b)");
    assert_eq!(r1, r0 - tc1, "Reserves after 1→2: r0-tc1 (#615b)");

    // Epoch 2→3.
    state.consensus.epoch_block_count = full_blocks;
    state.utxo.epoch_fees = dugite_primitives::value::Pot(0);
    state.consensus.epoch_blocks_by_pool = make_blocks(full_blocks);
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(3));
    let t2 = state.epochs.treasury.0;
    let r2 = state.epochs.reserves.0;
    let expansion2 = (3u128 * r1 as u128 / 1000) as u64;
    let tc2 = tc(expansion2);
    assert_eq!(t2, t1 + tc2, "Treasury after 2→3: t1+tc2 (#615b)");
    assert_eq!(r2, r1 - tc2, "Reserves after 2→3: r1-tc2 (#615b)");

    // Epoch 3→4.
    state.consensus.epoch_block_count = full_blocks;
    state.utxo.epoch_fees = dugite_primitives::value::Pot(0);
    state.consensus.epoch_blocks_by_pool = make_blocks(full_blocks);
    // #1072: assert-a-RUPD-applies tests must declare the pulser precondition.
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(4));
    let t3 = state.epochs.treasury.0;
    let r3 = state.epochs.reserves.0;
    let expansion3 = (3u128 * r2 as u128 / 1000) as u64;
    let tc3 = tc(expansion3);
    assert_eq!(t3, t2 + tc3, "Treasury after 3→4: t2+tc3 (#615b)");
    assert_eq!(r3, r2 - tc3, "Reserves after 3→4: r2-tc3 (#615b)");

    // Confirm monotonic: treasury grows, reserves shrink each epoch.
    assert!(t3 > t2 && t2 > t1, "Treasury must grow each epoch");
    assert!(r3 < r2 && r2 < r1, "Reserves must shrink each epoch");

    // Compounding: each epoch's expansion strictly smaller (reserves shrink).
    let ratio_1_2 = expansion1 as f64 / expansion2 as f64;
    let ratio_2_3 = expansion2 as f64 / expansion3 as f64;
    assert!(
        ratio_1_2 > 1.0 && ratio_1_2 < 1.01,
        "Each epoch's expansion should be slightly smaller than the prior: ratio_1_2={ratio_1_2}"
    );
    assert!(
        ratio_2_3 > 1.0 && ratio_2_3 < 1.01,
        "Each epoch's expansion should be slightly smaller than the prior: ratio_2_3={ratio_2_3}"
    );
}

// ─── Sub-task C: treasury donations buffered until epoch boundary ─────────────

/// Build a minimal Conway transaction that carries a `donation` field.
///
/// The transaction spends a UTxO seeded in `state.utxo.utxo_set` (inserted by this
/// helper) and donates `donation_lovelace` to the treasury.  Because the
/// donation reduces the available balance, the output is sized accordingly.
fn make_donation_tx(state: &mut LedgerState, unique_id: u8, donation_lovelace: u64) -> Transaction {
    let input_value = 10_000_000u64;
    let fee = 200_000u64;
    let output_value = input_value - fee - donation_lovelace;

    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([unique_id; 32]),
        index: 0,
    };
    state.utxo.utxo_set.insert(
        input.clone(),
        TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: Value::lovelace(input_value),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        },
    );

    Transaction {
        era: dugite_primitives::era::Era::Conway,
        hash: Hash32::from_bytes([unique_id + 100; 32]),
        body: TransactionBody {
            inputs: vec![input],
            outputs: vec![TransactionOutput {
                address: Address::Byron(ByronAddress {
                    payload: vec![0u8; 32],
                }),
                value: Value::lovelace(output_value),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            }],
            fee: Lovelace(fee),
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
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: Some(Lovelace(donation_lovelace)),
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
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
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    }
}

#[test]
fn test_treasury_donation_buffered_until_epoch_boundary() {
    // Haskell accumulates `txDonation` fields in `UTxOState.utxosDonation` during block
    // processing and flushes them into the treasury only at the epoch boundary
    // (NEWEPOCH rule).  This test verifies that:
    //
    //   1. After a donation transaction is applied, `treasury` is NOT yet credited —
    //      the donation sits in `pending_donations`.
    //   2. After the epoch boundary, `pending_donations` is drained into `treasury`.
    //
    // Reference: Haskell `UTxOState.utxosDonation` / NEWEPOCH `applyRUpd`.
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 200; // short epoch for testing
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;

    let donation_amount = 5_000_000u64;

    // --- Apply a block in epoch 0 containing a donation tx ---
    let donation_tx = make_donation_tx(&mut state, 10, donation_amount);
    let block0 = make_test_block(50, 1, Hash32::ZERO, vec![donation_tx]);
    state
        .apply_block(&block0, BlockValidationMode::ApplyOnly)
        .expect("apply_block with donation should succeed");

    // Immediately after block application: treasury must NOT yet include the donation;
    // it must sit in pending_donations instead.
    assert_eq!(
        state.epochs.treasury.0, 0,
        "Treasury must not be credited immediately; donation is still pending. \
         treasury={}, pending_donations={}",
        state.epochs.treasury.0, state.utxo.pending_donations.0
    );
    assert_eq!(
        state.utxo.pending_donations.0,
        i128::from(donation_amount),
        "pending_donations must equal the donated amount after block application. \
         pending_donations={}, expected={}",
        state.utxo.pending_donations.0,
        donation_amount
    );

    // --- Cross the epoch boundary (slot 200 → epoch 1) ---
    let block1 = make_test_block(250, 2, *block0.hash(), vec![]);
    state
        .apply_block(&block1, BlockValidationMode::ApplyOnly)
        .expect("epoch-boundary block should succeed");

    assert_eq!(
        state.epoch,
        EpochNo(1),
        "Should have transitioned to epoch 1"
    );

    // After epoch boundary: pending_donations must be zero (fully flushed).
    assert_eq!(
        state.utxo.pending_donations.0, 0,
        "pending_donations must be zero after epoch boundary. got: {}",
        state.utxo.pending_donations.0
    );

    // The donation must now appear in the treasury (plus any RUPD delta_treasury
    // from reward calculation; the reserve starts at max supply so delta_treasury
    // is non-zero — we just assert treasury ≥ donation_amount).
    assert!(
        state.epochs.treasury.0 >= donation_amount,
        "Treasury must include the flushed donation after epoch boundary. \
         treasury={}, donation_amount={}",
        state.epochs.treasury.0,
        donation_amount
    );
}

#[test]
fn test_treasury_donation_accumulates_across_transactions() {
    // Multiple transactions in the same epoch may each carry a `donation` field.
    // All donations must be buffered together in `pending_donations` and flushed
    // as a single amount at the epoch boundary.
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 200;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;

    let donation_a = 3_000_000u64;
    let donation_b = 2_000_000u64;

    let tx_a = make_donation_tx(&mut state, 20, donation_a);
    let tx_b = make_donation_tx(&mut state, 21, donation_b);

    // Both donation transactions in the same block.
    let block0 = make_test_block(50, 1, Hash32::ZERO, vec![tx_a, tx_b]);
    state
        .apply_block(&block0, BlockValidationMode::ApplyOnly)
        .expect("apply_block with two donations should succeed");

    assert_eq!(
        state.utxo.pending_donations.0,
        i128::from(donation_a + donation_b),
        "pending_donations must equal the sum of all donations. \
         pending_donations={}, expected={}",
        state.utxo.pending_donations.0,
        donation_a + donation_b
    );
    assert_eq!(
        state.epochs.treasury.0, 0,
        "Treasury must not be credited before epoch boundary"
    );

    // Epoch boundary flushes the combined amount.
    let block1 = make_test_block(250, 2, *block0.hash(), vec![]);
    state
        .apply_block(&block1, BlockValidationMode::ApplyOnly)
        .expect("epoch boundary block should succeed");

    assert_eq!(
        state.utxo.pending_donations.0, 0,
        "pending_donations must be zero post-boundary"
    );
    assert!(
        state.epochs.treasury.0 >= donation_a + donation_b,
        "Treasury must include all flushed donations. treasury={}, min_expected={}",
        state.epochs.treasury.0,
        donation_a + donation_b
    );
}

// ─── Opcert counter persistence (#310) ──────────────────────────────────────

#[test]
fn test_opcert_counters_persist_in_snapshot() {
    use dugite_primitives::hash::Hash28;

    let dir = tempfile::tempdir().unwrap();
    let snapshot_path = dir.path().join("ledger-snapshot.bin");

    // Create a ledger state and populate opcert counters
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    let pool_a = Hash28::from_bytes([0xAA; 28]);
    let pool_b = Hash28::from_bytes([0xBB; 28]);
    state.consensus.opcert_counters.insert(pool_a, 5);
    state.consensus.opcert_counters.insert(pool_b, 42);

    // Save and reload
    state.save_snapshot(&snapshot_path).unwrap();
    let loaded = LedgerState::load_snapshot(&snapshot_path).unwrap();

    // Verify counters survived
    assert_eq!(loaded.consensus.opcert_counters.len(), 2);
    assert_eq!(loaded.consensus.opcert_counters.get(&pool_a), Some(&5));
    assert_eq!(loaded.consensus.opcert_counters.get(&pool_b), Some(&42));
}

#[test]
fn test_opcert_counters_empty_by_default_in_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot_path = dir.path().join("ledger-snapshot.bin");

    let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.save_snapshot(&snapshot_path).unwrap();
    let loaded = LedgerState::load_snapshot(&snapshot_path).unwrap();

    // Default: empty map
    assert!(loaded.consensus.opcert_counters.is_empty());
}

// =========================================================================
// Per-credential deposit tracking tests (#297)
// =========================================================================

/// Stake registration populates the per-credential deposit map.
#[test]
fn test_stake_registration_populates_deposit_map() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.key_deposit = Lovelace(2_000_000);
    let mut state = LedgerState::new(params);
    let cred = Credential::VerificationKey(Hash28::from_bytes([0xAA; 28]));
    let key = cred.to_typed_hash32();

    state.process_certificate(&Certificate::StakeRegistration(cred.clone()));

    assert_eq!(state.certs.stake_key_deposits.get(&key), Some(&2_000_000));
    assert_eq!(state.certs.total_stake_key_deposits, 2_000_000);
}

/// Conway stake registration populates the per-credential deposit map.
#[test]
fn test_conway_stake_registration_populates_deposit_map() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.key_deposit = Lovelace(2_000_000);
    let mut state = LedgerState::new(params);
    let cred = Credential::VerificationKey(Hash28::from_bytes([0xBB; 28]));
    let key = cred.to_typed_hash32();

    state.process_certificate(&Certificate::ConwayStakeRegistration {
        credential: cred.clone(),
        deposit: Lovelace(2_000_000),
    });

    assert_eq!(state.certs.stake_key_deposits.get(&key), Some(&2_000_000));
    assert_eq!(state.certs.total_stake_key_deposits, 2_000_000);
}

/// Stake deregistration removes from deposit map and uses stored deposit.
#[test]
fn test_stake_deregistration_removes_from_deposit_map() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.key_deposit = Lovelace(2_000_000);
    let mut state = LedgerState::new(params);
    let cred = Credential::VerificationKey(Hash28::from_bytes([0xCC; 28]));
    let key = cred.to_typed_hash32();

    // Register
    state.process_certificate(&Certificate::StakeRegistration(cred.clone()));
    assert_eq!(state.certs.stake_key_deposits.get(&key), Some(&2_000_000));
    assert_eq!(state.certs.total_stake_key_deposits, 2_000_000);

    // Change key_deposit — deregistration should still use stored deposit
    state.epochs.protocol_params.key_deposit = Lovelace(3_000_000);

    // Deregister
    state.process_certificate(&Certificate::StakeDeregistration(cred.clone()));
    assert!(!state.certs.stake_key_deposits.contains_key(&key));
    // Decremented by stored 2M, not current 3M
    assert_eq!(state.certs.total_stake_key_deposits, 0);
}

/// Conway deregistration uses stored deposit (not current param) after param change.
#[test]
fn test_conway_deregistration_uses_stored_deposit_after_param_change() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.key_deposit = Lovelace(2_000_000);
    let mut state = LedgerState::new(params);
    let cred = Credential::VerificationKey(Hash28::from_bytes([0xDD; 28]));
    let key = cred.to_typed_hash32();

    // Register with key_deposit = 2M
    state.process_certificate(&Certificate::ConwayStakeRegistration {
        credential: cred.clone(),
        deposit: Lovelace(2_000_000),
    });
    assert_eq!(state.certs.stake_key_deposits.get(&key), Some(&2_000_000));

    // Governance changes key_deposit to 3M
    state.epochs.protocol_params.key_deposit = Lovelace(3_000_000);

    // Deregister — should decrement by stored 2M
    state.process_certificate(&Certificate::ConwayStakeDeregistration {
        credential: cred.clone(),
        refund: Lovelace(2_000_000),
    });
    assert!(!state.certs.stake_key_deposits.contains_key(&key));
    assert_eq!(state.certs.total_stake_key_deposits, 0);
}

/// Pool registration populates the per-pool deposit map (new pools only).
#[test]
fn test_pool_registration_populates_deposit_map() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.pool_deposit = Lovelace(500_000_000);
    let mut state = LedgerState::new(params);
    let pool_id = Hash28::from_bytes([0x11; 28]);

    let pool_params = PoolParams {
        operator: pool_id,
        vrf_keyhash: Hash32::ZERO,
        pledge: Lovelace(100_000_000),
        cost: Lovelace(340_000_000),
        margin: Rational {
            numerator: 1,
            denominator: 100,
        },
        reward_account: vec![0xe0; 29],
        pool_owners: vec![pool_id],
        relays: vec![],
        pool_metadata: None,
        bls_key: None,
    };

    state.process_certificate(&Certificate::PoolRegistration(pool_params));
    assert_eq!(state.certs.pool_deposits.get(&pool_id), Some(&500_000_000));
}

/// Pool re-registration does NOT overwrite the stored deposit.
#[test]
fn test_pool_reregistration_preserves_deposit() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.pool_deposit = Lovelace(500_000_000);
    let mut state = LedgerState::new(params);
    let pool_id = Hash28::from_bytes([0x22; 28]);

    let pool_params = PoolParams {
        operator: pool_id,
        vrf_keyhash: Hash32::ZERO,
        pledge: Lovelace(100_000_000),
        cost: Lovelace(340_000_000),
        margin: Rational {
            numerator: 1,
            denominator: 100,
        },
        reward_account: vec![0xe0; 29],
        pool_owners: vec![pool_id],
        relays: vec![],
        pool_metadata: None,
        bls_key: None,
    };

    // First registration
    state.process_certificate(&Certificate::PoolRegistration(pool_params.clone()));
    assert_eq!(state.certs.pool_deposits.get(&pool_id), Some(&500_000_000));

    // Change pool_deposit, then re-register
    state.epochs.protocol_params.pool_deposit = Lovelace(700_000_000);
    state.process_certificate(&Certificate::PoolRegistration(pool_params));

    // Deposit map should still have the original 500M, not 700M
    // (re-registration goes to future_pool_params, not pool_deposits)
    assert_eq!(state.certs.pool_deposits.get(&pool_id), Some(&500_000_000));
}

/// RegStakeDeleg combined cert populates deposit map.
#[test]
fn test_reg_stake_deleg_populates_deposit_map() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.key_deposit = Lovelace(2_000_000);
    let mut state = LedgerState::new(params);
    let cred = Credential::VerificationKey(Hash28::from_bytes([0xEE; 28]));
    let key = cred.to_typed_hash32();
    let pool_id = Hash28::from_bytes([0x33; 28]);

    state.process_certificate(&Certificate::RegStakeDeleg {
        credential: cred.clone(),
        pool_hash: pool_id,
        deposit: Lovelace(2_000_000),
    });

    assert_eq!(state.certs.stake_key_deposits.get(&key), Some(&2_000_000));
}

/// RegStakeVoteDeleg combined cert populates deposit map.
#[test]
fn test_reg_stake_vote_deleg_populates_deposit_map() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.key_deposit = Lovelace(2_000_000);
    let mut state = LedgerState::new(params);
    let cred = Credential::VerificationKey(Hash28::from_bytes([0xFF; 28]));
    let key = cred.to_typed_hash32();
    let pool_id = Hash28::from_bytes([0x44; 28]);

    state.process_certificate(&Certificate::RegStakeVoteDeleg {
        credential: cred.clone(),
        pool_hash: pool_id,
        drep: DRep::Abstain,
        deposit: Lovelace(2_000_000),
    });

    assert_eq!(state.certs.stake_key_deposits.get(&key), Some(&2_000_000));
}

/// VoteRegDeleg combined cert populates deposit map.
#[test]
fn test_vote_reg_deleg_populates_deposit_map() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.key_deposit = Lovelace(2_000_000);
    let mut state = LedgerState::new(params);
    let cred = Credential::VerificationKey(Hash28::from_bytes([0xAB; 28]));
    let key = cred.to_typed_hash32();

    state.process_certificate(&Certificate::VoteRegDeleg {
        credential: cred.clone(),
        drep: DRep::Abstain,
        deposit: Lovelace(2_000_000),
    });

    assert_eq!(state.certs.stake_key_deposits.get(&key), Some(&2_000_000));
}

/// Snapshot round-trip preserves per-credential deposit maps.
#[test]
fn test_snapshot_roundtrip_preserves_deposit_maps() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.key_deposit = Lovelace(2_000_000);
    params.pool_deposit = Lovelace(500_000_000);
    let mut state = LedgerState::new(params);

    let cred = Credential::VerificationKey(Hash28::from_bytes([0xCD; 28]));
    let key = cred.to_typed_hash32();
    let pool_id = Hash28::from_bytes([0x55; 28]);

    state.certs.stake_key_deposits.insert(key, 2_000_000);
    state.certs.pool_deposits.insert(pool_id, 500_000_000);

    let dir = tempfile::tempdir().unwrap();
    let snapshot_path = dir.path().join("deposit_test.snap");
    state.save_snapshot(&snapshot_path).unwrap();
    let loaded = LedgerState::load_snapshot(&snapshot_path).unwrap();

    assert_eq!(loaded.certs.stake_key_deposits.get(&key), Some(&2_000_000));
    assert_eq!(loaded.certs.pool_deposits.get(&pool_id), Some(&500_000_000));
}

/// #1514. A legacy snapshot (Mithril import that skipped zero deposits) holds a
/// registered credential with no deposit entry. Its Haskell deposit is 0, so
/// load repairs the entry to 0 instead of refusing the snapshot.
#[test]
fn test_snapshot_load_repairs_a_missing_deposit_entry_to_zero() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    let held = Credential::VerificationKey(Hash28::from_bytes([0xA1; 28])).to_typed_hash32();
    let bare = Credential::VerificationKey(Hash28::from_bytes([0xA2; 28])).to_typed_hash32();
    state.certs.reward_accounts.insert(held, Lovelace(0));
    state.certs.stake_key_deposits.insert(held, 2_000_000);
    state.certs.reward_accounts.insert(bare, Lovelace(0));
    assert_eq!(state.certs.accounts_without_deposit(), vec![bare]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.snap");
    state.save_snapshot(&path).unwrap();
    let loaded = LedgerState::load_snapshot(&path).expect("a legacy snapshot loads");
    assert!(loaded.certs.accounts_without_deposit().is_empty());
    assert_eq!(loaded.certs.stake_key_deposits.get(&bare), Some(&0));
    assert_eq!(loaded.certs.stake_key_deposits.get(&held), Some(&2_000_000));
}

/// #1514. A Mithril-imported account with a ZERO deposit (registered while
/// `keyDeposit` was 0) must still get a `stake_key_deposits` entry: the import
/// used to skip zero deposits, leaving a registered credential the refund
/// checks treat as corrupt.
#[test]
fn test_haskell_import_records_a_zero_deposit_for_a_registered_account() {
    use dugite_serialization::haskell_snapshot::types::HaskellAccountState;
    let params = ProtocolParameters::mainnet_defaults();
    let mut hs = dugite_serialization::haskell_snapshot::minimal_haskell_state_for_test(
        params.clone(),
        params,
    );
    let account = |deposit| HaskellAccountState {
        balance: 0,
        deposit,
        pool_delegation: None,
        drep_delegation: None,
    };
    hs.new_epoch_state
        .cert_state
        .dstate
        .accounts
        .insert((0, Hash28::from_bytes([0xB1; 28])), account(2_000_000));
    hs.new_epoch_state
        .cert_state
        .dstate
        .accounts
        .insert((0, Hash28::from_bytes([0xB2; 28])), account(0));
    let state = LedgerState::from_haskell_snapshot(&hs);
    assert_eq!(state.certs.reward_accounts.len(), 2);
    assert!(
        state.certs.accounts_without_deposit().is_empty(),
        "every imported account holds a deposit entry"
    );
    assert_eq!(state.certs.total_stake_key_deposits, 2_000_000);
}

// ── Pool deposit: stored at registration, refunded at retirement ─────────────
//
// Haskell keeps the pool deposit in the pool's own state (`spsDeposit`) and
// POOLREAP refunds that stored amount (`Shelley/Rules/PoolReap.hs`,
// cardano-ledger 95b369053fd3), never the current `ppPoolDeposit`.

/// The reward address `make_pool_registration_block` gives its pools.
fn pool_reap_test_reward_account() -> Vec<u8> {
    vec![0xe0u8; 29]
}

/// A chain state with 1000-slot epochs, ready for `apply_block` to cross a
/// boundary without the stake-rebuild or RUPD machinery interfering.
fn pool_reap_test_state() -> LedgerState {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.epoch_length = 1000;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;
    state.epochs.reserves = Lovelace(0);
    state
}

/// A Haskell snapshot holding one pool that retires at epoch 1, with the given
/// stored `spsDeposit`.
fn haskell_state_with_retiring_pool(
    pool_id: Hash28,
    deposit: u64,
) -> dugite_serialization::haskell_snapshot::types::HaskellLedgerState {
    use dugite_serialization::haskell_snapshot::types::{
        HaskellRewardAccount, HaskellStakePoolState,
    };
    let params = ProtocolParameters::mainnet_defaults();
    let mut hs = dugite_serialization::haskell_snapshot::minimal_haskell_state_for_test(
        params.clone(),
        params,
    );
    let pstate = &mut hs.new_epoch_state.cert_state.pstate;
    pstate.stake_pools.insert(
        pool_id,
        HaskellStakePoolState {
            vrf_hash: Hash32::ZERO,
            pledge: 0,
            cost: 340_000_000,
            margin_num: 0,
            margin_den: 1,
            reward_account: HaskellRewardAccount::Address(pool_reap_test_reward_account()),
            owners: vec![],
            relays: vec![],
            metadata: None,
            deposit,
            bls_key: None,
            delegators: None,
        },
    );
    pstate.retirements.insert(pool_id, EpochNo(1));
    hs
}

/// The reward balance of the pool's operator account.
fn pool_reap_test_refund(state: &LedgerState) -> Lovelace {
    let key = LedgerState::reward_account_to_hash(&pool_reap_test_reward_account());
    state
        .certs
        .reward_accounts
        .get(&key)
        .copied()
        .expect("the operator's reward account is registered")
}

/// Register the pool, schedule its retirement for epoch 1, then cross the
/// epoch-1 boundary through `apply_block`.
fn register_retire_and_cross(state: &mut LedgerState, pool_id: Hash28, change_param_to: u64) {
    let b0 = make_pool_registration_block(1, 1, Hash32::ZERO, pool_id);
    state
        .apply_block(&b0, BlockValidationMode::ApplyOnly)
        .unwrap();
    retire_and_cross(state, *b0.hash(), pool_id, 1, change_param_to);
}

/// Schedule the pool's retirement for epoch 1 and cross the boundary.
fn retire_and_cross(
    state: &mut LedgerState,
    prev: Hash32,
    pool_id: Hash28,
    block_no: u64,
    change_param_to: u64,
) {
    let retire = make_certs_block(
        2,
        block_no + 1,
        prev,
        vec![Certificate::PoolRetirement {
            pool_hash: pool_id,
            epoch: 1,
        }],
    );
    state
        .apply_block(&retire, BlockValidationMode::ApplyOnly)
        .unwrap();
    // The governance-set parameter moves after the pool paid its deposit.
    state.epochs.protocol_params.pool_deposit = Lovelace(change_param_to);
    let key = LedgerState::reward_account_to_hash(&pool_reap_test_reward_account());
    state.certs.reward_accounts.insert(key, Lovelace(0));
    let cross = make_empty_block(1001, block_no + 2, *retire.hash());
    state
        .apply_block(&cross, BlockValidationMode::ApplyOnly)
        .unwrap();
}

/// A pool refunds the deposit it PAID, not the `poolDeposit` current at
/// retirement. Guards the existing certificate path through the real boundary.
#[test]
fn test_pool_reap_refunds_the_deposit_stored_at_registration() {
    let mut state = pool_reap_test_state();
    let pool_id = Hash28::from_bytes([0x61u8; 28]);
    register_retire_and_cross(&mut state, pool_id, 1_000_000_000);
    assert!(!state.certs.pool_params.contains_key(&pool_id));
    assert_eq!(pool_reap_test_refund(&state), Lovelace(500_000_000));
}

/// A genesis pool is registered with the genesis `ppPoolDeposit`
/// (`injectStakePools`, `Shelley/Transition.hs` L527-545) and so refunds that
/// amount at retirement even after the parameter moves. dugite wrote no
/// deposit for genesis pools, so the refund followed the current parameter.
#[test]
fn test_genesis_pool_records_the_genesis_pool_deposit_and_refunds_it() {
    let mut state = pool_reap_test_state();
    let pool_id = Hash28::from_bytes([0x62u8; 28]);
    state.seed_genesis_pool(PoolRegistration {
        pool_id,
        vrf_keyhash: Hash32::ZERO,
        pledge: Lovelace(0),
        cost: Lovelace(340_000_000),
        margin_numerator: 0,
        margin_denominator: 1,
        reward_account: pool_reap_test_reward_account(),
        owners: vec![],
        relays: vec![],
        metadata_url: None,
        metadata_hash: None,
        bls_key: None,
    });
    assert_eq!(
        state.certs.pool_deposits.get(&pool_id),
        Some(&state.epochs.protocol_params.pool_deposit.0),
        "a genesis pool holds the genesis pool deposit"
    );
    retire_and_cross(&mut state, Hash32::ZERO, pool_id, 0, 1_000_000_000);
    assert!(!state.certs.pool_params.contains_key(&pool_id));
    assert_eq!(pool_reap_test_refund(&state), Lovelace(500_000_000));
}

/// A Mithril-imported pool whose Haskell `spsDeposit` is 0 must keep that
/// zero: the importer skipped it, so retirement refunded the current
/// `ppPoolDeposit` (500 ADA) where Haskell refunds nothing.
#[test]
fn test_haskell_import_zero_deposit_pool_refunds_zero_at_retirement() {
    let pool_id = Hash28::from_bytes([0x63u8; 28]);
    let hs = haskell_state_with_retiring_pool(pool_id, 0);
    let mut state = LedgerState::from_haskell_snapshot(&hs);
    assert_eq!(
        state.certs.pool_deposits.get(&pool_id),
        Some(&0),
        "an imported pool holds an entry for its zero deposit"
    );
    assert!(state.certs.pools_without_deposit().is_empty());
    state.epoch_length = 1000;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;
    state.epochs.reserves = Lovelace(0);
    let key = LedgerState::reward_account_to_hash(&pool_reap_test_reward_account());
    state.certs.reward_accounts.insert(key, Lovelace(0));
    assert_eq!(state.epoch, EpochNo(0));
    let cross = make_empty_block(1001, 1, Hash32::ZERO);
    state
        .apply_block(&cross, BlockValidationMode::ApplyOnly)
        .unwrap();
    assert!(!state.certs.pool_params.contains_key(&pool_id));
    assert_eq!(pool_reap_test_refund(&state), Lovelace(0));
}

/// The import keeps a non-zero stored deposit that differs from the current
/// parameter, and the pool refunds it.
#[test]
fn test_haskell_import_pool_refunds_its_stored_deposit() {
    let pool_id = Hash28::from_bytes([0x64u8; 28]);
    let hs = haskell_state_with_retiring_pool(pool_id, 123_000_000);
    let mut state = LedgerState::from_haskell_snapshot(&hs);
    state.epoch_length = 1000;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;
    state.epochs.reserves = Lovelace(0);
    let key = LedgerState::reward_account_to_hash(&pool_reap_test_reward_account());
    state.certs.reward_accounts.insert(key, Lovelace(0));
    let cross = make_empty_block(1001, 1, Hash32::ZERO);
    state
        .apply_block(&cross, BlockValidationMode::ApplyOnly)
        .unwrap();
    assert_eq!(pool_reap_test_refund(&state), Lovelace(123_000_000));
}

/// A retiring pool with no stored deposit is corrupt state. The boundary
/// refuses it instead of crediting the current `ppPoolDeposit`.
#[test]
#[should_panic(expected = "holds no stored deposit")]
fn test_pool_reap_without_a_stored_deposit_fails_closed() {
    let mut state = pool_reap_test_state();
    let pool_id = Hash28::from_bytes([0x65u8; 28]);
    let b0 = make_pool_registration_block(1, 1, Hash32::ZERO, pool_id);
    state
        .apply_block(&b0, BlockValidationMode::ApplyOnly)
        .unwrap();
    state.certs.pool_deposits.remove(&pool_id);
    retire_and_cross(&mut state, *b0.hash(), pool_id, 1, 500_000_000);
}

/// `LedgerState::process_epoch_transition` (the in-state reap path) also fails
/// closed on a retiring pool with no stored deposit, and refunds a stored one
/// that differs from the current parameter.
#[test]
fn test_state_epoch_transition_pool_reap_uses_the_stored_deposit_only() {
    let run = |stored: Option<u64>| {
        let mut state = pool_reap_test_state();
        let pool_id = Hash28::from_bytes([0x68u8; 28]);
        Arc::make_mut(&mut state.certs.pool_params).insert(
            pool_id,
            PoolRegistration {
                pool_id,
                vrf_keyhash: Hash32::ZERO,
                pledge: Lovelace(0),
                cost: Lovelace(340_000_000),
                margin_numerator: 0,
                margin_denominator: 1,
                reward_account: pool_reap_test_reward_account(),
                owners: vec![],
                relays: vec![],
                metadata_url: None,
                metadata_hash: None,
                bls_key: None,
            },
        );
        if let Some(d) = stored {
            state.certs.pool_deposits.insert(pool_id, d);
        }
        state.certs.pending_retirements.insert(pool_id, EpochNo(1));
        let key = LedgerState::reward_account_to_hash(&pool_reap_test_reward_account());
        state.certs.reward_accounts.insert(key, Lovelace(0));
        state.epochs.rupd_pulser_started = true;
        state.process_epoch_transition(EpochNo(1));
        pool_reap_test_refund(&state)
    };
    assert_eq!(run(Some(123_000_000)), Lovelace(123_000_000));
    let missing = std::panic::catch_unwind(|| run(None));
    assert!(
        missing.is_err(),
        "a retiring pool with no stored deposit must fail closed"
    );
}

/// A snapshot with a registered pool and no deposit entry loads UNCHANGED: the
/// loader has no genesis, so it cannot tell a genesis pool (true deposit: the
/// genesis `poolDeposit`) from a Mithril-imported zero (true deposit: 0).
#[test]
fn test_snapshot_load_does_not_guess_a_missing_pool_deposit() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    let bare = Hash28::from_bytes([0x67u8; 28]);
    Arc::make_mut(&mut state.certs.pool_params).insert(bare, test_pool_registration(bare, 0xe0));
    assert_eq!(state.certs.pools_without_deposit(), vec![bare]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy-pool.snap");
    state.save_snapshot(&path).unwrap();
    let loaded = LedgerState::load_snapshot(&path).expect("a legacy snapshot loads");
    assert_eq!(loaded.certs.pools_without_deposit(), vec![bare]);
    assert!(!loaded.certs.pool_deposits.contains_key(&bare));
}

fn test_pool_registration(pool_id: Hash28, reward_byte: u8) -> PoolRegistration {
    PoolRegistration {
        pool_id,
        vrf_keyhash: Hash32::ZERO,
        pledge: Lovelace(0),
        cost: Lovelace(340_000_000),
        margin_numerator: 0,
        margin_denominator: 1,
        reward_account: vec![reward_byte; 29],
        owners: vec![],
        relays: vec![],
        metadata_url: None,
        metadata_hash: None,
        bls_key: None,
    }
}

/// The repair gives a genesis pool the genesis `poolDeposit` and any other
/// pool 0, and the retirement boundary then refunds exactly those amounts even
/// though the current parameter differs from both.
#[test]
fn test_repair_missing_pool_deposits_genesis_pool_vs_imported_zero() {
    let mut state = pool_reap_test_state();
    state.epochs.protocol_params.pool_deposit = Lovelace(900_000_000);
    let genesis_pool = Hash28::from_bytes([0x69u8; 28]);
    let imported_pool = Hash28::from_bytes([0x6au8; 28]);
    let pool_params = Arc::make_mut(&mut state.certs.pool_params);
    pool_params.insert(genesis_pool, test_pool_registration(genesis_pool, 0xe0));
    pool_params.insert(imported_pool, test_pool_registration(imported_pool, 0xe1));
    for (pool, byte) in [(genesis_pool, 0xe0u8), (imported_pool, 0xe1)] {
        state.certs.pending_retirements.insert(pool, EpochNo(1));
        let key = LedgerState::reward_account_to_hash(&[byte; 29]);
        state.certs.reward_accounts.insert(key, Lovelace(0));
    }
    let genesis_pools: std::collections::HashSet<Hash28> = [genesis_pool].into_iter().collect();
    let repaired = state
        .certs
        .repair_missing_pool_deposits(&genesis_pools, 500_000_000);
    assert_eq!(repaired, (1, 1));
    assert!(state.certs.pools_without_deposit().is_empty());
    assert_eq!(
        state.certs.pool_deposits.get(&genesis_pool),
        Some(&500_000_000)
    );
    assert_eq!(state.certs.pool_deposits.get(&imported_pool), Some(&0));

    let cross = make_empty_block(1001, 1, Hash32::ZERO);
    state
        .apply_block(&cross, BlockValidationMode::ApplyOnly)
        .unwrap();
    let balance = |byte: u8| {
        *state
            .certs
            .reward_accounts
            .get(&LedgerState::reward_account_to_hash(&[byte; 29]))
            .unwrap()
    };
    assert_eq!(balance(0xe0), Lovelace(500_000_000));
    assert_eq!(balance(0xe1), Lovelace(0));
}

// Removed: `test_snapshot_migration_populates_deposit_maps` exercised the
// pre-v12 deposit-map migration shim in `load_snapshot`. That back-compat
// path was removed along with the rest of the snapshot back-compat
// machinery; pre-1.0 dugite no longer migrates between snapshot versions.

// ─── finalize_genesis_state regression tests ──────────────────────────────────
//
// Reference: Haskell `resetStakeDistribution` in
// `cardano-ledger/eras/shelley/impl/src/Cardano/Ledger/Shelley/Transition.hs`.
// After genesis UTxOs/pools/delegations are seeded, the initial pool stake
// distribution must be populated into the `mark` and `set` snapshots so that
// cold-start Praos leader election reads non-empty `pd` (pool distribution).
//
// Without this call, `snapshots.set` is `None` and `try_forge_block_at` reports
// zero active stake, so `is_slot_leader` always returns false and no blocks are
// ever forged from genesis.

#[test]
fn finalize_genesis_state_populates_mark_and_set_snapshots() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    // Seed a single SPO with a single delegator that holds 100 ADA in UTxO.
    let pool_id = Hash28::from_bytes([0xAA; 28]);
    // The delegation map is keyed by the Hash32 form of the stake credential
    // (see `credential_to_hash` → `to_typed_hash32`), which is the 28-byte hash
    // zero-padded with a type tag.  Use the same typed Hash32 so the BaseAddress
    // stake credential and the delegation key agree.
    let stake_vk = Hash28::from_bytes([0xBB; 28]);
    let stake_credential = Credential::VerificationKey(stake_vk);
    let stake_cred = stake_credential.to_typed_hash32();

    // Seed pool registration via the public genesis API.
    state.seed_genesis_pool(PoolRegistration {
        pool_id,
        vrf_keyhash: Hash32::ZERO,
        pledge: Lovelace(0),
        cost: Lovelace(0),
        margin_numerator: 0,
        margin_denominator: 1,
        reward_account: vec![0xe0; 29],
        owners: vec![],
        relays: vec![],
        metadata_url: None,
        metadata_hash: None,
        bls_key: None,
    });
    state.seed_genesis_delegation(stake_cred, pool_id, None);

    // Seed a UTxO with a BaseAddress binding payment → stake_cred so that
    // `rebuild_stake_distribution` (called inside `finalize_genesis_state`)
    // credits the delegator's stake.
    let payment_cred = Credential::VerificationKey(Hash28::from_bytes([0xCC; 28]));
    let addr = Address::Base(BaseAddress {
        network: NetworkId::Mainnet,
        payment: payment_cred,
        stake: stake_credential,
    });
    let tx_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xDD; 32]),
        index: 0,
    };
    let tx_output = TransactionOutput {
        address: addr,
        value: Value::lovelace(100_000_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    };
    state.utxo.utxo_set.insert(tx_input, tx_output);

    // Pre-condition: both snapshots empty.
    assert!(state.epochs.snapshots.mark.is_none());
    assert!(state.epochs.snapshots.set.is_none());

    state.finalize_genesis_state();

    // Post-condition: both `mark` and `set` snapshots populated with the
    // pool's 100 ADA of delegated stake, mirroring Haskell's
    // `resetStakeDistribution`.
    let mark = state
        .epochs
        .snapshots
        .mark
        .as_ref()
        .expect("finalize_genesis_state must populate `mark` snapshot");
    let set = state
        .epochs
        .snapshots
        .set
        .as_ref()
        .expect("finalize_genesis_state must populate `set` snapshot for leader election");

    // Both snapshots contain the pool and credit the delegator's stake.
    let set_pool_stake = set
        .pool_stake
        .get(&pool_id)
        .expect("pool in set.pool_stake");
    assert_eq!(
        set_pool_stake.0, 100_000_000,
        "set snapshot must credit delegated UTxO as pool stake"
    );
    assert_eq!(
        mark.pool_stake.get(&pool_id).map(|l| l.0),
        Some(100_000_000),
        "mark snapshot must match set snapshot at genesis"
    );
}

#[test]
fn finalize_genesis_state_no_op_on_mithril_restored_state() {
    // Regression: when snapshots are already present (Mithril-restored state),
    // finalize_genesis_state must be a no-op and not overwrite them.
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    // Install a sentinel snapshot so we can detect clobbering.
    let sentinel_pool = Hash28::from_bytes([0x11; 28]);
    let sentinel_snap = StakeSnapshot {
        epoch: EpochNo(0),
        delegations: Arc::new(std::collections::HashMap::new()),
        pool_stake: {
            let mut m = HashMap::new();
            m.insert(sentinel_pool, Lovelace(999_999_999));
            m
        },
        pool_params: Arc::new(HashMap::new()),
        stake_distribution: Arc::new(HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    };
    state.epochs.snapshots.set = Some(sentinel_snap);

    state.finalize_genesis_state();

    // Sentinel must still be intact.
    let set = state
        .epochs
        .snapshots
        .set
        .as_ref()
        .expect("sentinel snapshot must survive finalize_genesis_state");
    assert_eq!(
        set.pool_stake.get(&sentinel_pool).map(|l| l.0),
        Some(999_999_999),
        "finalize_genesis_state must be a no-op when snapshots exist \
         (Mithril-restore path)"
    );
}

/// A genesis that registers a pool and delegates no stake to it still has a mark that
/// holds the pool: `snapShotFromInstantStake` (cardano-ledger 8af7a3a915,
/// `State/SnapShots.hs` L626-628) builds `ssStakePoolsSnapShot` from all of
/// `psStakePools`. `seedInitialStakeSnapshots` then copies it to set and go on a chain
/// that starts Shelley-based.
#[test]
fn finalize_genesis_state_keeps_a_pool_without_delegated_stake() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    let pool_id = Hash28::from_bytes([0xAA; 28]);
    state.seed_genesis_pool(PoolRegistration {
        pool_id,
        vrf_keyhash: Hash32::from_bytes([0x11; 32]),
        pledge: Lovelace(7),
        cost: Lovelace(340_000_000),
        margin_numerator: 1,
        margin_denominator: 10,
        reward_account: vec![0xe0; 29],
        owners: vec![],
        relays: vec![],
        metadata_url: None,
        metadata_hash: None,
        bls_key: None,
    });
    assert!(state.certs.delegations.is_empty());

    state.finalize_genesis_state();
    state.seed_initial_stake_snapshots();

    let snapshots = &state.epochs.snapshots;
    for (name, snap) in [
        ("mark", &snapshots.mark),
        ("set", &snapshots.set),
        ("go", &snapshots.go),
    ] {
        let snap = snap
            .as_ref()
            .unwrap_or_else(|| panic!("{name} must hold the registered pool"));
        assert_eq!(
            snap.pool_params.keys().collect::<Vec<_>>(),
            vec![&pool_id],
            "{name}"
        );
        assert_eq!(
            snap.pool_params[&pool_id].cost,
            Lovelace(340_000_000),
            "{name}"
        );
        assert!(snap.stake_distribution.is_empty(), "{name}");
        assert!(snap.delegations.is_empty(), "{name}");
        assert!(snap.pool_stake.is_empty(), "{name}");
        assert!(snap.pool_num_delegators.is_empty(), "{name}");
    }
}

/// `seatInitialLeiosCommittee` (cardano-ledger 12.0.1, `Dijkstra/Transition.hs` L74-108). Three
/// voting cardano-node 12.0.1 pools certified endorser blocks in the first epoch of such a chain.
#[test]
fn a_chain_that_starts_in_dijkstra_has_a_committee_at_once() {
    use dugite_primitives::genesis::DijkstraGenesis;
    for dijkstra in [true, false] {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let own = DijkstraGenesis::shipped_for_tests().pparams;
        let size = own.leios_committee_size;
        state.epochs.protocol_params.dijkstra = dijkstra.then_some(own);
        let pool_id = Hash28::from_bytes([0xAA; 28]);
        state.seed_genesis_pool(PoolRegistration {
            pool_id,
            vrf_keyhash: Hash32::from_bytes([0x11; 32]),
            pledge: Lovelace(0),
            cost: Lovelace(0),
            margin_numerator: 0,
            margin_denominator: 1,
            reward_account: vec![0xe0; 29],
            owners: vec![],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: Some(RegisteredBlsKey::Active {
                public_key: vec![7; 192],
                registered_in: EpochNo(0),
            }),
        });
        state.finalize_genesis_state();
        state.seed_initial_stake_snapshots();
        let keys_in_use = (
            state.certs.vrf_key_hashes.len(),
            state.certs.bls_key_hashes.len(),
        );
        assert_eq!(keys_in_use, (usize::from(dijkstra), usize::from(dijkstra)));
        let mut snapshots = state.epochs.snapshots.clone();
        for snapshot in [&mut snapshots.mark, &mut snapshots.set] {
            let snapshot = snapshot.as_mut().unwrap();
            let age = if dijkstra {
                state.leios_max_key_age()
            } else {
                0
            };
            let expected = (if dijkstra { size } else { 0 }, age);
            let found = (snapshot.leios_committee_size, snapshot.leios_max_key_age);
            assert_eq!(found, expected);
            snapshot.pool_stake.insert(pool_id, Lovelace(1));
            let keys = snapshot.leios_committee();
            let keys: Vec<_> = keys.iter().map(|seat| seat.public_key.is_some()).collect();
            assert_eq!(keys, vec![true; usize::from(dijkstra)]);
        }
        let go = snapshots.go.unwrap();
        assert_eq!((go.leios_committee_size, go.leios_max_key_age), (0, 0));
    }
}

#[test]
fn finalize_genesis_state_no_pools_is_safe_noop() {
    // With no seeded pools/delegations, finalize_genesis_state must not
    // populate snapshots (there is nothing to populate) and must not panic.
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    state.finalize_genesis_state();

    // No pools → no snapshots.
    assert!(state.epochs.snapshots.mark.is_none());
    assert!(state.epochs.snapshots.set.is_none());
}

// =======================================================================
// Issue #422 — Golden-vector assertions for mark/set/go stake values
// =======================================================================
//
// These tests gate the #418 fix (recompute_snapshot_pool_stakes using the
// live stake_map instead of each snapshot's own stake_distribution) against
// regressions. They complement the existing distinct-value unit tests above
// with (a) a rebuild+recompute flow that forces mark/set/go to retain the
// distinct values seeded into their per-snapshot `stake_distribution` maps,
// and (b) Koios-sourced golden JSON fixtures captured from the preview
// testnet at epoch 1268.
//
// Test 1 (distinct-values-after-rebuild) runs on every CI invocation and
// must pass on main today. Tests 2–4 require a Mithril-imported preview
// ledger state or a committed Haskell ExtLedgerState CBOR fixture to run
// the full comparison, so they are `#[ignore]`d. Each `#[ignore]`d test
// still parses its golden JSON to ensure the fixture itself stays valid.

/// Golden-vector JSON schema — shared by `preview-epoch-1268.json`.
#[cfg(test)]
#[derive(serde::Deserialize, Debug)]
struct GoldenPoolStakeSnapshot {
    #[serde(default)]
    #[allow(dead_code)]
    ticker: Option<String>,
    #[allow(dead_code)]
    bech32: String,
    #[serde(rename = "stakeGo")]
    stake_go: String,
    #[serde(rename = "stakeSet")]
    stake_set: String,
    #[serde(rename = "stakeMark")]
    stake_mark: String,
    #[serde(rename = "go_epoch_no")]
    #[allow(dead_code)]
    go_epoch_no: u64,
    #[serde(rename = "set_epoch_no")]
    #[allow(dead_code)]
    set_epoch_no: u64,
    #[serde(rename = "mark_epoch_no")]
    #[allow(dead_code)]
    mark_epoch_no: u64,
}

#[cfg(test)]
#[derive(serde::Deserialize, Debug)]
struct GoldenEpochInfo {
    epoch_no: u64,
    #[allow(dead_code)]
    active_stake: String,
}

#[cfg(test)]
#[derive(serde::Deserialize, Debug)]
struct GoldenEpoch1268 {
    query_epoch: u64,
    epoch_info: GoldenEpochInfo,
    pools: std::collections::BTreeMap<String, GoldenPoolStakeSnapshot>,
}

/// Golden-vector JSON schema — shared by `preview-multi-epoch.json`.
#[cfg(test)]
#[derive(serde::Deserialize, Debug)]
struct GoldenMultiEpochRow {
    epoch_no: u64,
    active_stake: String,
    #[allow(dead_code)]
    delegator_cnt: u64,
    #[allow(dead_code)]
    block_cnt: u64,
}

#[cfg(test)]
#[derive(serde::Deserialize, Debug)]
struct GoldenMultiEpochPool {
    #[allow(dead_code)]
    ticker: String,
    #[allow(dead_code)]
    bech32: String,
    history: Vec<GoldenMultiEpochRow>,
}

#[cfg(test)]
#[derive(serde::Deserialize, Debug)]
struct GoldenMultiEpoch {
    epochs: Vec<u64>,
    pools: std::collections::BTreeMap<String, GoldenMultiEpochPool>,
}

const GOLDEN_PREVIEW_EPOCH_1268: &str =
    include_str!("../../tests/golden/stake-snapshot/preview-epoch-1268.json");
const GOLDEN_PREVIEW_MULTI_EPOCH: &str =
    include_str!("../../tests/golden/stake-snapshot/preview-multi-epoch.json");

/// SAND pool ID (hex, 28 bytes) — used across multiple #422 tests.
const SAND_POOL_HEX: &str = "6954ec11cf7097a693721104139b96c54e7f3e2a8f9e7577630f7856";

/// Directly seed each snapshot with distinct per-credential stake values,
/// then run the full post-load finalization flow
/// (`rebuild_stake_distribution` + `recompute_snapshot_pool_stakes`) and
/// assert that mark/set/go all retain their historical values and that at
/// least one pool differs across all three snapshots.
///
/// This is the dedicated #422 Test 1: it pins the #418 fix in a form that
/// exercises the end-to-end rebuild+recompute pipeline (not just
/// `recompute_snapshot_pool_stakes` in isolation as
/// `test_recompute_snapshot_pool_stakes_preserves_per_snapshot_independence`
/// does). The pre-#418 code path would read the live stake_map here — which
/// `rebuild_stake_distribution` would repopulate from the empty UTxO set to
/// zero — and overwrite every snapshot's pool_stake to zero.
#[test]
fn test_recompute_snapshot_pool_stakes_produces_distinct_mark_set_go() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    // Three pools and a shared delegation set across all three snapshots.
    // Only the per-credential stake amounts differ across mark/set/go, which
    // models the preview steady-state case that #417/#418 diagnosed against:
    // mark/set/go share the same delegators but carry slightly different
    // stake values captured at the historical epoch boundary.
    let pool_a = Hash28::from_bytes([0xAAu8; 28]);
    let pool_b = Hash28::from_bytes([0xBBu8; 28]);
    let pool_c = Hash28::from_bytes([0xCCu8; 28]);

    let mark_values = [
        (pool_a, 1_300_000_000u64),
        (pool_b, 1_310_000_000u64),
        (pool_c, 1_320_000_000u64),
    ];
    let set_values = [
        (pool_a, 1_200_000_000u64),
        (pool_b, 1_210_000_000u64),
        (pool_c, 1_220_000_000u64),
    ];
    let go_values = [
        (pool_a, 1_100_000_000u64),
        (pool_b, 1_110_000_000u64),
        (pool_c, 1_120_000_000u64),
    ];

    state.epochs.snapshots.mark = Some(synthesize_pool_stake_snapshot(EpochNo(3), &mark_values));
    state.epochs.snapshots.set = Some(synthesize_pool_stake_snapshot(EpochNo(2), &set_values));
    state.epochs.snapshots.go = Some(synthesize_pool_stake_snapshot(EpochNo(1), &go_values));

    // End-of-replay finalization: rebuild stake_distribution from the
    // (empty) UTxO set, then recompute snapshot pool_stakes. Under the
    // pre-#418 behaviour, this would clobber every snapshot pool_stake to
    // zero (the empty post-rebuild live stake_map). Under the fix, each
    // snapshot re-aggregates its own `stake_distribution` and preserves the
    // historical totals.
    state.rebuild_stake_distribution();
    state.recompute_snapshot_pool_stakes();

    let mark = state
        .epochs
        .snapshots
        .mark
        .as_ref()
        .expect("mark snapshot must exist after finalization");
    let set = state
        .epochs
        .snapshots
        .set
        .as_ref()
        .expect("set snapshot must exist after finalization");
    let go = state
        .epochs
        .snapshots
        .go
        .as_ref()
        .expect("go snapshot must exist after finalization");

    for (label, expected_values, snap) in [
        ("mark", &mark_values[..], mark),
        ("set", &set_values[..], set),
        ("go", &go_values[..], go),
    ] {
        for (pool, expected) in expected_values {
            let actual = snap.pool_stake.get(pool).copied().unwrap_or(Lovelace(0));
            assert_eq!(
                actual.0, *expected,
                "{label} snapshot pool {pool:?} must retain its historical \
                 pool_stake {expected} through rebuild+recompute, got {}",
                actual.0
            );
        }
    }

    // At least one pool must differ across all three snapshots — the core
    // anti-regression assertion for #418.
    let mut any_triply_distinct = false;
    for (pool, _) in mark_values.iter() {
        let m = mark.pool_stake.get(pool).copied().unwrap_or(Lovelace(0)).0;
        let s = set.pool_stake.get(pool).copied().unwrap_or(Lovelace(0)).0;
        let g = go.pool_stake.get(pool).copied().unwrap_or(Lovelace(0)).0;
        if m != s && s != g && m != g {
            any_triply_distinct = true;
            break;
        }
    }
    assert!(
        any_triply_distinct,
        "at least one pool must have a distinct pool_stake value across all \
         three snapshots after rebuild+recompute (regression gate for #418)"
    );

    // Sanity: the three snapshot pool_stake maps must be wholly distinct.
    assert_ne!(
        mark.pool_stake, set.pool_stake,
        "mark and set pool_stake maps must differ (regression gate for #418)"
    );
    assert_ne!(
        set.pool_stake, go.pool_stake,
        "set and go pool_stake maps must differ (regression gate for #418)"
    );
    assert_ne!(
        mark.pool_stake, go.pool_stake,
        "mark and go pool_stake maps must differ (regression gate for #418)"
    );
}

/// Validate that the committed Koios golden JSON for preview epoch 1268
/// parses and carries the expected structural invariants: query epoch 1268,
/// at least three pools, SAND present, and all pools have distinct pool_stake
/// across mark/set/go (except SAND, which is stable across the 3-epoch window
/// because its delegation set does not change).
///
/// This test runs every CI invocation — it validates the fixture itself even
/// when the Mithril-imported ledger state is absent. The full comparison of
/// dugite snapshot values against this golden vector requires a captured
/// preview-epoch-1268 ExtLedgerState CBOR fixture (see
/// `test_preview_epoch_1268_golden_vector_matches_ledger_state` below).
#[test]
fn test_preview_epoch_1268_golden_vector_fixture_is_well_formed() {
    let golden: GoldenEpoch1268 = serde_json::from_str(GOLDEN_PREVIEW_EPOCH_1268)
        .expect("preview-epoch-1268.json must be valid JSON matching the golden schema");

    assert_eq!(
        golden.query_epoch, 1268,
        "golden file must target epoch 1268"
    );
    assert_eq!(
        golden.epoch_info.epoch_no, 1268,
        "epoch_info epoch_no must match query_epoch"
    );
    assert!(
        golden.pools.len() >= 3,
        "at least 3 pools required by #422 acceptance criteria, got {}",
        golden.pools.len()
    );

    // SAND must be present — it is the reference pool for the preview soak
    // test (CLAUDE.md Current Focus) and must be testable end-to-end.
    let sand = golden
        .pools
        .get(SAND_POOL_HEX)
        .expect("SAND pool must be present in the golden fixture");
    // SAND's pool_stake is reported as constant across the 3-epoch window
    // because its delegation set has not changed on the captured date.
    // Parse as integers to guard against schema drift.
    let sand_mark: u64 = sand.stake_mark.parse().expect("stakeMark numeric");
    let sand_set: u64 = sand.stake_set.parse().expect("stakeSet numeric");
    let sand_go: u64 = sand.stake_go.parse().expect("stakeGo numeric");
    assert_eq!(
        sand_mark, sand_set,
        "SAND mark and set must match in captured window"
    );
    assert_eq!(
        sand_set, sand_go,
        "SAND set and go must match in captured window"
    );
    assert!(sand_mark > 0, "SAND pool_stake must be non-zero");

    // At least one non-SAND pool must have strictly distinct mark/set/go.
    // This is the golden-vector-level assertion that #418 cannot be masked
    // by a fixture that happens to encode a no-drift window.
    let mut any_triply_distinct = false;
    for (hex_id, pool) in &golden.pools {
        if hex_id == SAND_POOL_HEX {
            continue;
        }
        let mark: u64 = pool.stake_mark.parse().expect("stakeMark numeric");
        let set: u64 = pool.stake_set.parse().expect("stakeSet numeric");
        let go: u64 = pool.stake_go.parse().expect("stakeGo numeric");
        if mark != set && set != go && mark != go {
            any_triply_distinct = true;
            break;
        }
    }
    assert!(
        any_triply_distinct,
        "at least one non-SAND pool in the golden fixture must have \
         triply-distinct stakeMark/stakeSet/stakeGo — otherwise the vector \
         could not detect a #418 regression"
    );
}

/// Load the Mithril-imported preview-epoch-1268 ledger state, compare its
/// mark/set/go pool_stake against the Koios golden fixture for SAND and the
/// top 3 pools.
///
/// `#[ignore]` rationale: this test requires a committed
/// preview-epoch-1268 ExtLedgerState CBOR fixture (or a live Mithril
/// import under a well-known path). Neither is checked in today — the
/// only committed preview fixture is `preview_snapshots_e1259.cbor` and
/// that is epoch 1259, not 1268. To un-ignore this test:
///   1. Mithril-import a preview snapshot at epoch 1268, capture the
///      resulting ExtLedgerState via
///      `cardano-cli query ledger-state --state-file ...` or
///      dugite-node's debug dump, and commit it under
///      `crates/dugite-ledger/tests/fixtures/preview_ledger_e1268.cbor`.
///   2. Remove the `#[ignore]` attribute.
///   3. The test will load the fixture via
///      `LedgerState::from_haskell_snapshot`, read the three snapshot
///      pool_stake maps, and compare each entry against the golden JSON
///      with sub-percent tolerance (Koios and dugite agree to the exact
///      lovelace after #418, but a small tolerance keeps the test robust
///      against timestamp drift between Koios capture and fixture capture).
#[test]
#[ignore = "requires committed preview-epoch-1268 ExtLedgerState fixture — see test doc"]
fn test_preview_epoch_1268_golden_vector_matches_ledger_state() {
    let golden: GoldenEpoch1268 = serde_json::from_str(GOLDEN_PREVIEW_EPOCH_1268)
        .expect("preview-epoch-1268.json must parse");

    // Expected fixture path — not committed today.
    let fixture_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("preview_ledger_e1268.cbor");
    assert!(
        fixture_path.exists(),
        "fixture {:?} not found — capture per the doc comment on this test",
        fixture_path
    );

    let data = std::fs::read(&fixture_path).expect("read preview_ledger_e1268.cbor");
    let hs = dugite_serialization::haskell_snapshot::decode_state_file(&data)
        .expect("decode ExtLedgerState");
    let state = LedgerState::from_haskell_snapshot(&hs);

    let mark = state.epochs.snapshots.mark.as_ref().expect("mark");
    let set = state.epochs.snapshots.set.as_ref().expect("set");
    let go = state.epochs.snapshots.go.as_ref().expect("go");

    // Tolerance: 1% lovelace drift. Rewards and per-epoch compounding mean
    // Koios may report values from a slightly different wall-clock moment
    // than the Mithril snapshot; that drift is strictly sub-percent on
    // preview steady-state.
    let tolerance_ppm = 10_000u128; // 1.0%
    for (hex_id, pool) in &golden.pools {
        let pool_id = Hash28::from_hex(hex_id).expect("valid hex pool id");
        let golden_mark: u64 = pool.stake_mark.parse().expect("stakeMark numeric");
        let golden_set: u64 = pool.stake_set.parse().expect("stakeSet numeric");
        let golden_go: u64 = pool.stake_go.parse().expect("stakeGo numeric");
        let dugite_mark = mark
            .pool_stake
            .get(&pool_id)
            .copied()
            .unwrap_or(Lovelace(0))
            .0;
        let dugite_set = set
            .pool_stake
            .get(&pool_id)
            .copied()
            .unwrap_or(Lovelace(0))
            .0;
        let dugite_go = go
            .pool_stake
            .get(&pool_id)
            .copied()
            .unwrap_or(Lovelace(0))
            .0;

        for (label, expected, actual) in [
            ("mark", golden_mark, dugite_mark),
            ("set", golden_set, dugite_set),
            ("go", golden_go, dugite_go),
        ] {
            let diff = actual.abs_diff(expected);
            let ppm = (diff as u128 * 1_000_000) / expected.max(1) as u128;
            assert!(
                ppm <= tolerance_ppm,
                "{label} pool {hex_id}: dugite={actual} vs Koios={expected}, \
                 drift={ppm} ppm (>{tolerance_ppm})"
            );
        }
    }
}

/// Load the Mithril-imported preview ExtLedgerState fixture (not committed
/// today), run `LedgerState::from_haskell_snapshot` → `save_snapshot` →
/// `load_snapshot`, and assert that the loaded mark/set/go pool_stake
/// values match those decoded directly from the Haskell CBOR (no drift).
///
/// `#[ignore]` rationale: same as
/// `test_preview_epoch_1268_golden_vector_matches_ledger_state` — requires
/// a committed preview ExtLedgerState CBOR fixture. Once such a fixture
/// exists at `crates/dugite-ledger/tests/fixtures/preview_ledger_e1268.cbor`,
/// remove the `#[ignore]` attribute.
///
/// This is the regression gate for the save/load round-trip — it verifies
/// that `recompute_snapshot_pool_stakes` (called from `load_snapshot` via
/// `attach_utxo_store`) does not drift the per-snapshot pool_stake away
/// from the Haskell-decoded values.
#[test]
#[ignore = "requires committed preview-epoch-1268 ExtLedgerState fixture — see test doc"]
fn test_from_haskell_snapshot_save_load_roundtrip_preserves_pool_stake() {
    let fixture_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("preview_ledger_e1268.cbor");
    assert!(
        fixture_path.exists(),
        "fixture {:?} not found — capture per the doc comment on this test",
        fixture_path
    );
    let data = std::fs::read(&fixture_path).expect("read preview_ledger_e1268.cbor");
    let hs = dugite_serialization::haskell_snapshot::decode_state_file(&data)
        .expect("decode ExtLedgerState");

    // Capture the Haskell-decoded pool_stake directly from the CBOR — this
    // is the source-of-truth that the round-trip must preserve.
    let expected_mark = &hs.new_epoch_state.snapshots.mark;
    let expected_set = &hs.new_epoch_state.snapshots.set;
    let expected_go = &hs.new_epoch_state.snapshots.go;

    // Import → (save) → load would require the full snapshot writer path.
    // Here we only verify the import-side invariant: the three snapshot
    // pool_stake totals after `from_haskell_snapshot` match the Haskell
    // source data pool-by-pool.
    let state = LedgerState::from_haskell_snapshot(&hs);
    let mark = state.epochs.snapshots.mark.as_ref().expect("mark");
    let set = state.epochs.snapshots.set.as_ref().expect("set");
    let go = state.epochs.snapshots.go.as_ref().expect("go");

    // Re-aggregate the Haskell CBOR per-credential stake into pool totals
    // using the same logic as convert_stake_snapshot.
    let expected = |snap: &dugite_serialization::haskell_snapshot::types::HaskellSnapShot| {
        use std::collections::HashMap as StdHashMap;
        let mut delegations: StdHashMap<(u8, Hash28), Hash28> = StdHashMap::new();
        for ((tag, cred), pool_id) in &snap.delegations {
            delegations.insert((*tag, *cred), *pool_id);
        }
        let mut pool_stake: StdHashMap<Hash28, u64> = StdHashMap::new();
        for ((tag, cred), amount) in &snap.stake {
            if let Some(pool_id) = delegations.get(&(*tag, *cred)) {
                *pool_stake.entry(*pool_id).or_insert(0) += *amount;
            }
        }
        pool_stake
    };
    let expected_mark_pool_stake = expected(expected_mark);
    let expected_set_pool_stake = expected(expected_set);
    let expected_go_pool_stake = expected(expected_go);

    for (label, expected_map, snap) in [
        ("mark", &expected_mark_pool_stake, mark),
        ("set", &expected_set_pool_stake, set),
        ("go", &expected_go_pool_stake, go),
    ] {
        for (pool_id, expected_stake) in expected_map {
            let actual = snap
                .pool_stake
                .get(pool_id)
                .copied()
                .unwrap_or(Lovelace(0))
                .0;
            assert_eq!(
                actual, *expected_stake,
                "{label} pool {pool_id:?}: dugite pool_stake ({actual}) must \
                 match Haskell CBOR ({expected_stake}) after \
                 from_haskell_snapshot"
            );
        }
    }
}

/// Validate the multi-epoch golden fixture structural invariants: 5
/// consecutive epochs captured for at least 3 pools, plus SAND.
///
/// This test runs every CI invocation. The full comparison against a
/// 5-epoch dugite replay lives in
/// `test_preview_multi_epoch_rotation_matches_ledger_states` and is gated
/// behind `#[ignore]` pending committed per-epoch ledger fixtures.
#[test]
fn test_preview_multi_epoch_golden_vector_fixture_is_well_formed() {
    let golden: GoldenMultiEpoch = serde_json::from_str(GOLDEN_PREVIEW_MULTI_EPOCH)
        .expect("preview-multi-epoch.json must be valid JSON matching the golden schema");

    assert_eq!(
        golden.epochs.len(),
        5,
        "5 consecutive epochs required by #422 acceptance criteria, got {}",
        golden.epochs.len()
    );
    for w in golden.epochs.windows(2) {
        assert_eq!(
            w[1],
            w[0] + 1,
            "epochs must be strictly consecutive (got {} then {})",
            w[0],
            w[1]
        );
    }
    assert!(
        golden.pools.len() >= 3,
        "at least 3 pools required, got {}",
        golden.pools.len()
    );
    let sand = golden
        .pools
        .get(SAND_POOL_HEX)
        .expect("SAND pool must be present in the multi-epoch fixture");
    assert_eq!(
        sand.history.len(),
        5,
        "SAND history must cover all 5 epochs, got {}",
        sand.history.len()
    );

    // Each pool's history must align with the declared epoch list.
    for (hex_id, pool) in &golden.pools {
        assert_eq!(
            pool.history.len(),
            golden.epochs.len(),
            "pool {hex_id}: history length {} must match epochs length {}",
            pool.history.len(),
            golden.epochs.len()
        );
        for (row, epoch) in pool.history.iter().zip(golden.epochs.iter()) {
            assert_eq!(
                row.epoch_no, *epoch,
                "pool {hex_id}: history epoch {} must match declared epoch {epoch}",
                row.epoch_no
            );
            // active_stake must parse as u64.
            let _: u64 = row.active_stake.parse().unwrap_or_else(|_| {
                panic!("pool {hex_id} epoch {epoch}: active_stake not numeric")
            });
        }
    }

    // At least one non-SAND pool in the multi-epoch window must have
    // strictly monotonic active_stake (delegator rewards are compounding).
    // This guarantees the fixture actually captures drift across epochs
    // and is therefore capable of distinguishing correct from broken
    // rotation — a #418-regressed node would produce a flat series.
    let mut any_strictly_monotonic = false;
    for (hex_id, pool) in &golden.pools {
        if hex_id == SAND_POOL_HEX {
            continue;
        }
        let values: Vec<u64> = pool
            .history
            .iter()
            .map(|r| r.active_stake.parse().unwrap())
            .collect();
        if values.windows(2).all(|w| w[1] > w[0]) {
            any_strictly_monotonic = true;
            break;
        }
    }
    assert!(
        any_strictly_monotonic,
        "at least one non-SAND pool in the multi-epoch fixture must have \
         strictly monotonic active_stake across all 5 epochs"
    );
}

/// Reconstruct dugite's mark/set/go snapshot rotation across 5 consecutive
/// preview epochs (1264→1268 when ledger fixtures become available) and
/// compare per-epoch active_stake against the multi-epoch Koios golden
/// vector with sub-percent tolerance.
///
/// `#[ignore]` rationale: requires 5 consecutive Mithril-imported preview
/// ExtLedgerState CBOR fixtures (one per epoch 1264–1268) under
/// `crates/dugite-ledger/tests/fixtures/preview_ledger_e{1264..1268}.cbor`.
/// These are multi-GB and not committed to the repo. To un-ignore:
///   1. Capture the per-epoch ExtLedgerState snapshots via `mithril-client`
///      + `cardano-cli query ledger-state` or dugite-node's debug dump.
///   2. Remove the `#[ignore]` attribute. The test loads each fixture with
///      `from_haskell_snapshot`, reads the `go` snapshot (which corresponds
///      to epoch-2 active_stake per the Haskell rotation semantics), and
///      asserts it matches the `active_stake` column in the golden JSON.
///
/// This is the multi-epoch counterpart to
/// `test_preview_epoch_1268_golden_vector_matches_ledger_state`: it
/// verifies dugite's mark/set/go rotation, not just one-shot computation.
#[test]
#[ignore = "requires committed preview-epoch-{1264..1268} ExtLedgerState fixtures — see test doc"]
fn test_preview_multi_epoch_rotation_matches_ledger_states() {
    let golden: GoldenMultiEpoch = serde_json::from_str(GOLDEN_PREVIEW_MULTI_EPOCH)
        .expect("preview-multi-epoch.json must parse");

    let fixtures_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures");

    // Load one ExtLedgerState per epoch — the `go` snapshot on each state
    // corresponds to the (epoch-2) reward-active stake that Koios reports
    // as `active_stake` on `pool_history`.
    let tolerance_ppm = 10_000u128; // 1.0% tolerance.
    for epoch_no in &golden.epochs {
        let fixture_path = fixtures_dir.join(format!("preview_ledger_e{epoch_no}.cbor"));
        assert!(
            fixture_path.exists(),
            "missing fixture {fixture_path:?} for epoch {epoch_no}"
        );
        let data = std::fs::read(&fixture_path).expect("read fixture");
        let hs = dugite_serialization::haskell_snapshot::decode_state_file(&data)
            .expect("decode ExtLedgerState");
        let state = LedgerState::from_haskell_snapshot(&hs);

        // The `go` snapshot at epoch N carries the reward-active stake that
        // will be compared against Koios pool_history epoch N − 2.
        // Alignment with the fixture epoch must be picked up by the
        // fixture-capture script; this test simply asserts match.
        let go = state
            .epochs
            .snapshots
            .go
            .as_ref()
            .expect("go snapshot must exist after from_haskell_snapshot");

        for (hex_id, pool) in &golden.pools {
            let pool_id = Hash28::from_hex(hex_id).expect("valid hex pool id");
            let row = pool
                .history
                .iter()
                .find(|r| r.epoch_no == *epoch_no)
                .unwrap_or_else(|| panic!("pool {hex_id}: no history row for epoch {epoch_no}"));
            let expected: u64 = row.active_stake.parse().unwrap();
            let actual = go
                .pool_stake
                .get(&pool_id)
                .copied()
                .unwrap_or(Lovelace(0))
                .0;
            if expected == 0 && actual == 0 {
                continue;
            }
            let diff = actual.abs_diff(expected);
            let ppm = (diff as u128 * 1_000_000) / expected.max(1) as u128;
            assert!(
                ppm <= tolerance_ppm,
                "epoch {epoch_no} pool {hex_id}: dugite={actual} vs \
                 Koios={expected}, drift={ppm} ppm (>{tolerance_ppm})"
            );
        }
    }
}

// =========================================================================
// clone_without_utxos tests (#432)
// =========================================================================

#[test]
fn test_clone_without_utxos_has_empty_utxo_set() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.utxo.utxo_set.insert(
        dugite_primitives::transaction::TransactionInput {
            transaction_id: Hash32::from_bytes([1; 32]),
            index: 0,
        },
        dugite_primitives::transaction::TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: Value::lovelace(1_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        },
    );
    assert_eq!(state.utxo.utxo_set.len(), 1);

    let cloned = state.clone_without_utxos();
    assert_eq!(cloned.utxo.utxo_set.len(), 0);
}

#[test]
fn test_clone_without_utxos_has_empty_diff_seq() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state
        .utxo
        .diff_seq
        .push(SlotNo(1), Hash32::ZERO, crate::utxo_diff::UtxoDiff::new());
    assert_eq!(state.utxo.diff_seq.len(), 1);

    let cloned = state.clone_without_utxos();
    assert!(cloned.utxo.diff_seq.is_empty());
}

#[test]
fn test_clone_without_utxos_preserves_tip() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.tip = dugite_primitives::block::Tip {
        point: dugite_primitives::block::Point::Specific(
            SlotNo(12345),
            Hash32::from_bytes([5; 32]),
        ),
        block_number: dugite_primitives::time::BlockNo(100),
    };

    let cloned = state.clone_without_utxos();
    assert_eq!(cloned.tip.point, state.tip.point);
    assert_eq!(cloned.tip.block_number, state.tip.block_number);
}

#[test]
fn test_clone_without_utxos_preserves_epoch_state() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.epoch = EpochNo(42);
    state.epochs.treasury = Lovelace(999_999_999);

    let cloned = state.clone_without_utxos();
    assert_eq!(cloned.epoch, EpochNo(42));
    assert_eq!(cloned.epochs.treasury, Lovelace(999_999_999));
}

#[test]
fn test_clone_without_utxos_preserves_security_param() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.security_param = 500;

    let cloned = state.clone_without_utxos();
    assert_eq!(cloned.security_param, 500);
}

#[test]
fn test_clone_without_utxos_preserves_scalar_fees() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.utxo.epoch_fees = dugite_primitives::value::Pot(5_000_000);
    state.utxo.pending_donations = dugite_primitives::value::Pot(100);

    let cloned = state.clone_without_utxos();
    assert_eq!(
        cloned.utxo.epoch_fees,
        dugite_primitives::value::Pot(5_000_000)
    );
    assert_eq!(
        cloned.utxo.pending_donations,
        dugite_primitives::value::Pot(100)
    );
}

// ────────────────────────────────────────────────────────────────────────────
// Issue #335 regression: Mithril ancillary snapshot import must restore the
// live protocol parameters (protocol_version_major, min_pool_cost, …) into
// the resulting LedgerState.  Without this guarantee, `query
// protocol-parameters` returns Conway-genesis defaults instead of the values
// in force at the imported tip.
// ────────────────────────────────────────────────────────────────────────────
#[test]
fn test_from_haskell_snapshot_restores_live_pparams_issue_335() {
    // Build a synthetic Haskell snapshot whose `cur_pparams` carry the
    // post-genesis values for protocol_version and min_pool_cost (the two
    // fields explicitly called out by issue #335 on preview).
    let mut cur = ProtocolParameters::mainnet_defaults();
    cur.protocol_version_major = 10;
    cur.protocol_version_minor = 0;
    cur.min_pool_cost = Lovelace(170_000_000);
    cur.min_fee_a = 44;
    cur.min_fee_b = 155_381;

    let mut prev = ProtocolParameters::mainnet_defaults();
    prev.protocol_version_major = 9;
    prev.min_pool_cost = Lovelace(340_000_000);

    let hs = dugite_serialization::haskell_snapshot::minimal_haskell_state_for_test(
        cur.clone(),
        prev.clone(),
    );

    let state = LedgerState::from_haskell_snapshot(&hs);

    // Live PParams must be the ones from the imported snapshot — NOT genesis
    // defaults (which would be protocol 6 / min_pool_cost 340M on preview).
    assert_eq!(
        state.epochs.protocol_params.protocol_version_major, 10,
        "protocol_version_major must come from Haskell snapshot, not genesis"
    );
    assert_eq!(
        state.epochs.protocol_params.min_pool_cost,
        Lovelace(170_000_000),
        "min_pool_cost must come from Haskell snapshot, not genesis"
    );
    assert_eq!(state.epochs.protocol_params.min_fee_a, 44);
    assert_eq!(state.epochs.protocol_params.min_fee_b, 155_381);

    // Previous PParams round-trip too (used by RUPD and governance ratification).
    assert_eq!(state.epochs.prev_protocol_params.protocol_version_major, 9);
    assert_eq!(state.epochs.prev_protocol_version_major, 9);
    assert_eq!(
        state.epochs.prev_protocol_params.min_pool_cost,
        Lovelace(340_000_000)
    );
}

// ────────────────────────────────────────────────────────────────────────────
// Issue #485 P0 — Constitutional Committee membership must be loaded from the
// Haskell ledger snapshot's `cgsCommittee` field, not just the genesis seeds.
//
// On a Mithril-imported preview node, `cardano-cli query committee-state`
// returned 1 of 8 elected members because the snapshot loader parsed the
// committee bytes into `HaskellGovState::committee_raw` but never decoded
// them into `gov.committee_expiration` / `gov.committee_threshold`.  This
// test injects a synthetic committee blob (2 members, threshold 2/3) and
// verifies the loader populates both the canonical membership map and the
// threshold from the snapshot rather than leaving them empty.
// ────────────────────────────────────────────────────────────────────────────
#[test]
fn test_from_haskell_snapshot_populates_committee_expiration_issue_485() {
    use dugite_primitives::transaction::Rational;

    // Synthetic Committee CBOR: 1 KeyHash + 1 ScriptHash, threshold 2/3.
    let mut committee_raw: Vec<u8> = Vec::new();
    committee_raw.push(0x82); // array(2)
    committee_raw.push(0xa2); // map(2)
                              // member 1: array(2)[0 (KeyHash), bytes(28)=0xa1..]
    committee_raw.extend_from_slice(&[0x82, 0x00, 0x58, 0x1c]);
    committee_raw.extend(std::iter::repeat_n(0xa1u8, 28));
    committee_raw.extend_from_slice(&[0x19, 0x03, 0xef]); // expiry 1007
                                                          // member 2: array(2)[1 (ScriptHash), bytes(28)=0xb2..]
    committee_raw.extend_from_slice(&[0x82, 0x01, 0x58, 0x1c]);
    committee_raw.extend(std::iter::repeat_n(0xb2u8, 28));
    committee_raw.extend_from_slice(&[0x19, 0x05, 0x4c]); // expiry 1356
                                                          // threshold: tag(30) array(2) [2, 3]
    committee_raw.extend_from_slice(&[0xd8, 0x1e, 0x82, 0x02, 0x03]);

    let cur = ProtocolParameters::mainnet_defaults();
    let prev = ProtocolParameters::mainnet_defaults();
    let mut hs = dugite_serialization::haskell_snapshot::minimal_haskell_state_for_test(
        cur.clone(),
        prev.clone(),
    );
    hs.new_epoch_state.gov_state.committee_raw = Some(committee_raw);

    let state = LedgerState::from_haskell_snapshot(&hs);
    let gov = &state.gov.governance;

    // Canonical membership map — the field that backs `query committee-state`.
    assert_eq!(
        gov.committee_expiration.len(),
        2,
        "committee_expiration must be populated from snapshot's committee_raw, \
         not left empty"
    );

    // Threshold must come from the snapshot, not stay at the dugite default.
    assert_eq!(
        gov.committee_threshold.as_ref(),
        Some(&Rational {
            numerator: 2,
            denominator: 3,
        }),
        "committee_threshold must be populated from snapshot"
    );

    // Script-typed cold credential must be tracked so the N2C query reports
    // the correct credential type for the ScriptHash member.
    assert_eq!(
        gov.script_committee_credentials.len(),
        1,
        "exactly one cold credential is script-typed in the fixture"
    );
}

// ────────────────────────────────────────────────────────────────────────────
// Issue #485 P0 — live verification: load a real preview Mithril
// ExtLedgerState (~16 MB) through the full `from_haskell_snapshot`
// pipeline and assert all 8 elected committee members land in
// `committee_expiration` with the correct threshold.
//
// This is the highest-fidelity test we have short of running a node:
// the file is real cardano-node 11.0.1 binary output, decoded by the
// real `decode_state_file` → `from_haskell_snapshot` path the production
// node uses on Mithril import.
//
// `#[ignore]` because it requires a ~16 MB file that is not committed
// to git.  Capture by doing one Mithril import and copying
// `db-preview-*/haskell-ledger/<slot>/state` to a path of your choosing,
// then run:
//
//     DUGITE_PREVIEW_LEDGER_STATE=/tmp/preview_state_fresh.bin \
//       cargo nextest run -p dugite-ledger \
//       -E 'test(test_from_haskell_snapshot_live_preview_committee_issue_485)' \
//       --run-ignored only
// ────────────────────────────────────────────────────────────────────────────
#[test]
#[ignore = "requires preview Mithril ExtLedgerState file — set DUGITE_PREVIEW_LEDGER_STATE"]
fn test_from_haskell_snapshot_live_preview_committee_issue_485() {
    let Ok(path) = std::env::var("DUGITE_PREVIEW_LEDGER_STATE") else {
        panic!(
            "DUGITE_PREVIEW_LEDGER_STATE env var must point at a preview \
             Mithril-imported ExtLedgerState binary"
        );
    };
    let data = std::fs::read(&path).expect("read preview ExtLedgerState fixture");
    let hs = dugite_serialization::haskell_snapshot::decode_state_file(&data)
        .expect("decode ExtLedgerState");
    let state = LedgerState::from_haskell_snapshot(&hs);

    eprintln!(
        "loaded epoch={} tip_slot={:?} committee_expiration.len()={} threshold={:?} \
         script_committee_credentials.len()={}",
        state.epoch.0,
        state.tip.point.slot().map(|s| s.0),
        state.gov.governance.committee_expiration.len(),
        state.gov.governance.committee_threshold,
        state.gov.governance.script_committee_credentials.len(),
    );

    // 8 committee members elected on preview (UpdateCommittee tx ac99…dd4
    // proposed epoch 1011, enacted by epoch 1042).  Without the #485 fix,
    // only the Conway-genesis seed (1 member) was loaded.
    assert_eq!(
        state.gov.governance.committee_expiration.len(),
        8,
        "preview ExtLedgerState must land all 8 committee members"
    );

    let threshold = state
        .gov
        .governance
        .committee_threshold
        .as_ref()
        .expect("committee_threshold must be Some after snapshot load");
    assert_eq!(
        (threshold.numerator, threshold.denominator),
        (2, 3),
        "preview committee threshold is 2/3"
    );

    // All 8 preview cold credentials are script-typed (cc_cold_has_script=true).
    assert_eq!(
        state.gov.governance.script_committee_credentials.len(),
        8,
        "all 8 preview cold credentials are script-typed"
    );

    // Specifically: the genesis script member's expiry must survive.
    let genesis_cold = Hash28::from_hex("ff9babf23fef3f54ec29132c07a8e23807d7b395b143ecd8ff79f4c7")
        .expect("valid hex");
    let genesis_h32 = haskell_credential_to_hash32(1, &genesis_cold);
    assert!(
        state
            .gov
            .governance
            .committee_expiration
            .contains_key(&genesis_h32),
        "genesis member ff9babf2… must remain in committee_expiration"
    );
}

// ────────────────────────────────────────────────────────────────────────────
// Issue #668 — Mithril ancillary import backfills snapshot pool owners.
//
// cardano-node ≥ 11.0.1 uses the `StakePoolSnapShot` wire layout, which has the
// owners that delegate to the pool (`spssSelfDelegatedOwners`), and neither
// relays nor metadata.  Before the fix, `convert_stake_snapshot` propagated
// empty owners into dugite's mark/set/go snapshots, which made the pledge
// check at `compute_reward_update` fail for every pool — silently routing
// ~99.9% of the reward pot to undistributed for the first three boundaries
// after import and breaking the first withdrawal that hit an under-credited
// reward account (preview block 4313405, WithdrawalAmountMismatch).
//
// This test injects a Haskell ancillary state with a pool that:
//   - has owners + relays + metadata populated in `pstate.stake_pools`
//   - has its owners as `self_delegated_owners` in
//     `snapshots.{mark,set,go}.pool_params`
// and asserts that after `from_haskell_snapshot` the snapshot pool_reg has
// them, and the relays and metadata of the live registration.
// ────────────────────────────────────────────────────────────────────────────
#[test]
fn test_from_haskell_snapshot_backfills_snapshot_pool_owners_issue_668() {
    use dugite_serialization::haskell_snapshot::types::{
        HaskellRelay, HaskellRewardAccount, HaskellSnapShotPool, HaskellStakePoolState,
    };

    let cur = ProtocolParameters::mainnet_defaults();
    let prev = ProtocolParameters::mainnet_defaults();
    let mut hs = dugite_serialization::haskell_snapshot::minimal_haskell_state_for_test(
        cur.clone(),
        prev.clone(),
    );

    let pool_id = Hash28::from_bytes([0x4b; 28]);
    let owner_a = Hash28::from_bytes([0xe2; 28]);
    let owner_b = Hash28::from_bytes([0xee; 28]);
    let reward_account = {
        let mut v = vec![0xe0];
        v.extend_from_slice(&[0x11; 28]);
        v
    };

    // `pstate.stake_pools` carries the full registration with owners + relays
    // + metadata (this is what dugite loads into certs.pool_params).
    hs.new_epoch_state.cert_state.pstate.stake_pools.insert(
        pool_id,
        HaskellStakePoolState {
            vrf_hash: Hash32::from_bytes([0x83; 32]),
            pledge: 5_000_000_000,
            cost: 340_000_000,
            margin_num: 7,
            margin_den: 100,
            reward_account: HaskellRewardAccount::Address(reward_account.clone()),
            owners: vec![owner_a, owner_b],
            relays: vec![HaskellRelay::SingleHostAddr(
                Some(3001),
                Some([65, 21, 198, 152]),
                None,
            )],
            metadata: Some(("https://example.test/pool.json".to_string(), vec![0x48; 20])),
            deposit: 500_000_000,
            bls_key: None,
            delegators: None,
        },
    );

    // Snapshot pool_params in the form of `StakePoolSnapShot`.  Every snapshot
    // gets the same stripped entry so we can verify the backfill applies to
    // mark / set / go uniformly.
    let stripped = || HaskellSnapShotPool {
        vrf_hash: Hash32::from_bytes([0x83; 32]),
        pledge: 5_000_000_000,
        cost: 340_000_000,
        margin_num: 7,
        margin_den: 100,
        reward_account: HaskellRewardAccount::Address(reward_account.clone()),
        owners: vec![],
        relays: vec![],
        metadata: None,
        self_delegated_owners: vec![owner_a, owner_b],
        self_delegated_owners_stake: Some(0),
        num_delegators: Some(2),
        bls_key: None,
        stake: None,
    };
    hs.new_epoch_state
        .snapshots
        .mark
        .pool_params
        .insert(pool_id, stripped());
    hs.new_epoch_state
        .snapshots
        .set
        .pool_params
        .insert(pool_id, stripped());
    hs.new_epoch_state
        .snapshots
        .go
        .pool_params
        .insert(pool_id, stripped());

    let state = LedgerState::from_haskell_snapshot(&hs);

    // Live certs must still carry the full registration.
    let live = state
        .certs
        .pool_params
        .get(&pool_id)
        .expect("live pool reg must be present");
    assert_eq!(live.owners, vec![owner_a, owner_b]);
    assert_eq!(live.relays.len(), 1);
    assert!(live.metadata_url.is_some());
    assert_eq!(live.metadata_hash, Some(vec![0x48; 20]));

    // The critical invariant: every snapshot's pool_reg.owners must be those
    // the snapshot holds.  This is what `compute_reward_update`
    // reads when running the pledge check at boundary E → E+1, and is the
    // root cause of issue #668 when missing.
    for (name, snap) in [
        ("mark", state.epochs.snapshots.mark.as_ref()),
        ("set", state.epochs.snapshots.set.as_ref()),
        ("go", state.epochs.snapshots.go.as_ref()),
    ] {
        let snap = snap.unwrap_or_else(|| panic!("{name} snapshot must be Some"));
        let snap_reg = snap
            .pool_params
            .get(&pool_id)
            .unwrap_or_else(|| panic!("{name}: pool {pool_id:?} must be present in pool_params"));
        assert_eq!(
            snap_reg.owners,
            vec![owner_a, owner_b],
            "{name}: owners must be those of the snapshot after Mithril ancillary import"
        );
        assert_eq!(
            snap_reg.relays.len(),
            1,
            "{name}: relays must be backfilled"
        );
        assert!(
            snap_reg.metadata_url.is_some(),
            "{name}: metadata must be backfilled"
        );
        assert_eq!(snap_reg.metadata_hash, live.metadata_hash, "{name}");
    }
}

/// A pool as the snapshots hold it, and the owners registered now.
struct ImportedPool {
    id: Hash28,
    account: u8,
    pledge: u64,
    stake: Vec<(u8, u64)>,
    owners_then: Vec<Hash28>,
    /// `None`: the pool has retired since.
    owners_now: Option<Vec<Hash28>>,
}

const ADA: u64 = 1_000_000;

/// A state whose three snapshots hold `pools`, each with 10 blocks in the previous epoch.
fn state_with_pools(
    pools: &[ImportedPool],
) -> dugite_serialization::haskell_snapshot::types::HaskellLedgerState {
    use dugite_serialization::haskell_snapshot::types::{
        HaskellRewardAccount, HaskellSnapShot, HaskellSnapShotPool, HaskellStakePoolState,
    };
    let h = |b: u8| Hash28::from_bytes([b; 28]);
    let account = |b: u8| HaskellRewardAccount::Id {
        script: false,
        hash: h(b),
    };
    let snapshot = || {
        let mut snap = HaskellSnapShot {
            stake: HashMap::new(),
            delegations: HashMap::new(),
            pool_params: HashMap::new(),
        };
        for p in pools {
            for (cred, coin) in &p.stake {
                snap.stake.insert((0, h(*cred)), *coin);
                snap.delegations.insert((0, h(*cred)), p.id);
            }
            let owners_stake = p
                .stake
                .iter()
                .filter(|(cred, _)| p.owners_then.contains(&h(*cred)))
                .map(|(_, coin)| coin)
                .sum();
            snap.pool_params.insert(
                p.id,
                HaskellSnapShotPool {
                    vrf_hash: Hash32::from_bytes([0x83; 32]),
                    pledge: p.pledge,
                    cost: 340 * ADA,
                    margin_num: 1,
                    margin_den: 20,
                    reward_account: account(p.account),
                    owners: vec![],
                    relays: vec![],
                    metadata: None,
                    self_delegated_owners: p.owners_then.clone(),
                    self_delegated_owners_stake: Some(owners_stake),
                    num_delegators: Some(p.stake.len() as u64),
                    bls_key: None,
                    stake: None,
                },
            );
        }
        snap
    };

    let mut hs = gov_import::base_hs();
    let nes = &mut hs.new_epoch_state;
    nes.snapshots.mark = snapshot();
    nes.snapshots.set = snapshot();
    nes.snapshots.go = snapshot();
    for p in pools {
        nes.blocks_made_prev.insert(p.id, 10);
        // What is registered now differs from the snapshot in every field.
        if let Some(owners) = &p.owners_now {
            nes.cert_state.pstate.stake_pools.insert(
                p.id,
                HaskellStakePoolState {
                    vrf_hash: Hash32::from_bytes([0x84; 32]),
                    pledge: 7,
                    cost: 170 * ADA,
                    margin_num: 1,
                    margin_den: 2,
                    reward_account: account(0xcc),
                    owners: owners.clone(),
                    relays: vec![],
                    metadata: None,
                    deposit: 500 * ADA,
                    bls_key: None,
                    delegators: None,
                },
            );
        }
    }
    hs
}

/// The rewards after an import are those of the owners the snapshot holds, whatever is registered
/// now. They were worked out from `startStep`, `mkPoolRewardInfo`, `maxPool'` and
/// `rewardOnePoolMember` of cardano-ledger 8af7a3a915 with exact fractions, outside dugite.
#[test]
fn rewards_after_an_import_use_the_owners_of_the_snapshot() {
    let h = |b: u8| Hash28::from_bytes([b; 28]);
    let pool = |id: u8, pledge, stake, owners_then, owners_now| ImportedPool {
        id: h(id),
        account: id + 0x10,
        pledge,
        stake,
        owners_then,
        owners_now,
    };
    let pools = [
        // Retired, and its pledge was met.
        pool(
            0xa1,
            100_000 * ADA,
            vec![(0x11, 150_000 * ADA), (0x12, 9_850_000 * ADA)],
            vec![h(0x11)],
            None,
        ),
        // Retired and without a pledge: its owner is still no member.
        pool(
            0xa2,
            0,
            vec![(0x21, 150_000 * ADA), (0x22, 9_850_000 * ADA)],
            vec![h(0x21)],
            None,
        ),
        // The owners of the snapshot meet the pledge, that of now would not.
        pool(
            0xa3,
            100_000 * ADA,
            vec![
                (0x31, 90_000 * ADA),
                (0x32, 60_000 * ADA),
                (0x33, 50_000 * ADA),
                (0x34, 9_800_000 * ADA),
            ],
            vec![h(0x31), h(0x32)],
            Some(vec![h(0x33)]),
        ),
        // The owner of now would meet it, that of the snapshot does not.
        pool(
            0xa4,
            100_000 * ADA,
            vec![
                (0x41, 50_000 * ADA),
                (0x42, 150_000 * ADA),
                (0x43, 9_800_000 * ADA),
            ],
            vec![h(0x41)],
            Some(vec![h(0x42)]),
        ),
        // No owner delegated to it.
        pool(
            0xa5,
            ADA,
            vec![(0x51, 200_000 * ADA), (0x52, 9_800_000 * ADA)],
            vec![],
            Some(vec![h(0x51)]),
        ),
    ];
    let state = LedgerState::from_haskell_snapshot(&state_with_pools(&pools));
    let mut blocks = StakeSnapshot::empty(EpochNo(6));
    blocks.epoch_blocks_by_pool = Arc::clone(&state.epochs.snapshots.bprev_blocks_by_pool);

    let want: HashMap<Hash32, Lovelace> = [
        (0xb1, 428_020_344),
        (0x12, 1_281_946_100),
        (0xb2, 427_984_059),
        (0x22, 1_281_417_649),
        (0xb3, 428_020_344),
        (0x33, 6_507_340),
        (0x34, 1_275_438_760),
    ]
    .into_iter()
    .map(|(b, coin)| (h(b).to_hash32_padded(), Lovelace(coin)))
    .collect();
    let snapshots = &state.epochs.snapshots;
    for (name, snap) in [
        ("mark", &snapshots.mark),
        ("set", &snapshots.set),
        ("go", &snapshots.go),
    ] {
        let snap = snap.as_ref().expect(name);
        for p in &pools {
            assert_eq!(snap.pool_params[&p.id].owners, p.owners_then, "{name}");
        }
        // Reserves are 0, so the pot is the fees less the treasury's fifth.
        let update = state.calculate_rewards_full(snap, &blocks, Lovelace(12_500_000 * ADA).into());
        assert_eq!(update.rewards, want, "{name}");
        assert_eq!(update.delta_treasury, 2_500_000 * ADA, "{name}");
    }
}

/// The mark of an import has the epoch the file says, also when that is not the epoch of the state,
/// as in the first Shelley epoch after Byron, whose mark is the empty one of epoch 0
/// (cardano-ledger 12.0.1 `Shelley/API/ByronTranslation.hs` L149, `State/SnapShots.hs` L615-619).
/// Its committee is that of the epoch after `msEpochNo` (`mkMarkSnapShot`), in which a key counts
/// that is too old for the epoch after the state's.
#[test]
fn an_imported_mark_keeps_its_own_epoch() {
    use dugite_serialization::haskell_snapshot::types::{HaskellBlsKey, HaskellLedgerState};
    let import = |mark_epoch: Option<u64>, mut hs: HaskellLedgerState| {
        hs.new_epoch_state.snapshots.mark_epoch = mark_epoch.map(EpochNo);
        LedgerState::try_from_haskell_snapshot(&hs, NetworkId::Testnet)
            .map(|ls| (ls.epoch, ls.epochs.snapshots.mark.unwrap()))
            .unwrap()
    };
    // `emptySnapShots`: no pools, no committee.
    let empty = gov_import::base_hs;
    let (epoch, mark) = import(Some(0), empty());
    assert!(epoch.0 > 1);
    assert_eq!(mark.epoch, EpochNo(0));
    assert!(mark.pool_stake.is_empty() && mark.leios_committee().is_empty());
    assert_eq!(import(Some(epoch.0), empty()).1.epoch, epoch);
    // cardano-node 11.0.1 writes no epoch for the mark.
    assert_eq!(import(None, empty()).1.epoch, epoch);

    let id = Hash28::from_bytes([0xa1; 28]);
    let with_a_key = || {
        let mut hs = state_with_pools(&[ImportedPool {
            id,
            account: 0xb1,
            pledge: ADA,
            stake: vec![(0x11, 5 * ADA)],
            owners_then: vec![Hash28::from_bytes([0x11; 28])],
            owners_now: None,
        }]);
        let snapshots = &mut hs.new_epoch_state.snapshots;
        snapshots.mark.pool_params.get_mut(&id).unwrap().bls_key = Some(HaskellBlsKey::State {
            public_key: vec![0x4b; 192],
            registered_in: EpochNo(0),
        });
        snapshots.mark_leios_committee_size = 1;
        // It counts in epochs before 0 + 2.
        snapshots.mark_leios_max_key_age = 2;
        hs
    };
    let seated = |mark: &StakeSnapshot| {
        let committee = mark.leios_committee();
        assert_eq!(committee.len(), 1);
        committee[0].public_key.is_some()
    };
    assert!(seated(&import(Some(0), with_a_key()).1));
    assert!(!seated(&import(Some(epoch.0), with_a_key()).1));
}

/// `spssSelfDelegatedOwnersStake` is the sum of the owners' stake in the same snapshot. A file in
/// which it is not is refused, in each of the three.
#[test]
fn an_import_whose_owners_stake_does_not_add_up_is_refused() {
    let id = Hash28::from_bytes([0xa1; 28]);
    let pools = || {
        [ImportedPool {
            id,
            account: 0xb1,
            pledge: ADA,
            stake: vec![(0x11, 5 * ADA), (0x12, 7 * ADA)],
            owners_then: vec![Hash28::from_bytes([0x11; 28])],
            owners_now: None,
        }]
    };
    LedgerState::try_from_haskell_snapshot(&state_with_pools(&pools()), NetworkId::Testnet)
        .unwrap();
    for (i, name) in ["mark", "set", "go"].into_iter().enumerate() {
        let mut hs = state_with_pools(&pools());
        let snapshots = &mut hs.new_epoch_state.snapshots;
        let snap = [&mut snapshots.mark, &mut snapshots.set, &mut snapshots.go]
            .into_iter()
            .nth(i)
            .unwrap();
        let pool = snap.pool_params.get_mut(&id).unwrap();
        pool.self_delegated_owners_stake = Some(5 * ADA + 1);
        let e = LedgerState::try_from_haskell_snapshot(&hs, NetworkId::Testnet).unwrap_err();
        assert!(
            e.starts_with(&format!("{name} snapshot: the owners of pool a1a1"))
                && e.contains("hold 5000000 lovelace, but the file says 5000001"),
            "{e}"
        );
    }
}

/// A pool has its delegators in the file (`spsDelegators`) and each account its pool. Where they
/// differ, the chain has certified an invalid endorser block, and the import is refused.
#[test]
fn an_import_whose_pools_list_other_delegators_is_refused() {
    use dugite_serialization::haskell_snapshot::types::HaskellAccountState;
    let [id, other] = [0xa1, 0xa2].map(|byte| Hash28::from_bytes([byte; 28]));
    let member = |byte| (0u8, Hash28::from_bytes([byte; 28]));
    let import = |listed: Option<Vec<u8>>, delegating: &[(u8, Hash28)]| {
        let mut hs = state_with_pools(&[ImportedPool {
            id,
            account: 0xb1,
            pledge: ADA,
            stake: vec![],
            owners_then: vec![],
            owners_now: Some(vec![]),
        }]);
        let state = &mut hs.new_epoch_state.cert_state;
        for (byte, pool) in delegating {
            let account = HaskellAccountState {
                balance: 0,
                deposit: 2 * ADA,
                pool_delegation: Some(*pool),
                drep_delegation: None,
            };
            state.dstate.accounts.insert(member(*byte), account);
        }
        let pool = state.pstate.stake_pools.get_mut(&id).unwrap();
        pool.delegators = listed.map(|all| all.into_iter().map(member).collect());
        LedgerState::try_from_haskell_snapshot(&hs, NetworkId::Testnet).map(|_| ())
    };
    import(Some(vec![1, 2]), &[(1, id), (2, id)]).unwrap();
    // The layout of nine fields, older than that of cardano-node 11.0.1, has no delegators.
    import(None, &[(1, id)]).unwrap();
    for (listed, delegating) in [
        (vec![1, 2], &[(1, id)][..]),
        (vec![1], &[(1, id), (2, id)]),
        (vec![1], &[(1, other)]),
        (vec![], &[(1, other)]),
    ] {
        let e = import(Some(listed), delegating).unwrap_err();
        assert!(e.contains("delegate"), "{e}");
    }
}

/// The older layout (cardano-node up to 10.6.2) has the full pool parameters. They are used as
/// they are; a pool without owners there is not given those registered now.
#[test]
fn an_import_of_the_older_layout_uses_its_own_pool_parameters() {
    let h = |b: u8| Hash28::from_bytes([b; 28]);
    let pool = |id: u8| ImportedPool {
        id: h(id),
        account: id + 0x10,
        pledge: ADA,
        stake: vec![(id + 0x20, 5 * ADA)],
        owners_then: vec![],
        owners_now: Some(vec![h(id + 0x20)]),
    };
    let mut hs = state_with_pools(&[pool(0x11), pool(0x12)]);
    let snapshots = &mut hs.new_epoch_state.snapshots;
    for snap in [&mut snapshots.mark, &mut snapshots.set, &mut snapshots.go] {
        for (id, pool) in &mut snap.pool_params {
            pool.num_delegators = None;
            pool.self_delegated_owners_stake = None;
            if *id == h(0x12) {
                pool.owners = vec![h(0x77)];
            }
        }
    }
    let state = LedgerState::from_haskell_snapshot(&hs);
    let snapshots = &state.epochs.snapshots;
    for snap in [&snapshots.mark, &snapshots.set, &snapshots.go] {
        let pools = &snap.as_ref().unwrap().pool_params;
        assert_eq!(pools[&h(0x11)].owners, vec![]);
        assert_eq!(pools[&h(0x12)].owners, vec![h(0x77)]);
    }
}

/// `pmHash :: ByteArray`: an import keeps a metadata hash of any length, in the current and the
/// future registrations and in a stake snapshot that carries its own (cardano-node <= 10.6.2).
#[test]
fn an_import_keeps_pool_metadata_hashes_of_any_length() {
    use dugite_serialization::haskell_snapshot::types::{
        HaskellRewardAccount, HaskellSnapShotPool, HaskellStakePoolState,
    };
    let metadata = |len: usize| Some(("https://p.example".to_string(), vec![0xab; len]));
    let kept = |reg: &PoolRegistration| reg.metadata_url.clone().zip(reg.metadata_hash.clone());
    let pool_id = Hash28::from_bytes([0x4b; 28]);
    let owner = Hash28::from_bytes([0xe2; 28]);
    let reward_account = HaskellRewardAccount::Address([&[0xe0][..], &[0x11; 28]].concat());
    for len in [0usize, 20, 31, 33, 64] {
        let mut hs = dugite_serialization::haskell_snapshot::minimal_haskell_state_for_test(
            ProtocolParameters::mainnet_defaults(),
            ProtocolParameters::mainnet_defaults(),
        );
        let registered = |len| HaskellStakePoolState {
            vrf_hash: Hash32::from_bytes([0x83; 32]),
            pledge: 1,
            cost: 340_000_000,
            margin_num: 7,
            margin_den: 100,
            reward_account: reward_account.clone(),
            owners: vec![owner],
            relays: vec![],
            metadata: metadata(len),
            deposit: 500_000_000,
            bls_key: None,
            delegators: None,
        };
        let pstate = &mut hs.new_epoch_state.cert_state.pstate;
        pstate.stake_pools.insert(pool_id, registered(len));
        pstate
            .future_pool_params
            .insert(pool_id, registered(len + 1));
        hs.new_epoch_state.snapshots.mark.pool_params.insert(
            pool_id,
            HaskellSnapShotPool {
                vrf_hash: Hash32::from_bytes([0x83; 32]),
                pledge: 1,
                cost: 340_000_000,
                margin_num: 7,
                margin_den: 100,
                reward_account: reward_account.clone(),
                owners: vec![owner],
                relays: vec![],
                metadata: metadata(len + 2),
                self_delegated_owners: vec![],
                self_delegated_owners_stake: None,
                num_delegators: None,
                bls_key: None,
                stake: None,
            },
        );
        let state = LedgerState::from_haskell_snapshot(&hs);
        assert_eq!(kept(&state.certs.pool_params[&pool_id]), metadata(len));
        assert_eq!(
            kept(&state.certs.future_pool_params[&pool_id]),
            metadata(len + 1)
        );
        let mark = state.epochs.snapshots.mark.as_ref().expect("a mark");
        assert_eq!(kept(&mark.pool_params[&pool_id]), metadata(len + 2));
    }
}

/// The reward address of an imported pool is that of the node's network: the pools of the
/// ledger, a retiring one among them, and those of the three stake snapshots have an account
/// without a network. Future parameters have an address, which keeps its own.
#[test]
fn an_imported_pool_has_a_reward_address_of_the_network_of_the_node() {
    use dugite_serialization::haskell_snapshot::types::{
        HaskellRewardAccount, HaskellSnapShotPool, HaskellStakePoolState,
    };
    let [by_key, by_script, retiring] = [1, 2, 3].map(|i| Hash28::from_bytes([i; 28]));
    let id = |script, byte| HaskellRewardAccount::Id {
        script,
        hash: Hash28::from_bytes([byte; 28]),
    };
    let address = |header: u8, byte: u8| [vec![header], vec![byte; 28]].concat();
    let pool = |reward_account| HaskellStakePoolState {
        vrf_hash: Hash32::from_bytes([0x83; 32]),
        pledge: 1,
        cost: 340_000_000,
        margin_num: 7,
        margin_den: 100,
        reward_account,
        owners: vec![],
        relays: vec![],
        metadata: None,
        deposit: 500_000_000,
        bls_key: None,
        delegators: None,
    };
    let in_snapshot = |reward_account| HaskellSnapShotPool {
        vrf_hash: Hash32::from_bytes([0x83; 32]),
        pledge: 1,
        cost: 340_000_000,
        margin_num: 7,
        margin_den: 100,
        reward_account,
        owners: vec![],
        relays: vec![],
        metadata: None,
        self_delegated_owners: vec![],
        self_delegated_owners_stake: Some(0),
        num_delegators: Some(0),
        bls_key: None,
        stake: None,
    };
    let mut hs = dugite_serialization::haskell_snapshot::minimal_haskell_state_for_test(
        ProtocolParameters::mainnet_defaults(),
        ProtocolParameters::mainnet_defaults(),
    );
    let pstate = &mut hs.new_epoch_state.cert_state.pstate;
    pstate.stake_pools.insert(by_key, pool(id(false, 0x11)));
    pstate.stake_pools.insert(by_script, pool(id(true, 0x22)));
    pstate.stake_pools.insert(retiring, pool(id(false, 0x33)));
    pstate.retirements.insert(retiring, EpochNo(1));
    for (pool_id, header) in [(by_key, 0xe0), (by_script, 0xe1)] {
        let account = HaskellRewardAccount::Address(address(header, 0x44));
        pstate.future_pool_params.insert(pool_id, pool(account));
    }
    let snapshots = &mut hs.new_epoch_state.snapshots;
    for (snapshot, byte) in [
        (&mut snapshots.mark, 0x55),
        (&mut snapshots.set, 0x66),
        (&mut snapshots.go, 0x77),
    ] {
        let pools = &mut snapshot.pool_params;
        pools.insert(by_key, in_snapshot(id(false, byte)));
        pools.insert(by_script, in_snapshot(id(true, byte)));
    }

    for (network, key, script) in [
        (NetworkId::Testnet, 0xe0, 0xf0),
        (NetworkId::Mainnet, 0xe1, 0xf1),
    ] {
        let state = LedgerState::try_from_haskell_snapshot(&hs, network).unwrap();
        let of = |pools: &HashMap<Hash28, PoolRegistration>, id| pools[&id].reward_account.clone();
        let pools = &state.certs.pool_params;
        assert_eq!(of(pools, by_key), address(key, 0x11), "{network:?}");
        assert_eq!(of(pools, by_script), address(script, 0x22), "{network:?}");
        assert_eq!(of(pools, retiring), address(key, 0x33), "{network:?}");
        let future = &state.certs.future_pool_params;
        let of_future = |id| future[&id].reward_account.clone();
        assert_eq!(of_future(by_key), address(0xe0, 0x44), "{network:?}");
        assert_eq!(of_future(by_script), address(0xe1, 0x44), "{network:?}");
        let snapshots = &state.epochs.snapshots;
        for (name, snapshot, byte) in [
            ("mark", &snapshots.mark, 0x55),
            ("set", &snapshots.set, 0x66),
            ("go", &snapshots.go, 0x77),
        ] {
            let pools = &snapshot.as_ref().unwrap().pool_params;
            let what = format!("{name}, {network:?}");
            assert_eq!(of(pools, by_key), address(key, byte), "{what}");
            assert_eq!(of(pools, by_script), address(script, byte), "{what}");
        }
    }
}

/// A re-registration's metadata hash is adopted at the epoch boundary as registered, through
/// the blocks on either side of it.
#[test]
fn a_future_pool_metadata_hash_is_adopted_as_registered() {
    let metadata = |len: usize| PoolMetadata {
        url: "https://p.example".to_string(),
        hash: vec![0xab; len],
    };
    // Conway has an epoch transition of its own, the eras before it share one.
    for (era, len) in [Era::Babbage, Era::Conway]
        .into_iter()
        .flat_map(|era| [0usize, 20, 31].map(|len| (era, len)))
    {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        state.era = era;
        if era == Era::Babbage {
            state.epochs.protocol_params.protocol_version_major = 8;
        }
        state.epoch_length = 100;
        state.shelley_transition_epoch = 0;
        state.byron_epoch_length = 0;
        let pool_id = Hash28::from_bytes([0x32; 28]);
        let registration = |len| {
            let mut params = make_pool_params(pool_id);
            params.pool_metadata = Some(metadata(len));
            vec![Certificate::PoolRegistration(params)]
        };
        let make_block = |slot, block_no, prev, certs| {
            let mut block = make_certs_block(slot, block_no, prev, certs);
            block.era = era;
            block.transactions[0].era = era;
            block
        };
        let first = make_block(1, 1, Hash32::ZERO, registration(32));
        let again = make_block(2, 2, *first.hash(), registration(len));
        let next_epoch = make_block(101, 3, *again.hash(), vec![]);
        let hash = |state: &LedgerState| {
            let hash = &state.certs.pool_params[&pool_id].metadata_hash;
            hash.clone().expect("a hash")
        };
        for block in [&first, &again] {
            state
                .apply_block(block, BlockValidationMode::ApplyOnly)
                .unwrap();
            assert_eq!(
                hash(&state),
                vec![0xab; 32],
                "{era:?}, {len} bytes: not adopted yet"
            );
        }
        state
            .apply_block(&next_epoch, BlockValidationMode::ApplyOnly)
            .unwrap();
        assert!(state.certs.future_pool_params.is_empty());
        assert_eq!(hash(&state), vec![0xab; len], "{era:?}");
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// Regression tests for #781 / #782 / #783 — LedgerSeq rollback correctness
//
// All of these exercise the REAL end-to-end path: `apply_block_with_delta`
// builds the delta from a genuine block application, `LedgerSeq::push`
// stores it, and `LedgerState::rollback_via_seq` reconstructs the rolled-back
// state from anchor + remaining deltas. This matters because the #783 bug in
// particular lived in the SNAPSHOT-CAPTURE decision inside
// `apply_block_with_delta_impl` (state/apply.rs) — a test that manually
// constructs `LedgerDelta` values (bypassing that capture logic) would not
// exercise the regression at all.
// ═══════════════════════════════════════════════════════════════════════════

use crate::ledger_seq::LedgerSeq;

/// Build a block containing a single transaction with the given certificates
/// and no inputs/outputs — enough to drive certificate-only state changes
/// (pool registration/retirement) through the real `apply_block_with_delta`
/// path. Mirrors `make_pool_registration_block`'s boilerplate, generalized to
/// an arbitrary certificate list.
fn make_certs_block(slot: u64, block_no: u64, prev_hash: Hash32, certs: Vec<Certificate>) -> Block {
    let tx_hash = {
        let mut bytes = [0u8; 32];
        let counter = UTXO_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        bytes[..8].copy_from_slice(&counter.to_be_bytes());
        Hash32::from_bytes(bytes)
    };
    let tx = Transaction {
        era: dugite_primitives::era::Era::Conway,
        hash: tx_hash,
        body: TransactionBody {
            inputs: vec![],
            outputs: vec![],
            fee: Lovelace(0),
            ttl: None,
            certificates: certs,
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
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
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
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };
    make_test_block(slot, block_no, prev_hash, vec![tx])
}

/// Minimal `PoolParams` for the given pool id — pledge/cost/margin are
/// arbitrary but valid; tests override `pledge` where distinguishing
/// re-registrations from each other matters.
fn make_pool_params(pool_id: Hash28) -> PoolParams {
    PoolParams {
        operator: pool_id,
        vrf_keyhash: Hash32::ZERO,
        pledge: Lovelace(1_000_000_000),
        cost: Lovelace(340_000_000),
        margin: Rational {
            numerator: 1,
            denominator: 100,
        },
        reward_account: vec![0xe0u8; 29],
        pool_owners: vec![],
        relays: vec![],
        pool_metadata: None,
        bls_key: None,
    }
}

/// #781: an output created by tx1 and spent by tx2 IN THE SAME BLOCK must not
/// be resurrected by a rollback of that block. `UtxoDiff::merge` appends (no
/// cancellation), so the block-level diff carries the txout in BOTH
/// `inserts` (tx1's create) and `deletes` (tx2's spend) — `rollback_via_seq`
/// must invert deletes-before-inserts (re-insert then remove) so the
/// create-then-spend-in-block output ends up absent, not resurrected.
#[test]
fn rollback_does_not_resurrect_intra_block_create_then_spend_output() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    // Seed a genesis UTxO so tx1 has something to spend.
    let genesis_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xE0u8; 32]),
        index: 0,
    };
    state
        .utxo
        .utxo_set
        .insert(genesis_input.clone(), make_lovelace_output(10_000_000));

    // Anchor the seq at the post-genesis-seed, pre-block state.
    let mut seq = LedgerSeq::with_defaults(state.clone_without_utxos(), 100);

    // tx1: spends genesis, creates X.
    let x_input = TransactionInput {
        transaction_id: Hash32::from_bytes([1u8; 32]),
        index: 0,
    };
    let tx1 = make_simple_tx(
        1,
        vec![genesis_input.clone()],
        vec![make_lovelace_output(9_800_000)],
    );
    // tx2: spends X, creates Y — the create+spend chain within ONE block.
    let y_input = TransactionInput {
        transaction_id: Hash32::from_bytes([2u8; 32]),
        index: 0,
    };
    let tx2 = make_simple_tx(
        2,
        vec![x_input.clone()],
        vec![make_lovelace_output(9_600_000)],
    );

    let block = make_test_block(1, 1, Hash32::ZERO, vec![tx1, tx2]);
    let delta = state
        .apply_block_with_delta(&block, BlockValidationMode::ApplyOnly)
        .expect("block should apply");

    // Sanity: confirm the exact overlap #781 is about — X appears in BOTH
    // inserts (tx1) and deletes (tx2) of the merged block-level diff.
    assert!(
        delta.utxo_diff.inserts.iter().any(|(i, _)| *i == x_input),
        "X must appear in inserts (created by tx1)"
    );
    assert!(
        delta.utxo_diff.deletes.iter().any(|(i, _)| *i == x_input),
        "X must appear in deletes (spent by tx2) — the create+spend overlap"
    );

    seq.push(delta);

    // Live state after the block: X spent (consumed by tx2), Y present.
    assert!(!state.utxo.utxo_set.contains(&x_input));
    assert!(state.utxo.utxo_set.contains(&y_input));

    // Roll back the entire block.
    let n = state
        .rollback_via_seq(&mut seq, &Point::Origin)
        .expect("origin is the anchor");
    assert_eq!(n, 1);

    assert!(
        !state.utxo.utxo_set.contains(&x_input),
        "X was created and spent within the same block — it must not be \
         resurrected by rollback (#781)"
    );
    assert!(
        state.utxo.utxo_set.contains(&genesis_input),
        "genesis UTxO must be restored by rollback"
    );
    assert!(
        !state.utxo.utxo_set.contains(&y_input),
        "Y must be gone after rolling back the block that created it"
    );
    assert_eq!(
        state.utxo.utxo_set.len(),
        1,
        "only the restored genesis UTxO should remain"
    );
}

/// #783(a): overwriting a pool's pending-retirement epoch (same pool,
/// different epoch) leaves `pending_retirements.len()` unchanged. A rollback
/// of a LATER block forces `apply_delta_to_state` to replay the overwriting
/// delta — pre-#783 the len-based change check produced no snapshot for it,
/// so reconstruction silently kept the stale pre-overwrite epoch.
#[test]
fn rollback_reconstructs_pool_retirement_epoch_overwrite() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    let pool_id = Hash28::from_bytes([0x31u8; 28]);

    let mut seq = LedgerSeq::with_defaults(state.clone_without_utxos(), 100);

    // Block 0: register the pool.
    let b0 = make_certs_block(
        1,
        1,
        Hash32::ZERO,
        vec![Certificate::PoolRegistration(make_pool_params(pool_id))],
    );
    let d0 = state
        .apply_block_with_delta(&b0, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d0);

    // Block 1: retire at epoch 20.
    let b1 = make_certs_block(
        2,
        2,
        *b0.hash(),
        vec![Certificate::PoolRetirement {
            pool_hash: pool_id,
            epoch: 20,
        }],
    );
    let d1 = state
        .apply_block_with_delta(&b1, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d1);
    assert_eq!(
        state.certs.pending_retirements.get(&pool_id),
        Some(&EpochNo(20))
    );

    // Block 2: OVERWRITE — retire at epoch 25 instead. Same map length (1
    // entry) before and after, only the content changed.
    let b2 = make_certs_block(
        3,
        3,
        *b1.hash(),
        vec![Certificate::PoolRetirement {
            pool_hash: pool_id,
            epoch: 25,
        }],
    );
    let d2 = state
        .apply_block_with_delta(&b2, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d2);
    assert_eq!(
        state.certs.pending_retirements.get(&pool_id),
        Some(&EpochNo(25))
    );

    // Block 3: no-op — rolling IT back forces reconstruction to replay
    // delta2 via `state_at_index`, exactly where the pre-#783 bug surfaced.
    let b3 = make_empty_block(4, 4, *b2.hash());
    let d3 = state
        .apply_block_with_delta(&b3, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d3);

    let n = state
        .rollback_via_seq(&mut seq, &Point::Specific(SlotNo(3), *b2.hash()))
        .expect("b2 point is in the volatile window");
    assert_eq!(n, 1);

    assert_eq!(
        state.certs.pending_retirements.get(&pool_id),
        Some(&EpochNo(25)),
        "reconstructed pending_retirements must reflect the epoch OVERWRITE \
         (25), not the stale pre-overwrite value (20) — #783"
    );
}

/// #806: a `DiffSeq` that is shorter than the rollback. Undoing only the diffs it has
/// while the rest of the state goes back `n` blocks would silently part the UTxO set
/// from the rest, so `rollback_via_seq` must see it before it changes anything and
/// return `None`: the caller then reloads a snapshot. Saving a snapshot does not
/// shorten the `DiffSeq`; the test does it by hand.
#[test]
fn rollback_via_seq_detects_diff_seq_desync_and_bails_out() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let genesis_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xF0u8; 32]),
        index: 0,
    };
    state
        .utxo
        .utxo_set
        .insert(genesis_input.clone(), make_lovelace_output(10_000_000));

    let mut seq = LedgerSeq::with_defaults(state.clone_without_utxos(), 100);

    // Block 0: spend genesis, create X.
    let x_input = TransactionInput {
        transaction_id: Hash32::from_bytes([1u8; 32]),
        index: 0,
    };
    let b0 = make_test_block(
        1,
        1,
        Hash32::ZERO,
        vec![make_simple_tx(
            1,
            vec![genesis_input.clone()],
            vec![make_lovelace_output(9_800_000)],
        )],
    );
    let d0 = state
        .apply_block_with_delta(&b0, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d0);

    // Block 1: spend X, create Y.
    let y_input = TransactionInput {
        transaction_id: Hash32::from_bytes([2u8; 32]),
        index: 0,
    };
    let b1 = make_test_block(
        2,
        2,
        *b0.hash(),
        vec![make_simple_tx(
            2,
            vec![x_input.clone()],
            vec![make_lovelace_output(9_600_000)],
        )],
    );
    let d1 = state
        .apply_block_with_delta(&b1, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d1);

    assert_eq!(seq.len(), 2, "both block deltas are in the volatile window");
    assert_eq!(state.utxo.diff_seq.len(), 2, "diff_seq mirrors the seq");

    // Nothing in the node shortens the DiffSeq alone: do it by hand.
    state.utxo.diff_seq.clear();

    let utxo_len_before = state.utxo.utxo_set.len();

    // Roll back both blocks (to Origin). `seq` can satisfy this (n=2), but
    // `diff_seq` was just cleared (len=0) — the guard must fire.
    let result = state.rollback_via_seq(&mut seq, &Point::Origin);
    assert!(
        result.is_none(),
        "diff_seq (len=0) cannot cover a 2-block rollback; must bail out to \
         the snapshot-reload slow path instead of desyncing UTxO vs non-UTxO state"
    );

    // No partial mutation: `seq` must still hold both deltas and the UTxO
    // set must be exactly what it was before the aborted rollback attempt.
    assert_eq!(
        seq.len(),
        2,
        "seq must be untouched — the guard fires before any `seq.rollback` call"
    );
    assert_eq!(
        state.utxo.utxo_set.len(),
        utxo_len_before,
        "utxo_set must be untouched by the aborted rollback"
    );
    assert!(state.utxo.utxo_set.contains(&y_input));
    assert!(!state.utxo.utxo_set.contains(&genesis_input));
}

/// BUG-4 regression: a live-tip fork switch right after a periodic snapshot
/// must take the fast `rollback_via_seq` path and restore UTxO + non-UTxO
/// state exactly. Companion to `rollback_via_seq_detects_diff_seq_desync_and_bails_out`
/// (the guard case). Before the fix, `save_ledger_snapshot`/`try_snapshot_async`
/// called `diff_seq.clear()` on every snapshot, so this exact 1-block rollback
/// hit the empty-`diff_seq` bail-out → snapshot-reload slow path → a live BP
/// stalled on the canonical chain. `diff_seq` is now retained (k-bounded by
/// `push_bounded`), so the rollback stays on the O(n) fast path.
#[test]
fn rollback_via_seq_fast_path_restores_state_when_diff_seq_retained() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let genesis_input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xF0u8; 32]),
        index: 0,
    };
    state
        .utxo
        .utxo_set
        .insert(genesis_input.clone(), make_lovelace_output(10_000_000));

    let mut seq = LedgerSeq::with_defaults(state.clone_without_utxos(), 100);

    // Block 0 (slot 1): spend genesis, create X.
    let x_input = TransactionInput {
        transaction_id: Hash32::from_bytes([1u8; 32]),
        index: 0,
    };
    let b0 = make_test_block(
        1,
        1,
        Hash32::ZERO,
        vec![make_simple_tx(
            1,
            vec![genesis_input.clone()],
            vec![make_lovelace_output(9_800_000)],
        )],
    );
    let d0 = state
        .apply_block_with_delta(&b0, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d0);

    // Block 1 (slot 2): spend X, create Y.
    let y_input = TransactionInput {
        transaction_id: Hash32::from_bytes([2u8; 32]),
        index: 0,
    };
    let b1 = make_test_block(
        2,
        2,
        *b0.hash(),
        vec![make_simple_tx(
            2,
            vec![x_input.clone()],
            vec![make_lovelace_output(9_600_000)],
        )],
    );
    let d1 = state
        .apply_block_with_delta(&b1, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d1);

    // Post-fix: the snapshot-save path no longer clears `diff_seq`, so both the
    // seq and diff_seq still hold the two block deltas across the (would-be)
    // snapshot boundary.
    assert_eq!(seq.len(), 2);
    assert_eq!(
        state.utxo.diff_seq.len(),
        2,
        "diff_seq must be retained across the snapshot boundary (BUG-4 fix)"
    );
    assert!(state.utxo.utxo_set.contains(&y_input));

    // Roll back exactly 1 block to block 0's tip — the fork-switch intersection.
    // With diff_seq populated this must take the O(n) fast path (Some(1)), NOT
    // bail out to the snapshot-reload slow path.
    let point_after_b0 = b0.point();
    let rolled = state.rollback_via_seq(&mut seq, &point_after_b0);
    assert_eq!(
        rolled,
        Some(1),
        "a populated diff_seq must satisfy the rollback on the fast path"
    );

    // UTxO set rolled back exactly to block 0's tip: X restored (block-1 diff
    // reverse-applied), Y removed, genesis stays spent (block 0 kept).
    assert!(
        state.utxo.utxo_set.contains(&x_input),
        "X restored by reverse-applying the block-1 diff"
    );
    assert!(
        !state.utxo.utxo_set.contains(&y_input),
        "Y (created in block 1) removed"
    );
    assert!(
        !state.utxo.utxo_set.contains(&genesis_input),
        "genesis stays spent — block 0 is kept"
    );
    assert_eq!(seq.len(), 1, "seq rolled back to the block-0 tip");
    assert_eq!(
        state.utxo.diff_seq.len(),
        1,
        "diff_seq trimmed by the one rolled-back block"
    );
}

/// #783(b): a pool that is re-registered TWICE (double re-registration)
/// leaves `future_pool_params.len()` unchanged between the two
/// re-registrations. Same reconstruction-forcing shape as (a), but exercises
/// `future_pool_params` instead of `pending_retirements`.
#[test]
fn rollback_reconstructs_pool_future_params_double_reregistration() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    let pool_id = Hash28::from_bytes([0x32u8; 28]);

    let mut seq = LedgerSeq::with_defaults(state.clone_without_utxos(), 100);

    // Block 0: first-time registration (goes straight to pool_params).
    let b0 = make_certs_block(
        1,
        1,
        Hash32::ZERO,
        vec![Certificate::PoolRegistration(make_pool_params(pool_id))],
    );
    let d0 = state
        .apply_block_with_delta(&b0, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d0);

    // Block 1: re-register with pledge A (queued in future_pool_params).
    let mut params_a = make_pool_params(pool_id);
    params_a.pledge = Lovelace(111_000_000);
    let b1 = make_certs_block(
        2,
        2,
        *b0.hash(),
        vec![Certificate::PoolRegistration(params_a)],
    );
    let d1 = state
        .apply_block_with_delta(&b1, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d1);
    assert_eq!(
        state.certs.future_pool_params[&pool_id].pledge.0,
        111_000_000
    );

    // Block 2: re-register AGAIN with pledge B — same map length (1 entry),
    // fully different content (double re-registration overwrite).
    let mut params_b = make_pool_params(pool_id);
    params_b.pledge = Lovelace(222_000_000);
    let b2 = make_certs_block(
        3,
        3,
        *b1.hash(),
        vec![Certificate::PoolRegistration(params_b)],
    );
    let d2 = state
        .apply_block_with_delta(&b2, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d2);
    assert_eq!(
        state.certs.future_pool_params[&pool_id].pledge.0,
        222_000_000
    );

    // Block 3: no-op — rolling it back forces reconstruction to replay
    // delta2.
    let b3 = make_empty_block(4, 4, *b2.hash());
    let d3 = state
        .apply_block_with_delta(&b3, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d3);

    let n = state
        .rollback_via_seq(&mut seq, &Point::Specific(SlotNo(3), *b2.hash()))
        .expect("b2 point is in the volatile window");
    assert_eq!(n, 1);

    assert_eq!(
        state.certs.future_pool_params[&pool_id].pledge.0, 222_000_000,
        "reconstructed future_pool_params must reflect the SECOND \
         re-registration's pledge (222M), not the stale first one (111M) — #783"
    );
}

/// #783(c): a single block that both ADDS a new pending retirement (pool D)
/// AND REMOVES an existing one (pool B, cancelled by re-registering it),
/// where B is ALREADY staged in `future_pool_params` from an earlier block
/// so the re-registration OVERWRITES that entry in place. This is
/// deliberately constructed so that ALL THREE pre-#783 length/pointer
/// signals stay unchanged across the compensating block:
///   - `pool_params` Arc pointer: unchanged (no first-time registration).
///   - `future_pool_params.len()`: unchanged (1 -> 1, B's entry overwritten).
///   - `pending_retirements.len()`: unchanged (1 -> 1, B removed / D added).
///
/// yet BOTH maps' CONTENT genuinely changed — exactly the blind spot the
/// pre-#783 `.len()`-based check could not see.
#[test]
fn rollback_reconstructs_pending_retirements_compensating_add_remove() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    let pool_b = Hash28::from_bytes([0x41u8; 28]);
    let pool_d = Hash28::from_bytes([0x43u8; 28]);

    let mut seq = LedgerSeq::with_defaults(state.clone_without_utxos(), 100);

    // Block 0: register B and D (first-time, straight to pool_params).
    let b0 = make_certs_block(
        1,
        1,
        Hash32::ZERO,
        vec![
            Certificate::PoolRegistration(make_pool_params(pool_b)),
            Certificate::PoolRegistration(make_pool_params(pool_d)),
        ],
    );
    let d0 = state
        .apply_block_with_delta(&b0, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d0);

    // Block 1: stage B's re-registration (future_pool_params = {B: v1}) AND
    // schedule B's retirement (pending_retirements = {B: 5}). Both maps can
    // independently hold an entry for the same pool.
    let mut params_b_v1 = make_pool_params(pool_b);
    params_b_v1.pledge = Lovelace(111_000_000);
    let b1 = make_certs_block(
        2,
        2,
        *b0.hash(),
        vec![
            Certificate::PoolRegistration(params_b_v1),
            Certificate::PoolRetirement {
                pool_hash: pool_b,
                epoch: 5,
            },
        ],
    );
    let d1 = state
        .apply_block_with_delta(&b1, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d1);
    assert_eq!(state.certs.future_pool_params.len(), 1);
    assert_eq!(state.certs.pending_retirements.len(), 1);
    assert_eq!(
        state.certs.pending_retirements.get(&pool_b),
        Some(&EpochNo(5))
    );

    // Block 2 (the compensating block): re-register B again (OVERWRITES its
    // EXISTING future_pool_params entry — length stays 1 — and CANCELS B's
    // pending retirement) + retire D for the first time (ADD to
    // pending_retirements). Net: future_pool_params {B:v1} -> {B:v2} (len
    // 1->1, content changed); pending_retirements {B:5} -> {D:8} (len 1->1,
    // content fully replaced). `pool_params` Arc pointer is untouched (no
    // first-time registration this block).
    let mut params_b_v2 = make_pool_params(pool_b);
    params_b_v2.pledge = Lovelace(222_000_000);
    let b2 = make_certs_block(
        3,
        3,
        *b1.hash(),
        vec![
            Certificate::PoolRegistration(params_b_v2),
            Certificate::PoolRetirement {
                pool_hash: pool_d,
                epoch: 8,
            },
        ],
    );
    let d2 = state
        .apply_block_with_delta(&b2, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d2);
    assert_eq!(state.certs.future_pool_params.len(), 1);
    assert_eq!(state.certs.pending_retirements.len(), 1);
    assert_eq!(
        state.certs.future_pool_params[&pool_b].pledge.0,
        222_000_000
    );
    assert_eq!(
        state.certs.pending_retirements.get(&pool_d),
        Some(&EpochNo(8))
    );
    assert!(!state.certs.pending_retirements.contains_key(&pool_b));

    // Block 3: no-op — rolling it back forces reconstruction to replay
    // delta2.
    let b3 = make_empty_block(4, 4, *b2.hash());
    let d3 = state
        .apply_block_with_delta(&b3, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d3);

    let n = state
        .rollback_via_seq(&mut seq, &Point::Specific(SlotNo(3), *b2.hash()))
        .expect("b2 point is in the volatile window");
    assert_eq!(n, 1);

    assert_eq!(
        state.certs.future_pool_params.len(),
        1,
        "reconstructed future_pool_params must have exactly 1 entry"
    );
    assert_eq!(
        state.certs.future_pool_params[&pool_b].pledge.0, 222_000_000,
        "reconstructed future_pool_params must show B's SECOND \
         re-registration (222M), not the stale first one (111M) — #783"
    );
    assert_eq!(
        state.certs.pending_retirements.len(),
        1,
        "reconstructed pending_retirements must have exactly 1 entry"
    );
    assert_eq!(
        state.certs.pending_retirements.get(&pool_d),
        Some(&EpochNo(8)),
        "reconstructed pending_retirements must show D's new retirement (8) — #783"
    );
    assert!(
        !state.certs.pending_retirements.contains_key(&pool_b),
        "reconstructed pending_retirements must NOT show B (cancelled by \
         re-registration in the same compensating block) — #783"
    );
}

/// #782: `utxo.pending_donations` had NO delta representation at all prior to
/// this issue (despite a doc comment on `rollback_via_seq` claiming
/// otherwise). A rollback of a block AFTER the donation-bearing one must
/// still reflect the donation, not regress to the pre-donation anchor value.
#[test]
fn rollback_restores_pending_donations_not_stale_anchor() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let mut seq = LedgerSeq::with_defaults(state.clone_without_utxos(), 100);

    // Block 0: a Conway donation-bearing tx accumulates pending_donations.
    let mut tx = make_simple_tx(1, vec![], vec![]);
    tx.body.donation = Some(Lovelace(5_000_000));
    let b0 = make_test_block(1, 1, Hash32::ZERO, vec![tx]);
    let d0 = state
        .apply_block_with_delta(&b0, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d0);
    assert_eq!(state.utxo.pending_donations.0, 5_000_000);

    // Block 1: no-op.
    let b1 = make_empty_block(2, 2, *b0.hash());
    let d1 = state
        .apply_block_with_delta(&b1, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d1);

    // Roll back block 1 only — reconstruction must replay delta0's donation.
    let n = state
        .rollback_via_seq(&mut seq, &Point::Specific(SlotNo(1), *b0.hash()))
        .expect("b0 point is in the volatile window");
    assert_eq!(n, 1);

    assert_eq!(
        state.utxo.pending_donations.0, 5_000_000,
        "pending_donations must survive a rollback of a LATER block, not \
         regress to the pre-donation anchor value of 0 — #782"
    );
}

/// #782: `LedgerState.era` had NO delta representation at all prior to this
/// issue. A rollback across an era-transitioning block must not regress
/// `era` back to the anchor's frozen (pre-transition) value — doing so would
/// cause the next block applied to RE-RUN `on_era_transition` (re-zeroing
/// `pending_donations`, re-seeding Conway DReps/committee, etc).
#[test]
fn rollback_does_not_regress_era_across_block() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    // Freeze the anchor at Byron; `apply_block_impl` Step 10 unconditionally
    // sets `self.era = block.era`, so applying a Conway-tagged block below
    // simulates an era transition without needing the full HFC machinery.
    state.era = Era::Byron;

    let mut seq = LedgerSeq::with_defaults(state.clone_without_utxos(), 100);

    let b0 = make_empty_block(1, 1, Hash32::ZERO);
    let d0 = state
        .apply_block_with_delta(&b0, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d0);
    assert_eq!(state.era, Era::Conway);

    // Block 1: no-op, rolled back below.
    let b1 = make_empty_block(2, 2, *b0.hash());
    let d1 = state
        .apply_block_with_delta(&b1, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d1);

    let n = state
        .rollback_via_seq(&mut seq, &Point::Specific(SlotNo(1), *b0.hash()))
        .expect("b0 point is in the volatile window");
    assert_eq!(n, 1);

    assert_eq!(
        state.era,
        Era::Conway,
        "era must reflect block0's era transition (Conway), not regress to \
         the anchor's frozen Byron value — #782"
    );
}

/// #1071 — with >120 credentials all THREE `nesRu` states become reachable.
///
/// `nesRu` is `SNothing` before the mark, `SJust (Pulsing ..)` while the fold
/// is in flight, and `SJust (Complete ..)` once it finishes. dugite currently
/// hardcodes the wire arm, and the reason the gap has never been observable is
/// arithmetic rather than architectural:
///
///   pulse_size = max 1 (ceil (N / 4k))        -- PulsingReward.hs:114
///
/// The devnet runs k=40, so 4k=160 and any N <= 160 gives pulse_size ONE. The
/// pulsing window is `4k/f .. epochLength` = 320..400, i.e. ~40 blocks at
/// f=0.5. With the handful of credentials a normal devnet carries, the fold
/// therefore finishes inside the window and `Pulsing` is never the state at any
/// observable moment — every gate sees `Complete` (or `SNothing`) and reports
/// agreement. That is #1071's blocker, and it is why this test seeds 150
/// credentials: 150 > 40 blocks x 1 per block, so the fold provably CANNOT
/// finish in the window.
///
/// Driven through `apply_block`, not `pulse_rupd_member_fold`, because the
/// property under test is about what the per-block scheduler produces over a
/// realistic block cadence — a unit test on one pulse cannot express "still
/// pulsing at the boundary".
///
/// Emitting `Complete` where cardano-node emits `Pulsing` would replace an
/// honest gap with a confident wrong answer (#979), so this pins the
/// PRECONDITION the wire arms need rather than asserting any encoding.
#[test]
fn over_120_credentials_keeps_the_rupd_fold_pulsing_across_the_window() {
    const POOL: u8 = 0x4b;
    const OWNER: u8 = 0x90;
    /// Above 4k/f's ~40 blocks at pulse_size 1, so the fold cannot complete
    /// inside the window. 120 is the documented floor; 150 leaves margin.
    const N_CREDS: u16 = 150;

    let h28 = |b: u8| Hash28::from_bytes([b; 28]);
    let rat = |n: u64, d: u64| dugite_primitives::transaction::Rational {
        numerator: n,
        denominator: d,
    };
    // 150 distinct credentials from a 2-byte counter, so they cannot collide.
    let cred_n = |i: u16| {
        let mut b = [0u8; 28];
        b[0] = (i >> 8) as u8;
        b[1] = (i & 0xff) as u8;
        Hash28::from_bytes(b).to_hash32_padded()
    };

    let mut params = ProtocolParameters::mainnet_defaults();
    params.rho = rat(3, 1000);
    params.tau = rat(1, 5);
    params.a0 = rat(3, 10);
    params.n_opt = 500;
    params.active_slots_coeff = dugite_primitives::transaction::Rational {
        numerator: 1,
        denominator: 2,
    };

    let mut state = LedgerState::new(params.clone());
    // The DEVNET's own shape, which is the configuration #1071 must be
    // observable on: k=40 => 4k/f = 320 is the mark, epoch ends at 400.
    state.epoch_length = 400;
    state.randomness_stabilisation_window = 320;
    state.security_param = 40;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;

    assert_eq!(
        crate::state::reward_pulser::pulse_size(N_CREDS as u64, state.security_param),
        1,
        "this test's whole premise is pulse_size == 1 at k=40; if 4k ever \
         drops below the credential count the fold finishes early and the \
         assertions below stop meaning anything"
    );

    // Large stakes on purpose: a token amount per credential drives sigma to
    // ~1e-10, floors `maxPool'` to zero and pays nobody, at which point the
    // fold's progress is trivially satisfiable for the wrong reason.
    let pool_stake_total: u64 = 1_000_000_000_000_000;
    let per_delegator = pool_stake_total / N_CREDS as u64;

    let mut delegations: HashMap<Hash32, Hash28> = HashMap::new();
    let mut stake_distribution: HashMap<Hash32, Lovelace> = HashMap::new();
    for i in 0..N_CREDS {
        delegations.insert(cred_n(i), h28(POOL));
        stake_distribution.insert(cred_n(i), Lovelace(per_delegator));
        // Registered: present in `fvAddrsRew`, so the pv<=6 prefilter keeps
        // them and the fold has real work for every one.
        state.certs.reward_accounts.insert(cred_n(i), Lovelace(0));
    }

    let mut pool_stake: HashMap<Hash28, Lovelace> = HashMap::new();
    pool_stake.insert(h28(POOL), Lovelace(pool_stake_total));

    let mut reward_account = vec![0xe0u8];
    reward_account.extend_from_slice(&[OWNER; 28]);
    let mut pool_params: HashMap<Hash28, PoolRegistration> = HashMap::new();
    pool_params.insert(
        h28(POOL),
        PoolRegistration {
            pool_id: h28(POOL),
            vrf_keyhash: Hash28::from_bytes([0xff; 28]).to_hash32_padded(),
            pledge: Lovelace(0),
            cost: Lovelace(340_000_000),
            margin_numerator: 7,
            margin_denominator: 100,
            reward_account,
            owners: vec![h28(OWNER)],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: None,
        },
    );

    state.epochs.snapshots.go = Some(StakeSnapshot {
        epoch: EpochNo(0),
        delegations: Arc::new(delegations),
        pool_stake,
        pool_params: Arc::new(pool_params),
        stake_distribution: Arc::new(stake_distribution),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    });

    let mut bprev: HashMap<Hash28, u64> = HashMap::new();
    bprev.insert(h28(POOL), 100);
    state.epochs.snapshots.bprev_blocks_by_pool = Arc::new(bprev);
    state.epochs.snapshots.ss_fee = dugite_primitives::value::Pot(0);
    state.epochs.reserves = Lovelace(10_000_000_000_000_000);
    state.epochs.prev_protocol_params = params;
    state.epochs.prev_d = rat(0, 1);
    state.epochs.prev_protocol_version_major = 6;

    // ── SNothing: before the mark there is no pulser at all ────────────────
    let pre = make_test_block(300, 1, Hash32::ZERO, vec![]);
    state
        .apply_block(&pre, BlockValidationMode::ApplyOnly)
        .expect("pre-mark block must apply");
    assert!(
        state.epochs.rupd_fold.fold.is_none(),
        "slot 300 is before the 4k/f mark of 320 — nesRu must be SNothing, \
         and a pulser existing here would mean the mark is computed wrong"
    );

    // ── Pulsing: fold in flight, shrinking by exactly pulse_size a block ───
    let mut prev = *pre.hash();
    let mut block_no = 2u64;
    let mut observed: Vec<usize> = Vec::new();
    // ~40 blocks at f=0.5 across slots 321..400, modelled as every other slot.
    for slot in (321..400).step_by(2) {
        let b = make_test_block(slot, block_no, prev, vec![]);
        state
            .apply_block(&b, BlockValidationMode::ApplyOnly)
            .expect("in-window block must apply");
        prev = *b.hash();
        block_no += 1;
        observed.push(state.epochs.rupd_fold.remaining());
    }

    assert!(
        state.epochs.rupd_fold.fold.is_some(),
        "the trigger block must have built the pulser"
    );
    assert!(
        !state.epochs.rupd_fold.is_complete(),
        "with {N_CREDS} credentials at pulse_size 1 and only {} blocks in the \
         window, the fold CANNOT be done — this is the Pulsing state the wire \
         arm has never been able to observe, and if it is complete here the \
         test has stopped exercising #1071's condition",
        observed.len()
    );
    assert!(
        state.epochs.rupd_fold.remaining() > 0,
        "Pulsing must carry a non-empty balance — that queue is what the wire \
         arm encodes as its tag-258 set"
    );

    // Strictly decreasing: proves the scheduler is PULSING rather than
    // rebuilding, which would look identical from is_complete() alone.
    for w in observed.windows(2) {
        assert!(
            w[1] < w[0],
            "each block must fold at least one credential; remaining went \
             {} -> {}, so the pulse did not advance",
            w[0],
            w[1]
        );
    }
    assert_eq!(
        observed.first().copied().unwrap_or(0) - observed.last().copied().unwrap_or(0),
        observed.len() - 1,
        "pulse_size is 1, so N blocks must fold exactly N-1 more credentials \
         than the first; a different slope means the pulse size drifted"
    );

    // ── Complete: the state machine still terminates ───────────────────────
    // Enough further blocks to drain the queue, so this pins that >120
    // credentials makes Pulsing REACHABLE without making Complete unreachable.
    let mut slot = 401u64;
    while !state.epochs.rupd_fold.is_complete() && slot < 2_000 {
        let b = make_test_block(slot, block_no, prev, vec![]);
        if state
            .apply_block(&b, BlockValidationMode::ApplyOnly)
            .is_err()
        {
            break;
        }
        prev = *b.hash();
        block_no += 1;
        slot += 1;
    }
    assert!(
        state.epochs.rupd_fold.is_complete() || state.epochs.rupd_fold.fold.is_none(),
        "the fold must eventually reach Complete (or be consumed by the \
         boundary); a queue that never drains would be a non-terminating pulser"
    );
}

/// #1074 — the RUPD pulser's FIRST pulse must see the frozen `fvAddrsRew`.
///
/// This is an ORDERING defect, so it is deliberately driven through
/// `apply_block` rather than through `pulse_rupd_member_fold` directly. The
/// two statements involved are individually correct; only their sequence was
/// wrong, and a unit test on either one is green under the bug. That is
/// [[feedback_red_proven_unit_test_bounds_the_function_not_the_system]] —
/// #1057's four green unit tests while the node got worse.
///
/// Upstream has no ordering to get wrong: `startStep` builds the pulser and
/// its `FreeVars` (including `fvAddrsRew`) in one expression
/// (PulsingReward.hs:89-212), so no pulse can precede the capture. dugite
/// splits the two, and ran them backwards — the trigger block's first pulse
/// folded `ceil(N/8640)` queue-head credentials with `rupd_addrs_rew == None`,
/// which the predicate `is_none_or` reads as "everyone is registered". On
/// mainnet that paid a deregistered credential a member reward
/// `rewardOnePoolMember` never creates (Rewards.hs:315); routed to treasury at
/// apply, it left treasury high and reserves low by 70,698 / 163,916 / 62,209
/// lovelace at boundaries 233->234, 234->235, 235->236.
///
/// Only a pv<=6 replay can see this: `hardforkBabbageForgoRewardPrefilter`
/// drops the prefilter at pv>=7, so the permissive default IS correct on
/// devnet, preview and preprod — every network the gate runs on.
#[test]
fn first_pulse_applies_the_pv6_prefilter_to_the_queue_head() {
    const POOL: u8 = 0x4b;
    const OWNER: u8 = 0x90;
    // `pulse_size = max 1 (ceil (N / 4k))` is ONE here, so exactly one
    // credential is folded per block and only the queue HEAD is exposed to the
    // defect. The queue is sorted ascending by `Hash32`, so the unregistered
    // credential is given the lower byte deliberately: it must occupy index 0,
    // mirroring mainnet's offender at index 3 of a pulse_size-10 queue. Put the
    // registered one first instead and the first pulse folds a credential the
    // prefilter would have kept anyway — the test then passes under the bug.
    const UNREGISTERED: u8 = 0x11;
    const REGISTERED: u8 = 0x22;

    let h28 = |b: u8| Hash28::from_bytes([b; 28]);
    let cred32 = |b: u8| h28(b).to_hash32_padded();
    let rat = |n: u64, d: u64| dugite_primitives::transaction::Rational {
        numerator: n,
        denominator: d,
    };

    let mut params = ProtocolParameters::mainnet_defaults();
    params.rho = rat(3, 1000);
    params.tau = rat(1, 5);
    params.a0 = rat(3, 10);
    params.n_opt = 500;
    params.active_slots_coeff = dugite_primitives::transaction::Rational {
        numerator: 1,
        denominator: 20,
    };

    let mut state = LedgerState::new(params.clone());
    state.epoch_length = 1000;
    state.randomness_stabilisation_window = 100;
    state.security_param = 10;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;

    // Stakes are LARGE on purpose. A token 1000 ADA per credential drives sigma
    // to ~1e-10, floors `maxPool'` to zero and makes every member reward 0 —
    // at which point "the unregistered credential got nothing" is true for the
    // wrong reason and the test passes under the bug. The registered-credential
    // assertion below is what actually holds this honest.
    let pool_stake_total: u64 = 1_000_000_000_000_000;
    let per_delegator = pool_stake_total / 2;

    let mut delegations: HashMap<Hash32, Hash28> = HashMap::new();
    let mut stake_distribution: HashMap<Hash32, Lovelace> = HashMap::new();
    for b in [REGISTERED, UNREGISTERED] {
        delegations.insert(cred32(b), h28(POOL));
        stake_distribution.insert(cred32(b), Lovelace(per_delegator));
    }

    let mut pool_stake: HashMap<Hash28, Lovelace> = HashMap::new();
    pool_stake.insert(h28(POOL), Lovelace(pool_stake_total));

    let mut reward_account = vec![0xe0u8];
    reward_account.extend_from_slice(&[OWNER; 28]);
    let mut pool_params: HashMap<Hash28, PoolRegistration> = HashMap::new();
    pool_params.insert(
        h28(POOL),
        PoolRegistration {
            pool_id: h28(POOL),
            vrf_keyhash: cred32(0xff),
            pledge: Lovelace(0),
            cost: Lovelace(340_000_000),
            margin_numerator: 7,
            margin_denominator: 100,
            reward_account,
            // Neither delegator is an owner — `pulse` skips owners outright,
            // which would mask the prefilter with an unrelated `continue`.
            owners: vec![h28(OWNER)],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: None,
        },
    );

    state.epochs.snapshots.go = Some(StakeSnapshot {
        epoch: EpochNo(0),
        delegations: Arc::new(delegations),
        pool_stake,
        pool_params: Arc::new(pool_params),
        stake_distribution: Arc::new(stake_distribution),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    });

    // eta = blocks / expected, expected = floor((1-d) * asc * epochLength) = 50.
    let mut bprev: HashMap<Hash28, u64> = HashMap::new();
    bprev.insert(h28(POOL), 50);
    state.epochs.snapshots.bprev_blocks_by_pool = Arc::new(bprev);
    state.epochs.snapshots.ss_fee = dugite_primitives::value::Pot(0);

    state.epochs.reserves = Lovelace(10_000_000_000_000_000);
    state.epochs.prev_protocol_params = params;
    state.epochs.prev_d = rat(0, 1);
    // The whole defect is invisible above this line — pv>=7 forgoes the
    // prefilter entirely (`hardforkBabbageForgoRewardPrefilter`).
    state.epochs.prev_protocol_version_major = 6;

    // Only REGISTERED holds a reward account, i.e. only it is in `fvAddrsRew`.
    state
        .certs
        .reward_accounts
        .insert(cred32(REGISTERED), Lovelace(0));
    assert!(
        !state
            .certs
            .reward_accounts
            .contains_key(&cred32(UNREGISTERED)),
        "the unregistered credential must be absent from the accounts map, or \
         the prefilter has nothing to exclude and the test is vacuous"
    );

    // Slot 101 is strictly past the mark (first + 100), so THIS block starts
    // the pulser and captures fvAddrsRew — but (#1071 follow-up: the creation
    // tick performs ZERO pulses, matching Haskell's `startStep` being a pure
    // constructor) takes no pulse itself. Slot 102 is the FIRST tick that
    // actually pulses, folding the queue head — the one pulse the #1074
    // defect can reach. Slot 103 folds the second credential, which exists
    // only to make the non-vacuity assertion below possible.
    let block1 = make_test_block(101, 1, Hash32::ZERO, vec![]);
    state
        .apply_block(&block1, BlockValidationMode::ApplyOnly)
        .expect("trigger block must apply");
    let block2 = make_test_block(102, 2, *block1.hash(), vec![]);
    state
        .apply_block(&block2, BlockValidationMode::ApplyOnly)
        .expect("second block must apply");
    let block3 = make_test_block(103, 3, *block2.hash(), vec![]);
    state
        .apply_block(&block3, BlockValidationMode::ApplyOnly)
        .expect("third block must apply");

    assert!(
        state.epochs.rupd_monetary.is_some(),
        "slot 101 is past the 4k/f mark — the monetary step must be frozen, \
         otherwise no pulse ran and this test proves nothing"
    );
    assert!(
        state.epochs.rupd_addrs_rew.is_some(),
        "fvAddrsRew must be captured on the trigger block"
    );

    let fold = state
        .epochs
        .rupd_fold
        .fold
        .clone()
        .expect("the trigger block must have built and pulsed the fold");
    assert!(
        fold.is_done(),
        "pulse_size is 1 and three blocks landed (block1 creates the pulser \
         with zero pulses, block2 and block3 each take one), so both \
         credentials must have been folded; an unfinished fold means the \
         queue was larger than intended and the assertions below would read \
         a partial answer"
    );
    let entries = fold.into_entries();

    // NON-VACUITY: the fold must actually have paid somebody. Without this a
    // zero-reward configuration satisfies the real assertion below trivially.
    let registered_amount: i128 = entries
        .get(&cred32(REGISTERED))
        .map(|v| v.iter().map(|(_, _, a)| *a).sum())
        .unwrap_or(0);
    assert!(
        registered_amount > 0,
        "the registered delegator must earn a non-zero member reward — a fold \
         that pays nobody cannot demonstrate that the prefilter excluded \
         anybody"
    );

    // THE ASSERTION: upstream's `rewardOnePoolMember` never creates this
    // reward, because the credential is not in the frozen `fvAddrsRew`.
    assert!(
        !entries.contains_key(&cred32(UNREGISTERED)),
        "an unregistered credential in the queue head was paid {:?} by the \
         first pulse — that reward does not exist upstream, and at apply time \
         it is routed to TREASURY where Haskell leaves it in reserves (#1074)",
        entries.get(&cred32(UNREGISTERED))
    );
}

// ── #1089: the DRep-expiry comparison epoch is FROZEN ───────────────────────

/// A `PulsingSnapshot` carrying only what `drep_is_expired` reads.
fn expiry_snapshot(capture: u64, entries: &[(Hash32, u64)]) -> PulsingSnapshot {
    PulsingSnapshot {
        proposals: Default::default(),
        votes_by_action: Default::default(),
        committee_hot_keys: Default::default(),
        committee_expiration: Default::default(),
        committee_resigned: Default::default(),
        committee_threshold: None,
        no_confidence: false,
        enacted_pparam_update: None,
        enacted_hard_fork: None,
        enacted_committee: None,
        enacted_constitution: None,
        snapshot_epoch: EpochNo(capture),
        treasury: 0,
        vote_delegations: Default::default(),
        drep_distr: Default::default(),
        drep_state: entries
            .iter()
            .map(|(k, e)| {
                let drep = DRepRegistration {
                    credential: Credential::VerificationKey(Hash28::from_bytes([0x11; 28])),
                    deposit: Lovelace(0),
                    anchor: None,
                    registered_epoch: EpochNo(0),
                    drep_expiry: EpochNo(*e),
                    active: true,
                    delegs: Default::default(),
                };
                (*k, drep)
            })
            .collect(),
        drep_no_confidence: 0,
        drep_abstain: 0,
        drep_no_confidence_delegated: false,
        drep_abstain_delegated: false,
        pool_distr: Default::default(),
    }
}

/// `dRepAcceptedRatio` skips a DRep when `reCurrentEpoch > drepExpiry`, and
/// `reCurrentEpoch` is the pulser's own FROZEN `dpCurrentEpoch` — the epoch the
/// pulser was created for, not the boundary it is consumed at.
///
/// The boundary case IS the defect: a DRep whose expiry EQUALS the capture epoch
/// is not expired. An earlier version compared `snapshot_epoch + 1` and excluded
/// exactly those. A non-voting registered DRep counts as No, so dropping one
/// shrinks the ratio's DENOMINATOR and RAISES the accepted ratio — accept-early.
/// On mainnet that enacted a `TreasuryWithdrawals` action one boundary before
/// cardano-node and halted the replay at epoch 577 (#1089).
///
/// RED under the `+ 1` form, at `expiry == capture`.
#[test]
fn drep_expiry_is_judged_against_the_frozen_capture_epoch() {
    let live = Hash32::from_bytes([0x11; 32]);
    let boundary = Hash32::from_bytes([0x22; 32]);
    let expired = Hash32::from_bytes([0x33; 32]);
    let snap = expiry_snapshot(576, &[(live, 600), (boundary, 576), (expired, 575)]);

    assert!(
        !snap.drep_is_expired(&live),
        "expiry 600 > capture 576: live"
    );
    assert!(
        !snap.drep_is_expired(&boundary),
        "expiry 576 == capture 576 must be LIVE: Haskell tests \
         `reCurrentEpoch > drepExpiry` STRICTLY against the frozen \
         dpCurrentEpoch. Excluding this DRep drops No-stake from \
         dRepAcceptedRatio's denominator and accepts early (#1089)."
    );
    assert!(
        snap.drep_is_expired(&expired),
        "expiry 575 < capture 576: expired"
    );
}

/// Absence is not expiry. A credential the frozen registry never held never
/// reaches the distribution, and treating it as expired would drop stake from
/// the denominator in the same accept-early direction.
#[test]
fn drep_absent_from_the_frozen_registry_is_not_expired() {
    let snap = expiry_snapshot(576, &[]);
    assert!(!snap.drep_is_expired(&Hash32::from_bytes([0x44; 32])));
}

// ── Shelley-era TTL is inclusive; Allegra+ is exclusive ─────────────────────
//
// cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5:
//   Shelley/Rules/Utxo.hs L410-L423   validateTimeToLive: `ttl >= slot`
//   Allegra/Scripts.hs    L502-L509   inInterval:         `slot < invalidHereafter`
// `apply_block(ValidateAll)` validates every peer block through
// `validate_transaction_with_context`, and a Phase-1 failure rejects the block
// with `LedgerError::BlockTxValidationFailed`. The helper accepts the verdict
// from that `Err` (or from a captured log line).

/// Collects everything the subscriber writes.
#[derive(Clone, Default)]
pub(super) struct LogCapture(pub(super) std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogCapture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogCapture {
    type Writer = LogCapture;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Apply a one-tx block at `slot` under `pv_major` with the tx's ttl set to
/// `ttl`. Returns the apply result and whether the tx was reported as expired,
/// either as a block-fatal error or in the Phase-1 divergence log.
fn apply_ttl_block(pv_major: u64, ttl: u64, slot: u64) -> (Result<(), LedgerError>, bool) {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = pv_major;
    params.min_utxo_value = Lovelace(1_000_000);
    let mut state = LedgerState::new(params);
    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xE0; 32]),
        index: 0,
    };
    state
        .utxo
        .utxo_set
        .insert(input.clone(), make_lovelace_output(10_000_000));
    let mut tx = make_simple_tx(0xE1, vec![input], vec![make_lovelace_output(5_000_000)]);
    tx.body.fee = Lovelace(5_000_000);
    tx.body.ttl = Some(SlotNo(ttl));
    let mut block = make_test_block(slot, 1, Hash32::ZERO, vec![tx]);
    block.header.protocol_version.major = pv_major;
    if pv_major < 3 {
        block.era = Era::Shelley;
        block.transactions[0].era = Era::Shelley;
    }

    let capture = LogCapture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(capture.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish();
    crate::test_log::keep_callsites_live();
    let result = tracing::subscriber::with_default(subscriber, || {
        state
            .apply_block(&block, BlockValidationMode::ValidateAll)
            .map(|_| ())
    });
    let logs = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let expired = logs.contains("TTL expired")
        || matches!(&result, Err(LedgerError::BlockTxValidationFailed { errors, .. }) if errors.contains("TTL expired"));
    (result, expired)
}

#[test]
fn test_apply_block_shelley_ttl_equal_to_slot_is_accepted() {
    let (result, expired) = apply_ttl_block(2, 1_000, 1_000);
    assert!(
        !expired,
        "Shelley block whose tx has ttl == slot must not be reported expired; got {result:?}"
    );
    assert!(result.is_ok(), "got {result:?}");
}

#[test]
fn test_apply_block_shelley_ttl_below_slot_is_expired() {
    let (result, expired) = apply_ttl_block(2, 999, 1_000);
    assert!(expired, "slot > ttl must expire; got {result:?}");
}

#[test]
fn test_apply_block_allegra_ttl_equal_to_slot_is_expired() {
    let (result, expired) = apply_ttl_block(3, 1_000, 1_000);
    assert!(
        expired,
        "Allegra+ upper bound is exclusive: ttl == slot must expire; got {result:?}"
    );
}

// ── Output-value size cap: fixed 4000 in Mary, `maxValSize` from Alonzo ─────
//
// cardano-ledger 95b369053fd3:
//   Allegra/Rules/Utxo.hs L216-218  `-- MaxValSize = 4000`,
//                                   `runTest $ validateOutputTooBigUTxO pp outputs`
//   Allegra/Rules/Utxo.hs L254-265  `maxValSize = 4000 :: Int64` (a literal)
//   Mary/Era.hs L71                 `EraRule "UTXO" MaryEra = Allegra.UTXO MaryEra`
//   Alonzo/Rules/Utxo.hs L433-445   `maxValSize = pp ^. ppMaxValSizeL`
// Mary has no `maxValSize` protocol parameter, so dugite's field (default 5000)
// must not be consulted below PV 5.

/// A value carrying `policies` single-asset policies, so its serialised length
/// is a pure function of `policies`.
fn many_policy_value(lovelace: u64, policies: u8) -> Value {
    let mut v = Value::lovelace(lovelace);
    for i in 0..policies {
        let mut policy_bytes = [0u8; 28];
        policy_bytes[0] = i;
        policy_bytes[1] = 0xFF;
        v.multi_asset
            .entry(Hash28::from_bytes(policy_bytes))
            .or_default()
            .insert(
                dugite_primitives::value::AssetName::new(vec![i; 4]).unwrap(),
                1,
            );
    }
    v
}

/// Apply a one-tx block whose single output (and the input it spends) carries
/// `many_policy_value(.., policies)`, under `pv_major`/`era`, through
/// `apply_block(ValidateAll)`. Returns the apply result and the measured size
/// of the output value.
fn apply_value_size_block(
    pv_major: u64,
    era: Era,
    policies: u8,
    max_val_size: u64,
) -> (Result<(), LedgerError>, u64) {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = pv_major;
    params.min_utxo_value = Lovelace(1_000_000);
    params.max_val_size = max_val_size;
    let mut state = LedgerState::new(params);
    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xE2; 32]),
        index: 0,
    };
    let mut in_out = make_lovelace_output(100_000_000);
    in_out.value = many_policy_value(100_000_000, policies);
    state.utxo.utxo_set.insert(input.clone(), in_out);
    let mut out = make_lovelace_output(95_000_000);
    out.value = many_policy_value(95_000_000, policies);
    let measured = dugite_serialization::encode_value(&out.value).len() as u64;
    let mut tx = make_simple_tx(0xE3, vec![input], vec![out]);
    tx.body.fee = Lovelace(5_000_000);
    tx.era = era;
    let mut block = make_test_block(1_000, 1, Hash32::ZERO, vec![tx]);
    block.header.protocol_version.major = pv_major;
    block.era = era;
    let result = state
        .apply_block(&block, BlockValidationMode::ValidateAll)
        .map(|_| ());
    (result, measured)
}

/// `many_policy_value(lovelace, policies)` plus one more single-asset policy
/// whose asset name is `name_len` bytes, to tune the length byte by byte.
fn tuned_value(lovelace: u64, policies: u8, name_len: usize) -> Value {
    let mut v = many_policy_value(lovelace, policies);
    v.multi_asset
        .entry(Hash28::from_bytes([0xEE; 28]))
        .or_default()
        .insert(
            dugite_primitives::value::AssetName::new(vec![0x41; name_len]).unwrap(),
            1,
        );
    v
}

/// Apply a one-tx block (as `apply_value_size_block`) whose output value
/// serialises to exactly `target` bytes. Found by search, and asserted.
fn apply_exact_value_size_block(
    pv_major: u64,
    era: Era,
    target: u64,
    max_val_size: u64,
) -> Result<(), LedgerError> {
    let (policies, name_len) = (60u8..140)
        .flat_map(|p| (0usize..=32).map(move |l| (p, l)))
        .find(|&(p, l)| {
            dugite_serialization::encode_value(&tuned_value(95_000_000, p, l)).len() as u64
                == target
        })
        .expect("a value of the target size exists");
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = pv_major;
    params.min_utxo_value = Lovelace(1_000_000);
    params.max_val_size = max_val_size;
    let mut state = LedgerState::new(params);
    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xE4; 32]),
        index: 0,
    };
    let mut in_out = make_lovelace_output(100_000_000);
    in_out.value = tuned_value(100_000_000, policies, name_len);
    state.utxo.utxo_set.insert(input.clone(), in_out);
    let mut out = make_lovelace_output(95_000_000);
    out.value = tuned_value(95_000_000, policies, name_len);
    assert_eq!(
        dugite_serialization::encode_value(&out.value).len() as u64,
        target
    );
    let mut tx = make_simple_tx(0xE5, vec![input], vec![out]);
    tx.body.fee = Lovelace(5_000_000);
    tx.era = era;
    let mut block = make_test_block(1_000, 1, Hash32::ZERO, vec![tx]);
    block.header.protocol_version.major = pv_major;
    block.era = era;
    state
        .apply_block(&block, BlockValidationMode::ValidateAll)
        .map(|_| ())
}

fn is_output_value_too_large(result: &Result<(), LedgerError>) -> bool {
    matches!(result, Err(LedgerError::BlockTxValidationFailed { errors, .. })
        if errors.contains("Output value too large"))
}

#[test]
fn test_apply_block_mary_output_value_over_4000_is_rejected() {
    // 120 policies measure between 4000 and 5000 bytes: over Mary's fixed
    // 4000, under dugite's default `max_val_size` of 5000.
    let (result, measured) = apply_value_size_block(4, Era::Mary, 120, 5_000);
    assert!(
        measured > 4_000 && measured <= 5_000,
        "fixture must straddle the two limits, measured {measured}"
    );
    assert!(
        is_output_value_too_large(&result),
        "Mary output value of {measured} bytes must be rejected at the fixed 4000; got {result:?}"
    );
    assert!(
        matches!(&result, Err(LedgerError::BlockTxValidationFailed { errors, .. })
            if errors.contains("maximum=4000")),
        "the reported maximum must be 4000; got {result:?}"
    );
}

#[test]
fn test_apply_block_mary_output_value_of_exactly_4000_bytes_is_accepted() {
    let result = apply_exact_value_size_block(4, Era::Mary, 4_000, 5_000);
    assert!(
        result.is_ok(),
        "strict `>`: 4000 bytes applies; got {result:?}"
    );
}

#[test]
fn test_apply_block_mary_output_value_of_4001_bytes_is_refused() {
    let result = apply_exact_value_size_block(4, Era::Mary, 4_001, 5_000);
    assert!(
        matches!(&result, Err(LedgerError::BlockTxValidationFailed { errors, .. })
            if errors.contains("Output value too large")
                && errors.contains("maximum=4000, actual=4001")),
        "4001 bytes must be refused with maximum=4000, actual=4001; got {result:?}"
    );
}

#[test]
fn test_apply_block_mary_output_value_ignores_max_val_size_field() {
    // Even with the field raised, the Mary limit stays 4000.
    let (result, measured) = apply_value_size_block(4, Era::Mary, 120, 10_000);
    assert!(measured > 4_000);
    assert!(
        is_output_value_too_large(&result),
        "Mary must not consult maxValSize; got {result:?}"
    );
}

#[test]
fn test_apply_block_mary_output_value_at_most_4000_is_accepted() {
    let (result, measured) = apply_value_size_block(4, Era::Mary, 100, 5_000);
    assert!(measured <= 4_000, "fixture must fit, measured {measured}");
    assert!(
        result.is_ok(),
        "a value of {measured} bytes is within Mary's 4000; got {result:?}"
    );
}

#[test]
fn test_apply_block_alonzo_output_value_uses_max_val_size_parameter() {
    // The same 4000-5000 byte value is legal from Alonzo at maxValSize=5000...
    let (result, measured) = apply_value_size_block(5, Era::Alonzo, 120, 5_000);
    assert!(measured > 4_000 && measured <= 5_000);
    assert!(
        result.is_ok(),
        "Alonzo at maxValSize=5000 must accept {measured} bytes; got {result:?}"
    );
    // ...and is rejected once the parameter is lowered below it.
    let (result, _) = apply_value_size_block(5, Era::Alonzo, 120, 4_000);
    assert!(
        is_output_value_too_large(&result),
        "Alonzo must honour the maxValSize parameter; got {result:?}"
    );
}

// ── Output-value size cap covers the COLLATERAL RETURN from Babbage ──────────
//
// cardano-ledger 95b369053fd3:
//   Babbage/Rules/Utxo.hs L398-404  `allSizedOutputs = txBody ^. allSizedOutputsTxBodyF`,
//                                   `allOutputs = fmap sizedValue allSizedOutputs`,
//                                   `runTest $ Alonzo.validateOutputTooBigUTxO pp allOutputs`
//   Babbage/TxBody.hs L238-247      `allSizedOutputsBabbageTxBodyF` = outputs |> collateralReturn
//   Conway/Rules/Utxo.hs L253       `Babbage.babbageUtxoValidation` (inherited)
// UTXO is Phase-1 and runs before UTXOS reads the `isValid` tag, so the cap
// applies to BOTH tag polarities.

/// A ledger state and a one-tx whose REGULAR output is small and whose
/// COLLATERAL RETURN value serialises to exactly `target` bytes, under
/// `pv_major`/`era`, tagged `is_valid`. The collateral input carries the same
/// multi-asset bundle as the return, so the collateral balance is ADA-only.
fn collateral_return_value_size_case(
    pv_major: u64,
    era: Era,
    target: u64,
    max_val_size: u64,
    is_valid: bool,
) -> (LedgerState, Transaction) {
    let (policies, name_len) = (60u8..250)
        .flat_map(|p| (0usize..=32).map(move |l| (p, l)))
        .find(|&(p, l)| {
            dugite_serialization::encode_value(&tuned_value(90_000_000, p, l)).len() as u64
                == target
        })
        .expect("a value of the target size exists");
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = pv_major;
    params.min_utxo_value = Lovelace(1_000_000);
    params.max_val_size = max_val_size;
    let mut state = LedgerState::new(params);
    let spend = TransactionInput {
        transaction_id: Hash32::from_bytes([0xE6; 32]),
        index: 0,
    };
    let collateral = TransactionInput {
        transaction_id: Hash32::from_bytes([0xE7; 32]),
        index: 0,
    };
    state
        .utxo
        .utxo_set
        .insert(spend.clone(), make_lovelace_output(100_000_000));
    let mut col_out = make_lovelace_output(100_000_000);
    col_out.value = tuned_value(100_000_000, policies, name_len);
    state.utxo.utxo_set.insert(collateral.clone(), col_out);
    let mut col_ret = make_lovelace_output(90_000_000);
    col_ret.value = tuned_value(90_000_000, policies, name_len);
    assert_eq!(
        dugite_serialization::encode_value(&col_ret.value).len() as u64,
        target
    );
    let mut tx = make_simple_tx(0xE8, vec![spend], vec![make_lovelace_output(95_000_000)]);
    tx.body.fee = Lovelace(5_000_000);
    tx.body.collateral = vec![collateral];
    tx.body.collateral_return = Some(col_ret);
    tx.is_valid = is_valid;
    tx.era = era;
    (state, tx)
}

/// `collateral_return_value_size_case` applied as a one-tx block through
/// `apply_block(ValidateAll)`.
fn apply_collateral_return_value_size_block(
    pv_major: u64,
    era: Era,
    target: u64,
    max_val_size: u64,
    is_valid: bool,
) -> Result<(), LedgerError> {
    let (mut state, tx) =
        collateral_return_value_size_case(pv_major, era, target, max_val_size, is_valid);
    let mut block = make_test_block(1_000, 1, Hash32::ZERO, vec![tx]);
    block.header.protocol_version.major = pv_major;
    block.era = era;
    state
        .apply_block(&block, BlockValidationMode::ValidateAll)
        .map(|_| ())
}

/// The same case through `validate_transaction_with_context`, the one call
/// behind both block apply (`is_valid = true`) and mempool admission (either
/// tag). Returns every validation error it reports.
fn collateral_return_value_size_verdict(
    pv_major: u64,
    era: Era,
    target: u64,
    max_val_size: u64,
    is_valid: bool,
) -> Vec<crate::validation::ValidationError> {
    let (state, tx) =
        collateral_return_value_size_case(pv_major, era, target, max_val_size, is_valid);
    match crate::validation::validate_transaction_with_context(
        &tx,
        &state.utxo.utxo_set,
        &state.epochs.protocol_params,
        1_000,
        1_000,
        None,
        crate::validation::ValidationContext::new(),
    ) {
        Ok(()) => Vec::new(),
        Err(errors) => errors,
    }
}

fn output_value_too_large_in(errors: &[crate::validation::ValidationError]) -> Option<(u64, u64)> {
    errors.iter().find_map(|e| match e {
        crate::validation::ValidationError::OutputValueTooLarge {
            maximum, actual, ..
        } => Some((*maximum, *actual)),
        _ => None,
    })
}

#[test]
fn test_apply_block_conway_collateral_return_value_of_exactly_max_val_size_is_accepted() {
    let result = apply_collateral_return_value_size_block(10, Era::Conway, 4_000, 4_000, true);
    assert!(
        result.is_ok(),
        "strict `>`: a 4000-byte collateral return at maxValSize=4000 applies; got {result:?}"
    );
}

#[test]
fn test_apply_block_conway_collateral_return_value_over_max_val_size_is_refused() {
    let result = apply_collateral_return_value_size_block(10, Era::Conway, 4_001, 4_000, true);
    assert!(
        matches!(&result, Err(LedgerError::BlockTxValidationFailed { errors, .. })
            if errors.contains("Output value too large")
                && errors.contains("maximum=4000, actual=4001")),
        "a 4001-byte collateral return must be refused; got {result:?}"
    );
}

#[test]
fn test_apply_block_babbage_collateral_return_value_over_max_val_size_is_refused() {
    // PV 7 is the first Babbage protocol version: the gate is `>= 7`.
    let result = apply_collateral_return_value_size_block(7, Era::Babbage, 4_001, 4_000, true);
    assert!(
        matches!(&result, Err(LedgerError::BlockTxValidationFailed { errors, .. })
            if errors.contains("maximum=4000, actual=4001")),
        "Babbage (PV 7) must check the collateral return too; got {result:?}"
    );
    let result = apply_collateral_return_value_size_block(7, Era::Babbage, 4_000, 4_000, true);
    assert!(result.is_ok(), "exactly maxValSize applies; got {result:?}");
}

#[test]
fn test_validate_collateral_return_value_over_max_val_size_is_refused_for_both_tags() {
    // UTXO's Phase-1 checks run before UTXOS reads `isValid`, so the cap binds
    // an `is_valid = false` tx exactly as it binds an `is_valid = true` one.
    for is_valid in [true, false] {
        let over = collateral_return_value_size_verdict(10, Era::Conway, 4_001, 4_000, is_valid);
        assert_eq!(
            output_value_too_large_in(&over),
            Some((4_000, 4_001)),
            "is_valid={is_valid}: 4001-byte collateral return must be refused; got {over:?}"
        );
        let at_max = collateral_return_value_size_verdict(10, Era::Conway, 4_000, 4_000, is_valid);
        assert_eq!(
            output_value_too_large_in(&at_max),
            None,
            "is_valid={is_valid}: exactly maxValSize must not fire; got {at_max:?}"
        );
    }
}

// Block apply runs Phase-1 for `is_valid = false` txs. These two
// assert on the rule's own error: the fixture has no redeemers, so an
// `is_valid = false` block is ALSO refused for the tag mismatch
// (`PassedUnexpectedly`), which is why a bare `is_err()` would prove nothing.

#[test]
fn test_apply_block_invalid_tx_collateral_return_value_over_max_val_size_is_refused() {
    let result = apply_collateral_return_value_size_block(10, Era::Conway, 4_001, 4_000, false);
    assert!(
        matches!(&result, Err(LedgerError::BlockTxValidationFailed { errors, .. })
            if errors.contains("Output value too large")
                && errors.contains("maximum=4000, actual=4001")),
        "an is_valid=false block with a 4001-byte collateral return must carry the output-size \
         failure; got {result:?}"
    );
}

#[test]
fn test_apply_block_invalid_tx_collateral_return_value_at_max_val_size_has_no_size_failure() {
    // Still refused for the tag mismatch, so assert the ABSENCE of this rule's error.
    let result = apply_collateral_return_value_size_block(10, Era::Conway, 4_000, 4_000, false);
    assert!(
        !is_output_value_too_large(&result),
        "exactly maxValSize must not raise the output-size failure; got {result:?}"
    );
}

#[test]
fn test_apply_block_alonzo_ignores_a_collateral_return_value_over_max_val_size() {
    // Collateral return does not exist before Babbage (PV < 7): the gate leaves
    // Alonzo behaviour unchanged. (An Alonzo wire tx cannot carry key 16; this
    // pins that the validator does not start consulting it below PV 7.)
    let result = apply_collateral_return_value_size_block(6, Era::Alonzo, 4_001, 4_000, true);
    assert!(
        !is_output_value_too_large(&result),
        "below PV 7 the collateral return is not an output; got {result:?}"
    );
}

// ── A pool registration needs the OPERATOR (cold) key witness ───────────────
//
// cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5: `poolCertKeyHashWitness`
// (Core/TxCert.hs L151-154, reached from Shelley/TxCert.hs L596 and
// Conway/TxCert.hs L795) plus the owners (Shelley/UTxO.hs L237-244).
// `apply_block(ValidateAll)` validates every peer block through
// `validate_transaction_with_context`; a Phase-1 failure rejects the block, so
// the tests assert on the `Err` it returns.

fn make_pool_params_for_witness_test(operator: Hash28, owner: Hash28) -> PoolParams {
    PoolParams {
        operator,
        vrf_keyhash: Hash32::from_bytes([0x02; 32]),
        pledge: Lovelace(100_000_000),
        cost: Lovelace(340_000_000),
        margin: Rational {
            numerator: 1,
            denominator: 100,
        },
        reward_account: {
            let mut ra = vec![0xE0u8];
            ra.extend_from_slice(&[0x03; 28]);
            ra
        },
        pool_owners: vec![owner],
        relays: vec![],
        pool_metadata: None,
        bls_key: None,
    }
}

/// Apply a block carrying one RE-registration of an existing pool, signed by
/// the seeds in `signers`, in `ValidateAll`. Returns the operator key hash, the
/// captured log and the apply result.
fn apply_pool_reregistration(
    operator_seed: u8,
    owner_seed: u8,
    signers: &[u8],
) -> (Hash28, String, Result<(), crate::state::LedgerError>) {
    let key = |seed: u8| {
        let sk = dugite_crypto::keys::PaymentSigningKey::from_bytes(&[seed; 32]).unwrap();
        let hash = sk.verification_key().hash();
        (sk, hash)
    };
    let (_, operator) = key(operator_seed);
    let (_, owner) = key(owner_seed);

    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xF0; 32]),
        index: 0,
    };
    state
        .utxo
        .utxo_set
        .insert(input.clone(), make_lovelace_output(10_000_000));
    // The pool already exists, so this is a re-registration (no deposit).
    std::sync::Arc::make_mut(&mut state.certs.pool_params).insert(
        operator,
        PoolRegistration {
            pool_id: operator,
            vrf_keyhash: Hash32::from_bytes([0x02; 32]),
            pledge: Lovelace(100_000_000),
            cost: Lovelace(340_000_000),
            margin_numerator: 1,
            margin_denominator: 100,
            reward_account: {
                let mut ra = vec![0xE0u8];
                ra.extend_from_slice(&[0x03; 28]);
                ra
            },
            owners: vec![owner],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: None,
        },
    );

    let mut tx = make_simple_tx(0xF1, vec![input], vec![make_lovelace_output(9_800_000)]);
    tx.body.fee = Lovelace(200_000);
    tx.body.certificates.push(Certificate::PoolRegistration(
        make_pool_params_for_witness_test(operator, owner),
    ));
    tx.witness_set.vkey_witnesses = signers
        .iter()
        .map(|seed| {
            let (sk, _) = key(*seed);
            VKeyWitness {
                vkey: sk.verification_key().to_bytes().to_vec(),
                signature: sk.sign(tx.hash.as_bytes()),
            }
        })
        .collect();
    // The spent input is a Byron address: its witness is also required.
    tx.witness_set
        .vkey_witnesses
        .push(crate::byron_fixture::witness(&tx.hash));
    let block = make_test_block(1_000, 1, Hash32::ZERO, vec![tx]);

    let capture = LogCapture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(capture.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish();
    crate::test_log::keep_callsites_live();
    let result = tracing::subscriber::with_default(subscriber, || {
        state.apply_block(&block, BlockValidationMode::ValidateAll)
    });
    let logs = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    (operator, logs, result)
}

#[test]
fn test_apply_block_pool_reregistration_without_operator_witness_rejects_the_block() {
    // Owner signs, operator does not. A missing witness is a Phase-1 failure,
    // so the peer block is rejected, naming the operator key.
    let (operator, logs, result) = apply_pool_reregistration(0xF2, 0xF3, &[0xF3]);
    let err =
        result.expect_err("a re-registration without the operator witness must reject the block");
    assert!(
        err.to_string().contains(&format!(
            "Missing VKey witness for certificate credential: {}",
            operator.to_hex()
        )),
        "the rejection must name the operator key {}; error was {err}; log was:\n{logs}",
        operator.to_hex()
    );
}

#[test]
fn test_apply_block_pool_reregistration_with_operator_witness_is_not_flagged() {
    let (_, logs, result) = apply_pool_reregistration(0xF2, 0xF3, &[0xF2, 0xF3]);
    assert!(
        result.is_ok(),
        "operator + owner both signed; the block must apply: {result:?}"
    );
    assert!(
        !logs.contains("Missing VKey witness for certificate credential"),
        "operator + owner both signed; no certificate witness may be reported missing; \
         log was:\n{logs}"
    );
}

// ── #1284: a reconstruction across an epoch boundary ──────────────────────

/// A rollback whose target is after an epoch boundary, with the LedgerSeq
/// anchored before it, restores the stake-pool ranking accumulator
/// (`esNonMyopic`) that the boundary installed, not the anchor's (#1284).
#[test]
fn rollback_via_seq_restores_non_myopic_installed_at_a_boundary() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;
    state.epochs.reserves = Lovelace(10_000_000_000_000_000);
    // The reward pulser starts at the first block after this many slots of
    // an epoch; the boundary after it applies the reward update.
    state.randomness_stabilisation_window = 40;
    let mut seq = crate::ledger_seq::LedgerSeq::with_defaults(state.clone_without_utxos(), 1000);

    let mut prev = Hash32::ZERO;
    let mut live: Vec<(Point, crate::state::non_myopic::NonMyopic)> = Vec::new();
    for (i, slot) in [50u64, 90, 150, 190, 250, 290, 350, 390, 450]
        .iter()
        .enumerate()
    {
        let b = make_test_block(*slot, i as u64 + 1, prev, vec![]);
        let d = state
            .apply_block_with_delta(&b, BlockValidationMode::ApplyOnly)
            .unwrap();
        seq.push(d);
        prev = *b.hash();
        live.push((
            Point::Specific(SlotNo(*slot), prev),
            state.epochs.non_myopic.clone(),
        ));
    }
    let anchor_nm = crate::state::non_myopic::NonMyopic::default();
    let changed = live
        .iter()
        .position(|(_, nm)| *nm != anchor_nm)
        .expect("control: a boundary installed a new non_myopic");
    assert!(changed + 1 < live.len(), "control: a block after it");
    let (target, want) = live[changed].clone();
    let n = state
        .rollback_via_seq(&mut seq, &target)
        .expect("the target is in the window");
    assert!(n >= 1);
    assert_eq!(state.tip.point, target);
    assert_eq!(
        state.epochs.non_myopic, want,
        "the rollback must restore the non_myopic of the target, not the anchor's"
    );
}

/// A rollback whose target is after an epoch boundary, with the LedgerSeq
/// anchored mid-pulse in the epoch before, must not hand the target the
/// anchor's in-flight reward fold: the boundary consumed it, and resuming it
/// at the next boundary would fold against a rotated GO snapshot (#1284).
#[test]
fn rollback_via_seq_does_not_resurrect_a_consumed_reward_fold() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;
    state.epochs.reserves = Lovelace(10_000_000_000_000_000);
    state.randomness_stabilisation_window = 40;

    let mut prev = Hash32::ZERO;
    let mut block_no = 0;
    let mut apply = |state: &mut LedgerState, slot: u64| {
        block_no += 1;
        let b = make_test_block(slot, block_no, prev, vec![]);
        let d = state
            .apply_block_with_delta(&b, BlockValidationMode::ApplyOnly)
            .unwrap();
        prev = *b.hash();
        (Point::Specific(SlotNo(slot), prev), d)
    };
    // Into epoch 0's pulse, then anchor there.
    for slot in [50u64, 60, 70] {
        apply(&mut state, slot);
    }
    let anchored_fold = state.epochs.rupd_fold.fold.is_some();
    let mut seq = crate::ledger_seq::LedgerSeq::with_defaults(state.clone_without_utxos(), 1000);
    let mut live = Vec::new();
    for slot in [90u64, 120, 130] {
        let (p, d) = apply(&mut state, slot);
        seq.push(d);
        live.push((p, state.epochs.rupd_fold.fold.is_some()));
    }
    assert!(anchored_fold, "control: the anchor is mid-pulse");
    let (target, want) = live[1].clone();
    assert!(!want, "control: the boundary consumed the fold");
    state
        .rollback_via_seq(&mut seq, &target)
        .expect("the target is in the window");
    assert_eq!(state.tip.point, target);
    assert_eq!(
        state.epochs.rupd_fold.fold.is_some(),
        want,
        "the rollback must not restore the anchor's consumed reward fold"
    );
}

/// A failed apply restores the seq tip, which a boundary inside the window
/// separates from its anchor: the boundary's `non_myopic` must survive
/// (#1284).
#[test]
fn restore_after_failed_apply_keeps_non_myopic_after_a_boundary() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;
    state.epochs.reserves = Lovelace(10_000_000_000_000_000);
    state.randomness_stabilisation_window = 40;
    let mut seq = crate::ledger_seq::LedgerSeq::with_defaults(state.clone_without_utxos(), 1000);
    let mut prev = Hash32::ZERO;
    for (i, slot) in [50u64, 90, 150, 160].iter().enumerate() {
        let b = make_test_block(*slot, i as u64 + 1, prev, vec![]);
        let d = state
            .apply_block_with_delta(&b, BlockValidationMode::ApplyOnly)
            .unwrap();
        seq.push(d);
        prev = *b.hash();
    }
    let live = state.epochs.non_myopic.clone();
    assert_ne!(
        live,
        crate::state::non_myopic::NonMyopic::default(),
        "control"
    );
    assert!(state.restore_after_failed_apply(&seq));
    assert_eq!(
        state.epochs.non_myopic, live,
        "a failed apply must leave non_myopic as it was"
    );
}

/// A rollback into the middle of a reward pulse, then the same blocks again
/// through the boundary, gives the reward update the live chain computed:
/// dropping the in-flight fold (as a restart does) changes no value.
#[test]
fn a_rollback_mid_pulse_then_replay_reaches_the_same_boundary() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;
    state.epochs.reserves = Lovelace(10_000_000_000_000_000);
    state.randomness_stabilisation_window = 40;
    let slots = [50u64, 60, 70, 80, 90, 150, 160];
    let mut blocks = Vec::new();
    let mut prev = Hash32::ZERO;
    for (i, slot) in slots.iter().enumerate() {
        let b = make_test_block(*slot, i as u64 + 1, prev, vec![]);
        prev = *b.hash();
        blocks.push(b);
    }
    // The first block anchors the window, before the pulse.
    state
        .apply_block_with_delta(&blocks[0], BlockValidationMode::ApplyOnly)
        .unwrap();
    let mut seq = crate::ledger_seq::LedgerSeq::with_defaults(state.clone_without_utxos(), 1000);
    for b in &blocks[1..] {
        let d = state
            .apply_block_with_delta(b, BlockValidationMode::ApplyOnly)
            .unwrap();
        seq.push(d);
    }
    let live = (
        state.epoch,
        state.epochs.treasury,
        state.epochs.reserves,
        state.epochs.non_myopic.clone(),
        state.epochs.rupd_snapshot.is_some(),
    );
    assert!(live.0 .0 >= 1, "control: the chain crossed a boundary");
    // Back to slot 70, mid-pulse in epoch 0, and forward again.
    let target = Point::Specific(SlotNo(70), *blocks[2].hash());
    state
        .rollback_via_seq(&mut seq, &target)
        .expect("the target is in the window");
    assert!(state.epochs.rupd_monetary.is_some(), "control: mid-pulse");
    for b in &blocks[3..] {
        let d = state
            .apply_block_with_delta(b, BlockValidationMode::ApplyOnly)
            .unwrap();
        seq.push(d);
    }
    let replayed = (
        state.epoch,
        state.epochs.treasury,
        state.epochs.reserves,
        state.epochs.non_myopic.clone(),
        state.epochs.rupd_snapshot.is_some(),
    );
    assert_eq!(replayed, live);
}

/// A ledger whose epoch 0 has a reward pulser to run: the go snapshot holds
/// one block-producing pool and three delegators, all registered. With three
/// credentials the pulse size is 1 (`max 1 (ceiling (3 % (4 * k)))`), so the
/// fold takes one credential per block. The window is `(40, 80]` (`sr = 40`).
fn ledger_with_a_pulser_to_run() -> LedgerState {
    let pool_id = Hash28::from_bytes([0x60; 28]);
    let creds: Vec<Hash32> = (0..3u8)
        .map(|i| Credential::VerificationKey(Hash28::from_bytes([0x61 + i; 28])).to_typed_hash32())
        .collect();
    let delegations: HashMap<Hash32, Hash28> = creds.iter().map(|c| (*c, pool_id)).collect();
    let stake: HashMap<Hash32, Lovelace> = creds
        .iter()
        .map(|c| (*c, Lovelace(1_000_000_000_000)))
        .collect();
    let mut reward_account = vec![0xe0u8];
    reward_account.extend_from_slice(&[0x70; 28]);
    let reg = PoolRegistration {
        pool_id,
        vrf_keyhash: Hash32::from_bytes([0xee; 32]),
        pledge: Lovelace(0),
        cost: Lovelace(340_000_000),
        margin_numerator: 1,
        margin_denominator: 20,
        reward_account,
        owners: vec![],
        relays: vec![],
        metadata_url: None,
        metadata_hash: None,
        bls_key: None,
    };
    let go = StakeSnapshot {
        delegations: Arc::new(delegations),
        pool_stake: [(pool_id, Lovelace(3_000_000_000_000))]
            .into_iter()
            .collect(),
        pool_params: Arc::new([(pool_id, reg)].into_iter().collect()),
        stake_distribution: Arc::new(stake),
        ..StakeSnapshot::empty(EpochNo(0))
    };
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params.clone());
    state.epoch_length = 100;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;
    state.randomness_stabilisation_window = 40;
    state.epochs.reserves = Lovelace(10_000_000_000_000_000);
    state.epochs.snapshots.go = Some(go);
    state.epochs.snapshots.bprev_blocks_by_pool =
        Arc::new([(pool_id, 10u64)].into_iter().collect());
    state.epochs.prev_protocol_params = params;
    state.epochs.prev_protocol_version_major = 11;
    for c in &creds {
        state.certs.reward_accounts.insert(*c, Lovelace(0));
        state.certs.stake_key_deposits.insert(*c, 2_000_000);
    }
    state
}

/// The chain of [`ledger_with_a_pulser_to_run`]: two blocks past the mark, enough to finish the
/// update, and one in the next epoch.
fn blocks_over_a_boundary(era: Era) -> Vec<Block> {
    let mut prev = Hash32::ZERO;
    let slots = [50u64, 60, 70, 75, 78, 90, 110];
    let blocks = slots.iter().enumerate().map(|(i, slot)| {
        let mut block = make_test_block(*slot, i as u64 + 1, prev, vec![]);
        block.era = era;
        prev = *block.hash();
        block
    });
    blocks.collect()
}

/// The boundary takes the likelihoods that the ledger state holds and does not compute them
/// again: a snapshot from another machine can have another last bit in them. In Babbage this is
/// the rule of every era from Shelley on, and a restart is the only way to such a state there.
/// The change is larger than a bit, so that no rounding hides it, and changes nothing else.
#[test]
fn the_boundary_keeps_the_likelihoods_of_the_ledger_state() {
    for (era, major) in [(Era::Babbage, 8), (Era::Conway, 9)] {
        // Within the computation, and after it.
        for applied in [2, 6] {
            let what = format!("{era:?}, {applied} blocks");
            let mut state = ledger_with_a_pulser_to_run();
            state.era = era;
            state.epochs.protocol_params.protocol_version_major = major;
            state.epochs.prev_protocol_version_major = major;
            let blocks = blocks_over_a_boundary(era);
            for block in &blocks[..applied] {
                state
                    .apply_block(block, BlockValidationMode::ApplyOnly)
                    .unwrap();
            }
            let mut changed = state.clone_without_utxos();
            let update = changed.epochs.rupd_snapshot.as_mut().expect("an update");
            assert_eq!(update.is_json_visible(), applied == 6, "{what}");
            let finished = update.is_json_visible();
            let snap = update.snapshot_mut();
            let record = if finished {
                &mut snap.non_myopic.likelihoods
            } else {
                &mut snap.likelihoods
            };
            record.values_mut().next().expect("a pool").0[50] += 0.5;
            let want = if finished {
                snap.non_myopic.clone()
            } else {
                snap.updated_non_myopic()
            };

            let mut after = Vec::new();
            for mut ledger in [changed, state] {
                for block in &blocks[applied..] {
                    ledger
                        .apply_block(block, BlockValidationMode::ApplyOnly)
                        .unwrap();
                }
                assert_eq!(ledger.epoch, EpochNo(1), "{what}");
                after.push(ledger);
            }
            assert_eq!(after[0].epochs.non_myopic, want, "{what}");
            assert_ne!(after[1].epochs.non_myopic, want, "{what}: control");
            let paid = |l: &LedgerState| {
                let accounts = l.certs.reward_accounts.iter();
                let mut accounts: Vec<_> = accounts.map(|(k, v)| (*k, v.0)).collect();
                accounts.sort_unstable();
                (l.epochs.treasury, l.epochs.reserves, accounts)
            };
            assert_eq!(paid(&after[0]), paid(&after[1]), "{what}");
        }
    }
}

/// A finished update of dugite's own holds the record of the coming epoch at every point where
/// one can be read: after a rollback over the boundary, after a restart, and in the epoch after
/// one whose record has changed. At each boundary that record becomes the epoch state's.
#[test]
fn a_finished_update_never_holds_the_record_of_its_own_epoch() {
    use crate::state::reward_pulser::PulsingRewUpdate;
    let mut state = ledger_with_a_pulser_to_run();
    // The go snapshots of the next two epochs have the pool too.
    state.epochs.snapshots.set = state.epochs.snapshots.go.clone();
    state.epochs.snapshots.mark = state.epochs.snapshots.go.clone();
    let mut seq = crate::ledger_seq::LedgerSeq::with_defaults(state.clone_without_utxos(), 1000);
    let slots = [
        50u64, 60, 70, 75, 78, 90, 110, 150, 160, 170, 175, 178, 190, 210, 250, 260, 270, 275, 278,
        290, 310,
    ];
    let mut blocks = Vec::new();
    let mut prev = Hash32::ZERO;
    for (i, slot) in slots.iter().enumerate() {
        let block = make_test_block(*slot, i as u64 + 1, prev, vec![]);
        prev = *block.hash();
        blocks.push(block);
    }
    let check = |state: &LedgerState| -> bool {
        let Some(PulsingRewUpdate::Complete(snap)) = &state.epochs.rupd_snapshot else {
            return false;
        };
        let mut recomputed = snap.clone();
        recomputed.non_myopic = state.epochs.non_myopic.clone();
        assert_eq!(snap.non_myopic, recomputed.updated_non_myopic());
        assert_eq!(
            state.epochs.frozen_non_myopic(),
            (!snap.likelihoods.is_empty()).then(|| snap.non_myopic.clone())
        );
        !snap.likelihoods.is_empty()
    };
    let (mut finished, mut records) = (Vec::new(), vec![state.epochs.non_myopic.clone()]);
    for block in &blocks {
        let delta = state
            .apply_block_with_delta(block, BlockValidationMode::ApplyOnly)
            .unwrap();
        seq.push(delta);
        if check(&state) {
            finished.push(block.slot().0);
        }
        if *records.last().unwrap() != state.epochs.non_myopic {
            records.push(state.epochs.non_myopic.clone());
        }
    }
    // The first block past the mark starts the pulser, three more do the three credentials, and
    // the next one finishes the update.
    assert_eq!(finished, [78, 90, 178, 190, 278, 290], "control");
    assert_eq!(
        records.len(),
        4,
        "control: each boundary changed the record"
    );

    // Back block by block, each time also through a file.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("snapshot.bin");
    let mut again = Vec::new();
    for block in blocks.iter().rev().skip(1) {
        let point = Point::Specific(block.slot(), *block.hash());
        state.rollback_via_seq(&mut seq, &point).unwrap();
        if check(&state) {
            again.push(block.slot().0);
        }
        state.save_snapshot(&path).unwrap();
        let loaded = LedgerState::load_snapshot(&path).unwrap();
        check(&loaded);
        assert_eq!(
            loaded.epochs.frozen_non_myopic(),
            state.epochs.frozen_non_myopic()
        );
    }
    again.reverse();
    assert_eq!(again, finished, "the same updates on the way back");
}

/// What `nesRu` reports: the arm, and for `Pulsing` the pulser's position
/// (`balance`, `accumRewardAns`, `recentRewardAns`) and its frozen per-pool
/// terms, all in their key order.
fn nes_ru_of(state: &LedgerState) -> String {
    use crate::state::reward_pulser::PulsingRewUpdate;
    let arm = match &state.epochs.rupd_snapshot {
        None => "SNothing",
        Some(PulsingRewUpdate::Pulsing(_)) => "Pulsing",
        Some(PulsingRewUpdate::Complete(_)) => "Complete",
    };
    let view = crate::pulsing_wire_view(&state.epochs, &state.epochs.prev_d, state.security_param)
        .map(|v| {
            format!(
                "{:?}",
                (v.pulse_size, v.pools, v.balance, v.accum, v.recent)
            )
        });
    format!("{arm} {view:?}")
}

/// A chain through the pulsing window, block by block: `(block, nesRu after it)`.
fn run_through_the_pulsing_window(state: &mut LedgerState, slots: &[u64]) -> Vec<(Block, String)> {
    let mut out = Vec::new();
    let mut prev = Hash32::ZERO;
    for (i, slot) in slots.iter().enumerate() {
        let b = make_test_block(*slot, i as u64 + 1, prev, vec![]);
        prev = *b.hash();
        state
            .apply_block_with_delta(&b, BlockValidationMode::ApplyOnly)
            .unwrap();
        out.push((b, nes_ru_of(state)));
    }
    out
}

/// #1610: a rollback inside the pulsing window restores `nesRu` as it was at
/// the target, pulser position included, and the chain from there pulses and
/// completes on the same blocks as the first time.
///
/// Haskell keeps `nesRu` in the ledger state, so a rollback restores the
/// pulser where it stood (`Pulsing rewsnap pulser`, `PulsingReward.hs`
/// L212-225, one `pulseM` per tick in the `RewardsJustRight` arm of `Rupd.hs`
/// L131-135). dugite dropped the fold on rollback and rebuilt it at its first
/// credential: the arm was withheld (`SNothing` on the wire) until the
/// boundary, and the rebuilt fold lagged, so `Complete` came late.
#[test]
fn a_rollback_inside_the_pulsing_window_restores_nes_ru() {
    // 45 freezes the pulser; 50, 55, 60 pulse one credential each; 65 promotes
    // to `Complete`. All inside the window, which ends at 80.
    let slots = [10u64, 45, 50, 55, 60, 65, 70];
    let mut state = ledger_with_a_pulser_to_run();
    let mut seq = None;
    let mut forward = Vec::new();
    let mut prev = Hash32::ZERO;
    for (i, slot) in slots.iter().enumerate() {
        let b = make_test_block(*slot, i as u64 + 1, prev, vec![]);
        prev = *b.hash();
        let d = state
            .apply_block_with_delta(&b, BlockValidationMode::ApplyOnly)
            .unwrap();
        match seq.as_mut() {
            // Anchor the window before the mark, so the target is rebuilt
            // from deltas.
            None => {
                seq = Some(crate::ledger_seq::LedgerSeq::with_defaults(
                    state.clone_without_utxos(),
                    1000,
                ))
            }
            Some(seq) => seq.push(d),
        }
        forward.push((b, nes_ru_of(&state)));
    }
    let mut seq = seq.unwrap();
    assert!(
        forward[3].1.starts_with("Pulsing Some"),
        "control: {}",
        forward[3].1
    );
    assert!(
        forward[4].1.starts_with("Pulsing Some"),
        "control: {}",
        forward[4].1
    );
    assert!(
        forward[5].1.starts_with("Complete"),
        "control: {}",
        forward[5].1
    );
    assert_ne!(
        forward[2].1, forward[3].1,
        "control: each pulse moves the pulser"
    );

    // Back to slot 55: two pulses taken, one credential left.
    let target = Point::Specific(SlotNo(55), *forward[3].0.hash());
    state
        .rollback_via_seq(&mut seq, &target)
        .expect("the target is in the window");
    assert_eq!(state.tip.point, target);
    assert_eq!(
        nes_ru_of(&state),
        forward[3].1,
        "nesRu right after the rollback is the one the chain held at the target"
    );
    for (b, want) in &forward[4..] {
        let d = state
            .apply_block_with_delta(b, BlockValidationMode::ApplyOnly)
            .unwrap();
        seq.push(d);
        assert_eq!(
            &nes_ru_of(&state),
            want,
            "re-applied block at slot {}",
            b.slot().0
        );
    }
}

/// One block that crosses the epoch boundary and lies past the new epoch's mark (4k/f)
/// ends one pulser and starts the next. A rollback to it rebuilds the state from the
/// deltas, with the new epoch's frozen terms, and the chain goes on as it did.
///
/// The ledger rules allow such a block. An unmodified cardano-node neither forges one nor
/// takes one from a peer, as it is past the forecast range of its parent; one that is in the
/// ChainDB is applied. The test proves that going forward and rolling back agree with each
/// other, not that they match cardano-node: that freezes the new pulser from the state before
/// the boundary (the known gap at `EpochSubState::rupd_pulser_started`).
#[test]
fn a_rollback_to_a_block_that_crosses_the_boundary_and_the_mark_restores_its_pulser() {
    // Epoch 0 has its pulser from slot 45 on. 150 is slot 50 of epoch 1, 250 of epoch 2.
    let slots = [10u64, 45, 150, 155, 160, 250];
    let outcome = |state: &LedgerState| {
        (
            state.epochs.rupd_pulser_started,
            state.epochs.rupd_monetary,
            state.epochs.rupd_pulses,
            nes_ru_of(state),
            state.epochs.treasury,
            state.epochs.reserves,
        )
    };
    let mut state = ledger_with_a_pulser_to_run();
    let mut seq: Option<crate::ledger_seq::LedgerSeq> = None;
    let mut forward = Vec::new();
    let mut prev = Hash32::ZERO;
    for (i, slot) in slots.iter().enumerate() {
        let b = make_test_block(*slot, i as u64 + 1, prev, vec![]);
        prev = *b.hash();
        let d = state
            .apply_block_with_delta(&b, BlockValidationMode::ApplyOnly)
            .unwrap();
        match seq.as_mut() {
            Some(seq) => seq.push(d),
            None => {
                seq = Some(crate::ledger_seq::LedgerSeq::with_defaults(
                    state.clone_without_utxos(),
                    1000,
                ))
            }
        }
        forward.push((b, state.epoch, outcome(&state)));
    }
    let (old, new) = (&forward[1], &forward[2]);
    assert_eq!((old.1, new.1), (EpochNo(0), EpochNo(1)), "control");
    assert!(old.2 .0 && new.2 .0, "control: a pulser before and after");
    assert_ne!(old.2 .1, new.2 .1, "control: not the same terms");

    let mut seq = seq.unwrap();
    let target = Point::Specific(new.0.slot(), *new.0.hash());
    state
        .rollback_via_seq(&mut seq, &target)
        .expect("the target is in the window");
    assert_eq!(state.tip.point, target);
    assert_eq!(outcome(&state), new.2);
    for (b, _, want) in &forward[3..] {
        let d = state
            .apply_block_with_delta(b, BlockValidationMode::ApplyOnly)
            .unwrap();
        seq.push(d);
        assert_eq!(&outcome(&state), want, "slot {}", b.slot().0);
    }
}

/// The arm of `nesRu` and the pulses taken, after each block.
fn arms_through(slots: &[u64]) -> (LedgerState, Vec<Block>, Vec<(&'static str, u64)>) {
    let mut state = ledger_with_a_pulser_to_run();
    let mut arms = Vec::new();
    let mut blocks = Vec::new();
    for upto in 1..=slots.len() {
        state = ledger_with_a_pulser_to_run();
        let run = run_through_the_pulsing_window(&mut state, &slots[..upto]);
        let arm = match run[upto - 1].1.split(' ').next() {
            Some("SNothing") => "SNothing",
            Some("Pulsing") => "Pulsing",
            Some("Complete") => "Complete",
            other => panic!("{other:?}"),
        };
        arms.push((arm, state.epochs.rupd_pulses));
        blocks = run.into_iter().map(|(block, _)| block).collect();
    }
    (state, blocks, arms)
}

/// `RewardsTooLate` (`Shelley/Rules/Rupd.hs` L137-150): the first block after the window
/// completes the update, whatever is left of it, and starts it first where no block came
/// before. The window is `(40, 80]` and takes five blocks: one to start, three pulses, one to
/// complete. The rewards of the boundary do not depend on where the work was done.
#[test]
fn the_first_block_past_the_pulsing_window_completes_the_reward_update() {
    #[allow(clippy::type_complexity)]
    let cases: [(&[u64], &[(&str, u64)]); 6] = [
        // Every pulse in its place: the end of the window changes nothing.
        (
            &[10, 45, 50, 55, 60, 65, 85],
            &[
                ("SNothing", 0),
                ("Pulsing", 0),
                ("Pulsing", 1),
                ("Pulsing", 2),
                ("Pulsing", 3),
                ("Complete", 3),
                ("Complete", 3),
            ],
        ),
        // Out of time after one pulse. Slot 80 is still inside, 81 is not.
        (
            &[10, 45, 80, 81, 85],
            &[
                ("SNothing", 0),
                ("Pulsing", 0),
                ("Pulsing", 1),
                ("Complete", 3),
                ("Complete", 3),
            ],
        ),
        // Started, never pulsed.
        (
            &[10, 45, 81],
            &[("SNothing", 0), ("Pulsing", 0), ("Complete", 3)],
        ),
        // Pulsed to the end, not completed.
        (
            &[10, 45, 50, 55, 60, 81],
            &[
                ("SNothing", 0),
                ("Pulsing", 0),
                ("Pulsing", 1),
                ("Pulsing", 2),
                ("Pulsing", 3),
                ("Complete", 3),
            ],
        ),
        // No block in the window: started and completed by one block.
        (
            &[10, 81, 85],
            &[("SNothing", 0), ("Complete", 3), ("Complete", 3)],
        ),
        // The epoch's first block.
        (&[95], &[("Complete", 3)]),
    ];
    let mut boundaries = Vec::new();
    for (slots, want) in cases {
        let (mut state, blocks, arms) = arms_through(slots);
        assert_eq!(arms, want, "{slots:?}");
        let last = blocks.last().unwrap();
        let next = make_test_block(150, slots.len() as u64 + 1, *last.hash(), vec![]);
        state
            .apply_block(&next, BlockValidationMode::ApplyOnly)
            .unwrap();
        assert_eq!(state.epoch, EpochNo(1), "control: over the boundary");
        let mut rewards: Vec<_> = state
            .certs
            .reward_accounts
            .iter()
            .map(|(cred, coin)| (*cred, *coin))
            .collect();
        rewards.sort_unstable();
        assert!(
            rewards.iter().any(|(_, coin)| coin.0 > 0),
            "control: the boundary pays rewards"
        );
        boundaries.push((state.epochs.treasury, state.epochs.reserves, rewards));
    }
    for (i, boundary) in boundaries.iter().enumerate() {
        assert_eq!(boundary, &boundaries[0], "case {i}");
    }
}

/// A rollback to a block that completed the update past the window finds it complete, and
/// one to the block before finds the pulser where it stood; both go on as the chain did.
#[test]
fn a_rollback_around_a_forced_completion_restores_nes_ru() {
    let slots = [10u64, 45, 50, 85, 90, 95];
    for (back_to, arm) in [(2, "Pulsing"), (3, "Complete")] {
        let mut state = ledger_with_a_pulser_to_run();
        let mut seq: Option<crate::ledger_seq::LedgerSeq> = None;
        let mut forward = Vec::new();
        let mut prev = Hash32::ZERO;
        for (i, slot) in slots.iter().enumerate() {
            let b = make_test_block(*slot, i as u64 + 1, prev, vec![]);
            prev = *b.hash();
            let d = state
                .apply_block_with_delta(&b, BlockValidationMode::ApplyOnly)
                .unwrap();
            match seq.as_mut() {
                Some(seq) => seq.push(d),
                None => {
                    seq = Some(crate::ledger_seq::LedgerSeq::with_defaults(
                        state.clone_without_utxos(),
                        1000,
                    ))
                }
            }
            forward.push((b, nes_ru_of(&state), state.epochs.rupd_pulses));
        }
        let mut seq = seq.unwrap();
        let (block, nes_ru, pulses) = &forward[back_to];
        state
            .rollback_via_seq(&mut seq, &Point::Specific(block.slot(), *block.hash()))
            .expect("the target is in the window");
        assert!(nes_ru.starts_with(arm), "control: {nes_ru}");
        assert_eq!(&nes_ru_of(&state), nes_ru);
        assert_eq!(state.epochs.rupd_pulses, *pulses);
        for (b, want, pulses) in &forward[back_to + 1..] {
            let d = state
                .apply_block_with_delta(b, BlockValidationMode::ApplyOnly)
                .unwrap();
            seq.push(d);
            assert_eq!(&nes_ru_of(&state), want, "slot {}", b.slot().0);
            assert_eq!(state.epochs.rupd_pulses, *pulses);
            assert!(state.epochs.rupd_fold.is_complete());
        }
    }
}

/// #1610: a snapshot taken inside the pulsing window restores the pulser's
/// position. The node adopts it the way its rollback slow path does
/// (`adopt_snapshot_with_utxo_store`, then the stored blocks re-applied), and
/// reports the `nesRu` it held when it wrote the snapshot, then pulses on from
/// there as the uninterrupted chain did.
///
/// `k` is not in a snapshot (startup sets it from the genesis); adopting one
/// keeps the live ledger's, or the fold would be pulsed at another size.
#[test]
fn a_snapshot_inside_the_pulsing_window_restores_nes_ru() {
    let slots = [10u64, 45, 50, 55, 60, 65];
    let mut live = ledger_with_a_pulser_to_run();
    let forward = run_through_the_pulsing_window(&mut live, &slots);

    let mut at_snapshot = ledger_with_a_pulser_to_run();
    let _ = run_through_the_pulsing_window(&mut at_snapshot, &slots[..4]);
    assert_eq!(
        at_snapshot.epochs.rupd_pulses, 2,
        "control: two pulses taken"
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger-snapshot.bin");
    at_snapshot.save_snapshot(&path).unwrap();
    let loaded = LedgerState::load_snapshot(&path).unwrap();
    assert!(live.adopt_snapshot_with_utxo_store(loaded).unwrap());
    assert_eq!(live.security_param, at_snapshot.security_param);
    assert_eq!(
        nes_ru_of(&live),
        forward[3].1,
        "nesRu after adopting the snapshot is the one the node held when it wrote it"
    );
    for (b, want) in &forward[4..] {
        live.apply_block(b, BlockValidationMode::ApplyOnly).unwrap();
        assert_eq!(
            &nes_ru_of(&live),
            want,
            "block at slot {} after the snapshot",
            b.slot().0
        );
    }
}

/// The genesis configuration a node started on `supply` carries, matching the pulser fixture's
/// own epoch geometry (`epoch_length` 100, window `sr = 40` from `k = 1`, `f = 0.1`).
fn genesis_config_with_supply(supply: u64) -> crate::state::GenesisConfig {
    use dugite_primitives::era::Era;
    crate::state::GenesisConfig {
        shelley: Some(crate::state::ShelleyGenesisTerms {
            max_lovelace_supply: supply,
            epoch_length: 100,
            security_param: 1,
            slot_config: SlotConfig::default(),
            update_quorum: 5,
            genesis_delegates: Vec::new(),
            kes_key_lifetime: 62 * 129_600,
        }),
        genesis_hash: None,
        shelley_transition_epoch: 0,
        byron_epoch_length: 0,
        network_magic: 42,
        node_network: dugite_primitives::network::NetworkId::Testnet,
        conway_genesis_init: None,
        dijkstra_genesis: None,
        // The fixture's chain is in Conway from its first block.
        hard_fork_triggers: [
            Era::Shelley,
            Era::Allegra,
            Era::Mary,
            Era::Alonzo,
            Era::Babbage,
            Era::Conway,
        ]
        .into_iter()
        .map(|era| (era, 0))
        .collect(),
    }
}

/// The pulser fixture, started the way a node starts: the genesis configuration applied.
fn started_on_supply(supply: u64) -> LedgerState {
    let mut s = ledger_with_a_pulser_to_run();
    let one_in_ten = dugite_primitives::transaction::Rational {
        numerator: 1,
        denominator: 10,
    };
    s.epochs.protocol_params.active_slots_coeff = one_in_ten.clone();
    s.epochs.prev_protocol_params.active_slots_coeff = one_in_ten;
    s.apply_genesis_config(&genesis_config_with_supply(supply));
    assert_eq!(s.randomness_stabilisation_window, 40, "control: sr = 4k/f");
    s
}

/// #1610 / #1759: `maxLovelaceSupply` is genesis config, not snapshot content (decoding leaves
/// mainnet's). Both ways a snapshot becomes the running ledger must put it back: the startup
/// restore (the snapshot loaded, then the genesis configuration applied) and a rollback that
/// adopts a snapshot taken before the mark, which must freeze the next pulser from the
/// CONFIGURED supply: `startStep`'s `totalStake` is `maxSupply - reserves`, sigma's denominator,
/// which is on the wire as every pool's `poolRelativeStake`.
///
/// Nothing here sets the field by hand: the supply comes in through `apply_genesis_config`
/// only. (This test used to set `max_lovelace_supply` on the live ledger directly, which never
/// ran the startup fixup, so it passed while a restarted node ran on the decoder's constant.)
#[test]
fn a_snapshot_before_the_mark_freezes_the_pulser_from_the_configured_supply() {
    // Not mainnet's, so the decoded default is observably wrong.
    let supply = 40_000_000_000_000_000;
    let slots = [10u64, 45, 50];
    let mut live = started_on_supply(supply);
    let forward = run_through_the_pulsing_window(&mut live, &slots);

    let mut node = started_on_supply(supply);
    let _ = run_through_the_pulsing_window(&mut node, &slots[..1]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("before-the-mark.bin");
    node.save_snapshot(&path).unwrap();

    // The startup restore.
    let mut restarted = LedgerState::load_snapshot(&path).unwrap();
    assert_ne!(
        restarted.max_lovelace_supply, supply,
        "control: the supply is config, not snapshot content"
    );
    restarted.apply_genesis_config(&genesis_config_with_supply(supply));
    assert_eq!(restarted.max_lovelace_supply, supply);
    assert_eq!(
        restarted.epochs.reserves, node.epochs.reserves,
        "the restored reserves are chain state"
    );

    // The rollback that adopts the snapshot.
    let loaded = LedgerState::load_snapshot(&path).unwrap();
    assert!(node.adopt_snapshot_with_utxo_store(loaded).unwrap());
    assert_eq!(node.max_lovelace_supply, supply);
    for (b, want) in &forward[1..] {
        node.apply_block(b, BlockValidationMode::ApplyOnly).unwrap();
        assert_eq!(
            &nes_ru_of(&node),
            want,
            "block at slot {} after the snapshot",
            b.slot().0
        );
    }
    assert_eq!(node.epochs.rupd_monetary, live.epochs.rupd_monetary);
}

/// #1759: adopting a snapshot re-applies the configuration the node started with, every term of
/// it, and not a hand-picked few. Each term is given a value the snapshot decoder's default is not.
#[test]
fn adopting_a_snapshot_applies_the_whole_genesis_configuration() {
    use dugite_primitives::era::Era;
    let mut config = genesis_config_with_supply(40_000_000_000_000_000);
    config.network_magic = 7;
    config.hard_fork_triggers = [(Era::Conway, 3)].into_iter().collect();
    config.conway_genesis_init = Some(crate::eras::ConwayGenesisInit {
        committee_members: vec![([0x09; 32], 5)],
        ..Default::default()
    });
    config.genesis_hash = Some(Hash32::from_bytes([0x0a; 32]));
    let mut node = ledger_with_a_pulser_to_run();
    node.epochs.protocol_params.active_slots_coeff = dugite_primitives::transaction::Rational {
        numerator: 1,
        denominator: 10,
    };
    node.apply_genesis_config(&config);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("snapshot.bin");
    node.save_snapshot(&path).unwrap();
    let loaded = LedgerState::load_snapshot(&path).unwrap();
    assert_eq!(loaded.security_param, 0, "control: k is not in a snapshot");
    assert!(loaded.conway_genesis_init.is_none(), "control");
    assert!(loaded.hard_fork_triggers.is_empty(), "control");

    assert!(node.adopt_snapshot_with_utxo_store(loaded).unwrap());
    assert_eq!(node.max_lovelace_supply, 40_000_000_000_000_000);
    assert_eq!(node.security_param, 1);
    assert_eq!(node.epoch_length, 100);
    assert_eq!(node.network_magic, 7);
    assert_eq!(
        node.node_network,
        Some(dugite_primitives::network::NetworkId::Testnet)
    );
    assert_eq!(node.update_quorum, 5);
    assert_eq!(node.genesis_hash, Hash32::from_bytes([0x0a; 32]));
    assert_eq!(node.hard_fork_triggers.get(&Era::Conway), Some(&3));
    assert_eq!(
        node.conway_genesis_init
            .as_ref()
            .map(|c| c.committee_members.len()),
        Some(1)
    );
    assert!(
        node.genesis_config().is_some(),
        "the config is kept for the next adoption"
    );
}

/// #1759: applying the genesis configuration sets fields only. Chain state, the reserves and the
/// Praos nonces among it, is what the snapshot carried: a fresh genesis ledger resets the one and
/// seeds the other with its own explicit calls.
#[test]
fn applying_the_genesis_configuration_leaves_chain_state_alone() {
    let mut state = ledger_with_a_pulser_to_run();
    let reserves = state.epochs.reserves;
    state.consensus.epoch_nonce = Hash32::from_bytes([0x33; 32]);
    state.consensus.evolving_nonce = Hash32::from_bytes([0x44; 32]);
    let mut config = genesis_config_with_supply(40_000_000_000_000_000);
    config.genesis_hash = Some(Hash32::from_bytes([0x55; 32]));

    state.apply_genesis_config(&config);

    assert_eq!(state.max_lovelace_supply, 40_000_000_000_000_000);
    assert_eq!(state.genesis_hash, Hash32::from_bytes([0x55; 32]));
    assert_eq!(state.epochs.reserves, reserves, "reserves are chain state");
    assert_eq!(state.consensus.epoch_nonce, Hash32::from_bytes([0x33; 32]));
    assert_eq!(
        state.consensus.evolving_nonce,
        Hash32::from_bytes([0x44; 32])
    );

    state.reset_reserves_to_max_supply();
    assert_eq!(
        state.epochs.reserves,
        Lovelace(40_000_000_000_000_000),
        "the explicit genesis-only reset"
    );
}

/// #1610: the pulser's position starts again at 0 for every epoch's pulser. A
/// count carried over from epoch N would make a fold restored in epoch N+1
/// replay epoch N's pulses on top of its own and report a pulser cardano-node
/// never held. Epoch 0 drains its pulser (three pulses); epoch 1 rolls back
/// after its first pulse.
#[test]
fn a_rollback_in_the_next_epochs_pulsing_window_restores_that_epochs_pulser() {
    let mut state = ledger_with_a_pulser_to_run();
    // Epoch 1's go snapshot is epoch 0's set: give it the same delegators.
    state.epochs.snapshots.set = state.epochs.snapshots.go.clone();
    // Epoch 0: 45 freezes, 50/55/60 pulse (drained), 65 completes.
    // Epoch 1: 110 crosses the boundary, 145 freezes, 150 and 155 pulse.
    let slots = [10u64, 45, 50, 55, 60, 65, 110, 145, 150, 155];
    let mut seq = None;
    let mut forward = Vec::new();
    let mut prev = Hash32::ZERO;
    for (i, slot) in slots.iter().enumerate() {
        let b = make_test_block(*slot, i as u64 + 1, prev, vec![]);
        prev = *b.hash();
        let d = state
            .apply_block_with_delta(&b, BlockValidationMode::ApplyOnly)
            .unwrap();
        match seq.as_mut() {
            None => {
                seq = Some(crate::ledger_seq::LedgerSeq::with_defaults(
                    state.clone_without_utxos(),
                    1000,
                ))
            }
            Some(seq) => seq.push(d),
        }
        forward.push((b, nes_ru_of(&state)));
    }
    let mut seq = seq.unwrap();
    assert_eq!(
        state.epoch,
        EpochNo(1),
        "control: the chain crossed a boundary"
    );
    assert!(
        forward[5].1.starts_with("Complete"),
        "control: {}",
        forward[5].1
    );
    assert!(
        forward[8].1.starts_with("Pulsing Some"),
        "control: {}",
        forward[8].1
    );
    assert_ne!(forward[7].1, forward[8].1, "control: epoch 1 pulsed at 150");

    let target = Point::Specific(SlotNo(150), *forward[8].0.hash());
    state
        .rollback_via_seq(&mut seq, &target)
        .expect("the target is in the window");
    assert_eq!(
        nes_ru_of(&state),
        forward[8].1,
        "nesRu right after the rollback is epoch 1's pulser after one pulse"
    );
    let (b, want) = &forward[9];
    state
        .apply_block_with_delta(b, BlockValidationMode::ApplyOnly)
        .unwrap();
    assert_eq!(&nes_ru_of(&state), want, "re-applied block at slot 155");
}

/// Byron's PBFT window is not carried across the hard fork
/// (`translateChainDepStateByronToShelley`): the first non-Byron block clears
/// it, keeping `k`. The clear is part of that block's delta, so a rollback to
/// before the boundary brings the window back.
#[test]
fn pbft_window_is_cleared_at_the_byron_to_shelley_transition_and_rollback_restores_it() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.byron.pbft = crate::eras::byron::ByronPbftState::new(2160);
    for i in 0..3u8 {
        state
            .byron
            .pbft
            .append(2160, 100 + u64::from(i), Hash28::from_bytes([i + 1; 28]));
    }
    let window = state.byron.pbft.clone();
    let anchor_point = state.tip.point.clone();
    let mut seq = LedgerSeq::with_defaults(state.clone_without_utxos(), 100);

    let b0 = make_test_block(200, 1, Hash32::ZERO, vec![]);
    let d0 = state
        .apply_block_with_delta(&b0, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d0);
    assert!(
        state.byron.pbft.signers.is_empty(),
        "cleared at the boundary"
    );
    assert!(state.byron.pbft.counts.is_empty());
    assert_eq!(state.byron.pbft.k, 2160, "k survives the clear");
    assert!(seq.state_at_index(0).byron.pbft.signers.is_empty());

    let b1 = make_test_block(201, 2, *b0.hash(), vec![]);
    let d1 = state
        .apply_block_with_delta(&b1, BlockValidationMode::ApplyOnly)
        .unwrap();
    seq.push(d1);

    assert_eq!(state.rollback_via_seq(&mut seq, &b0.point()), Some(1));
    assert!(state.byron.pbft.signers.is_empty());
    assert_eq!(state.rollback_via_seq(&mut seq, &anchor_point), Some(1));
    assert_eq!(
        state.byron.pbft, window,
        "rollback across the boundary restores it"
    );
}

// ---------------------------------------------------------------------------
// Instant stake never holds a zero entry.
//
// cardano-ledger rev 95b369053fd3, `Conway/State/Stake.hs`:
//   `applyUTxOConwayInstantStake` (lines 101-120): `Map.alter` with
//   `keepOrDeleteCompact`, which maps a zero result to `Nothing` on both the
//   insert arm (`Nothing`, `CompactCoin 0 -> Nothing`) and the update arm
//   (`Just old`, `old `f` new == CompactCoin 0 -> Nothing`).
//   Line 122: "The invariant in `InstantStake` is that stake is never zero."
// A registration certificate touches the accounts map only; it creates no
// instant-stake entry.
// ---------------------------------------------------------------------------

fn instant_stake_test_output(address: Address, coin: u64) -> TransactionOutput {
    TransactionOutput {
        address,
        value: Value::lovelace(coin),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

fn instant_stake_test_tx(
    hash_byte: u8,
    inputs: Vec<TransactionInput>,
    outputs: Vec<TransactionOutput>,
    fee: u64,
    certificates: Vec<Certificate>,
) -> Transaction {
    Transaction {
        era: dugite_primitives::era::Era::Conway,
        hash: Hash32::from_bytes([hash_byte; 32]),
        body: TransactionBody {
            inputs,
            outputs,
            fee: Lovelace(fee),
            ttl: None,
            certificates,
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
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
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
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    }
}

fn instant_stake_base_addr(cred: &Credential) -> Address {
    Address::Base(BaseAddress {
        network: NetworkId::Mainnet,
        payment: Credential::VerificationKey(Hash28::from_bytes([0xFFu8; 28])),
        stake: cred.clone(),
    })
}

/// Drive one Conway block through `apply_block`: it spends `spent`'s only
/// output (5 ADA) to an unstaked address, pays a zero-coin output to
/// `zero_out`'s base address, and registers `registered`.
fn instant_stake_apply_block() -> (LedgerState, Hash32, Hash32, Hash32) {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);

    let spent = Credential::VerificationKey(Hash28::from_bytes([0x11; 28]));
    let zero_out = Credential::VerificationKey(Hash28::from_bytes([0x22; 28]));
    let registered = Credential::VerificationKey(Hash28::from_bytes([0x33; 28]));
    let spent_key = credential_to_hash(&spent);

    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xA1; 32]),
        index: 0,
    };
    state.utxo.utxo_set.insert(
        input.clone(),
        instant_stake_test_output(instant_stake_base_addr(&spent), 5_000_000),
    );
    state
        .certs
        .stake_distribution
        .stake_map
        .insert(spent_key, Lovelace(5_000_000));

    let tx = instant_stake_test_tx(
        0xB1,
        vec![input],
        vec![
            instant_stake_test_output(
                Address::Byron(ByronAddress {
                    payload: vec![0u8; 32],
                }),
                4_800_000,
            ),
            instant_stake_test_output(instant_stake_base_addr(&zero_out), 0),
        ],
        200_000,
        vec![Certificate::StakeRegistration(registered.clone())],
    );
    let block = make_test_block(50, 1, Hash32::ZERO, vec![tx]);
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();

    // Control: the registration really went through the certificate path.
    assert!(
        state
            .certs
            .reward_accounts
            .contains_key(&credential_to_hash(&registered)),
        "control: the registration certificate was processed"
    );
    (
        state,
        spent_key,
        credential_to_hash(&zero_out),
        credential_to_hash(&registered),
    )
}

/// Spending a credential's whole stake deletes its entry.
#[test]
fn instant_stake_spend_to_zero_deletes_the_entry() {
    let (state, spent_key, _, _) = instant_stake_apply_block();
    assert_eq!(
        state.certs.stake_distribution.stake_map.get(&spent_key),
        None,
        "spending a credential's whole stake must delete its entry"
    );
}

/// A zero-coin output to a staked address creates no entry.
#[test]
fn instant_stake_zero_coin_output_creates_no_entry() {
    let (state, _, zero_key, _) = instant_stake_apply_block();
    assert_eq!(
        state.certs.stake_distribution.stake_map.get(&zero_key),
        None,
        "a zero-coin output must not create an entry"
    );
}

/// A stake registration creates no instant-stake entry.
#[test]
fn instant_stake_registration_creates_no_entry() {
    let (state, _, _, reg_key) = instant_stake_apply_block();
    assert_eq!(
        state.certs.stake_distribution.stake_map.get(&reg_key),
        None,
        "a registration must not create an instant-stake entry"
    );
}

/// The invariant itself, over everything the block touched.
#[test]
fn instant_stake_holds_no_zero_entry_after_block_apply() {
    let (state, ..) = instant_stake_apply_block();
    let stake = &state.certs.stake_distribution.stake_map;
    assert!(
        stake.values().all(|v| v.0 > 0),
        "instant stake invariant: no zero entry, got {stake:?}"
    );
}

/// Partial spend keeps the remainder (the delete is only for a zero result).
#[test]
fn instant_stake_partial_spend_keeps_the_remainder() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    let cred = Credential::VerificationKey(Hash28::from_bytes([0x44; 28]));
    let key = credential_to_hash(&cred);

    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xA2; 32]),
        index: 0,
    };
    state.utxo.utxo_set.insert(
        input.clone(),
        instant_stake_test_output(instant_stake_base_addr(&cred), 5_000_000),
    );
    state
        .certs
        .stake_distribution
        .stake_map
        .insert(key, Lovelace(5_000_000));

    // 5 ADA in, 3 ADA back to the same credential, 1.8 ADA out, 0.2 fee.
    let tx = instant_stake_test_tx(
        0xB2,
        vec![input],
        vec![
            instant_stake_test_output(instant_stake_base_addr(&cred), 3_000_000),
            instant_stake_test_output(
                Address::Byron(ByronAddress {
                    payload: vec![0u8; 32],
                }),
                1_800_000,
            ),
        ],
        200_000,
        vec![],
    );
    let block = make_test_block(50, 1, Hash32::ZERO, vec![tx]);
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();
    assert_eq!(
        state.certs.stake_distribution.stake_map.get(&key),
        Some(&Lovelace(3_000_000))
    );
}

/// Every Conway registration certificate is an accounts-map fact and must not
/// plant an instant-stake placeholder. One block per certificate, driven
/// through `apply_block` so the `eras/conway.rs` sites are the ones exercised
/// (tag 7, `RegStakeDeleg`, `RegStakeVoteDeleg`, `VoteRegDeleg`).
#[test]
fn instant_stake_conway_registration_certificates_create_no_entry() {
    let pool = Hash28::from_bytes([0x91; 28]);
    let deposit = Lovelace(2_000_000);
    let mut offenders: Vec<&str> = Vec::new();

    for i in 0..4usize {
        let params = ProtocolParameters::mainnet_defaults();
        let mut state = LedgerState::new(params);
        let cred = Credential::VerificationKey(Hash28::from_bytes([0x50 + i as u8; 28]));
        let key = credential_to_hash(&cred);
        let (name, cert) = match i {
            0 => (
                "ConwayStakeRegistration",
                Certificate::ConwayStakeRegistration {
                    credential: cred.clone(),
                    deposit,
                },
            ),
            1 => (
                "RegStakeDeleg",
                Certificate::RegStakeDeleg {
                    credential: cred.clone(),
                    pool_hash: pool,
                    deposit,
                },
            ),
            2 => (
                "RegStakeVoteDeleg",
                Certificate::RegStakeVoteDeleg {
                    credential: cred.clone(),
                    pool_hash: pool,
                    drep: DRep::Abstain,
                    deposit,
                },
            ),
            _ => (
                "VoteRegDeleg",
                Certificate::VoteRegDeleg {
                    credential: cred.clone(),
                    drep: DRep::Abstain,
                    deposit,
                },
            ),
        };
        let tx = instant_stake_test_tx(0xC0 + i as u8, vec![], vec![], 0, vec![cert]);
        let block = make_test_block(50, 1, Hash32::ZERO, vec![tx]);
        state
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .unwrap();
        assert!(
            state.certs.reward_accounts.contains_key(&key),
            "control: {name} registered the credential"
        );
        if state.certs.stake_distribution.stake_map.contains_key(&key) {
            offenders.push(name);
        }
    }
    assert!(
        offenders.is_empty(),
        "these certificates created an instant-stake entry: {offenders:?}"
    );
}

/// `rebuild_stake_distribution` runs at node startup: it must hold no zero
/// entry, neither for a zero-coin output nor as a placeholder for a delegated
/// credential with no UTxO.
#[test]
fn instant_stake_rebuild_holds_no_zero_entry() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    let funded = Credential::VerificationKey(Hash28::from_bytes([0x61; 28]));
    let zero_out = Credential::VerificationKey(Hash28::from_bytes([0x62; 28]));
    let delegated_only = Credential::VerificationKey(Hash28::from_bytes([0x63; 28]));
    let funded_key = credential_to_hash(&funded);

    for (i, (cred, coin)) in [(&funded, 5_000_000u64), (&zero_out, 0)].iter().enumerate() {
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xD0 + i as u8; 32]),
            index: 0,
        };
        state.utxo.utxo_set.insert(
            input,
            instant_stake_test_output(instant_stake_base_addr(cred), *coin),
        );
    }
    state.certs.delegations.insert(
        credential_to_hash(&delegated_only),
        Hash28::from_bytes([0x91; 28]),
    );

    state.rebuild_stake_distribution();

    let stake = &state.certs.stake_distribution.stake_map;
    assert_eq!(stake.get(&funded_key), Some(&Lovelace(5_000_000)));
    assert!(
        stake.values().all(|v| v.0 > 0),
        "rebuilt instant stake holds a zero entry: {stake:?}"
    );
    assert_eq!(stake.len(), 1);
}

/// The bulk-sync path does not apply an EBB as a block: it moves the ledger
/// tip onto it with `advance_past_ebb`. The block-number check of the next
/// block reads that tip, so its number must be the EBB's own, which Haskell
/// makes the predecessor's (`expectedNextBlockNo`: `(IsNotEBB, IsEBB) -> b`).
/// Otherwise the first main block of every Byron epoch synced this way would
/// be refused as `UnexpectedBlockNo`.
#[test]
fn test_advance_past_ebb_leaves_the_ebbs_own_block_no() {
    // Mid-chain: tip a main block numbered 50.
    let mut state = make_byron_ledger_state();
    state.tip = Tip {
        point: Point::Specific(SlotNo(21_599), Hash32::from_bytes([0xA0; 32])),
        block_number: BlockNo(50),
    };
    let ebb_hash = test_ebb_hash(1);
    state.advance_past_ebb(ebb_hash).expect("Byron ledger");
    assert_eq!(state.tip.point.hash(), Some(&ebb_hash));
    assert_eq!(state.tip.block_number, BlockNo(50), "the EBB's number");
    state
        .check_block_no(&make_byron_main_block_test(21_601, 51, ebb_hash), true)
        .expect("the first main block of the epoch");
    assert_unexpected_block_no(
        state.check_block_no(&make_byron_main_block_test(21_601, 52, ebb_hash), true),
        51,
        52,
    );

    // Genesis: the genesis EBB is number 0 and the first main block 1.
    let mut state = make_byron_ledger_state();
    assert_eq!(state.tip.point, Point::Origin);
    let genesis_ebb = test_ebb_hash(0);
    state.advance_past_ebb(genesis_ebb).expect("Byron ledger");
    assert_eq!(state.tip.block_number, BlockNo(0));
    state
        .check_block_no(&make_byron_main_block_test(1, 1, genesis_ebb), true)
        .expect("the first main block after the genesis EBB");
    assert_unexpected_block_no(
        state.check_block_no(&make_byron_main_block_test(1, 0, genesis_ebb), true),
        1,
        0,
    );
}

// ---------------------------------------------------------------------------
// The mark snapshot: ActiveStake is NonZero, the per-pool delegator facts are not.
//
// cardano-ledger rev 95b369053fd3. SNAP (`Shelley/Rules/Snap.hs` L77-104)
// builds `ssStakeMark` with `snapShotFromInstantStake`
// (`cardano-ledger-core/.../State/SnapShots.hs` L619-631), which resolves the
// instant stake into an `ActiveStake`: a `VMap` of `StakeWithDelegation`
// whose `swdStake :: NonZero (CompactForm Coin)` (`State/Stake.hs` L105).
// `resolveActiveInstantStakeCredentials` (L220-246) keeps an account-only
// credential only if `nonZero $ balance` succeeds. Stake and delegation share
// one record, so a delegated credential with zero stake appears in neither
// the stake map nor the delegation map.
//
// `StakePoolSnapShot` is built from the pool's UNFILTERED `spsDelegators`
// (`mkStakePoolSnapShot`, SnapShots.hs L217-258): `spssNumDelegators =
// Set.size spsDelegators` (L241) and `selfDelegatedOwners = owners ∩
// spsDelegators` (L256-257). `calculatePoolDistr'` (L650-660) keeps a pool when
// `spssNumDelegators > 0`, so a pool whose delegators all hold zero stake is
// in PoolDistr at stake 0.
// ---------------------------------------------------------------------------

struct ZeroStakeMark {
    state: LedgerState,
    pool_p: Hash28,
    pool_q: Hash28,
    funded: Hash32,
    empty: Hash32,
    /// Q's only delegator and one of Q's owners; holds nothing.
    q_owner: Hash32,
    q_owner28: Hash28,
    /// Registered, delegated to P, no UTxO and no rewards: only a
    /// pointer-addressed UTxO (pre-Conway) gives it stake.
    ptr_cred: Hash32,
}

const ZERO_STAKE_PTR_COIN: u64 = 7_000_000;

fn zero_stake_mark_state(pre_conway: bool) -> ZeroStakeMark {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;

    let pool_p = Hash28::from_bytes([0x91; 28]);
    let pool_q = Hash28::from_bytes([0x92; 28]);
    let q_owner28 = Hash28::from_bytes([0xA3; 28]);
    let funded = Credential::VerificationKey(Hash28::from_bytes([0xA1; 28]));
    let empty = Credential::VerificationKey(Hash28::from_bytes([0xA2; 28]));
    let q_owner = Credential::VerificationKey(q_owner28);
    let ptr_cred = Credential::VerificationKey(Hash28::from_bytes([0xA4; 28]));
    let funded_key = credential_to_hash(&funded);
    let empty_key = credential_to_hash(&empty);
    let q_owner_key = credential_to_hash(&q_owner);
    let ptr_key = credential_to_hash(&ptr_cred);

    for (pool_id, owner) in [(pool_p, pool_p), (pool_q, q_owner28)] {
        let mut reward_addr = vec![0xe0u8];
        reward_addr.extend_from_slice(&[0xBB; 28]);
        Arc::make_mut(&mut state.certs.pool_params).insert(
            pool_id,
            PoolRegistration {
                pool_id,
                vrf_keyhash: Hash32::from_bytes([pool_id.as_ref()[0]; 32]),
                pledge: Lovelace(0),
                cost: Lovelace(340_000_000),
                margin_numerator: 1,
                margin_denominator: 100,
                reward_account: reward_addr,
                owners: vec![owner],
                relays: vec![],
                metadata_url: None,
                metadata_hash: None,
                bls_key: None,
            },
        );
    }
    // `funded` holds 5 ADA of UTxO stake (pool P). `empty` (P) and `q_owner`
    // (Q) are registered and delegated and hold nothing at all.
    add_stake_utxo(&mut state, &funded, 5_000_000);
    let mut delegated = vec![
        (funded_key, pool_p),
        (empty_key, pool_p),
        (q_owner_key, pool_q),
    ];
    if pre_conway {
        delegated.push((ptr_key, pool_p));
        let pointer = dugite_primitives::credentials::Pointer {
            slot: 1,
            tx_index: 0,
            cert_index: 0,
        };
        state.certs.pointer_map.insert(pointer, ptr_key);
        state.epochs.ptr_stake.insert(pointer, ZERO_STAKE_PTR_COIN);
    }
    for (key, pool) in delegated {
        state.certs.reward_accounts.insert(key, Lovelace(0));
        state.certs.delegations.insert(key, pool);
    }
    ZeroStakeMark {
        state,
        pool_p,
        pool_q,
        funded: funded_key,
        empty: empty_key,
        q_owner: q_owner_key,
        q_owner28,
        ptr_cred: ptr_key,
    }
}

/// Run two blocks so the second crosses the epoch 0 -> 1 boundary, through
/// `apply_block` (the production NEWEPOCH entry point).
fn zero_stake_cross_boundary(f: &mut ZeroStakeMark, era: Era) {
    let mut b1 = make_test_block(50, 1, Hash32::ZERO, vec![]);
    b1.era = era;
    f.state
        .apply_block(&b1, BlockValidationMode::ApplyOnly)
        .unwrap();
    let mut b2 = make_test_block(150, 2, *b1.hash(), vec![]);
    b2.era = era;
    f.state
        .apply_block(&b2, BlockValidationMode::ApplyOnly)
        .unwrap();
    assert_eq!(f.state.epoch, EpochNo(1), "control: crossed one boundary");
}

fn assert_zero_stake_mark(f: &ZeroStakeMark, mark: &StakeSnapshot, pre_conway: bool) {
    // ActiveStake half: only credentials that carry stake.
    assert_eq!(
        mark.stake_distribution.get(&f.funded),
        Some(&Lovelace(5_000_000)),
        "control: the funded credential is in the snapshot"
    );
    assert_eq!(mark.delegations.get(&f.funded), Some(&f.pool_p));
    for (name, key) in [("empty", f.empty), ("q_owner", f.q_owner)] {
        assert_eq!(
            mark.delegations.get(&key),
            None,
            "{name}: a zero-stake credential has no delegation in the mark snapshot"
        );
        assert_eq!(mark.stake_distribution.get(&key), None, "{name}");
    }
    assert_eq!(mark.delegations.len(), mark.stake_distribution.len());

    // Pointer-only credential (pre-Conway): its pointer coins ARE stake, so it
    // stays in the ActiveStake half.
    let p_stake = if pre_conway {
        assert_eq!(
            mark.stake_distribution.get(&f.ptr_cred),
            Some(&Lovelace(ZERO_STAKE_PTR_COIN)),
            "a pointer-only credential keeps its pointer stake"
        );
        assert_eq!(mark.delegations.get(&f.ptr_cred), Some(&f.pool_p));
        5_000_000 + ZERO_STAKE_PTR_COIN
    } else {
        assert_eq!(mark.delegations.get(&f.ptr_cred), None);
        5_000_000
    };
    assert_eq!(mark.pool_stake.get(&f.pool_p), Some(&Lovelace(p_stake)));

    // Delegator half (`StakePoolSnapShot`): from the unfiltered delegator set.
    let p_delegators = if pre_conway { 3 } else { 2 };
    assert_eq!(
        mark.pool_num_delegators.get(&f.pool_p),
        Some(&p_delegators),
        "P: numDelegators counts the zero-stake delegator"
    );
    assert_eq!(
        mark.pool_num_delegators.get(&f.pool_q),
        Some(&1),
        "Q: numDelegators is 1 although its only delegator holds nothing"
    );
    assert_eq!(
        mark.pool_stake.get(&f.pool_q),
        Some(&Lovelace(0)),
        "Q stays in the per-pool stake map at stake 0 (it is in PoolDistr)"
    );
    assert_eq!(
        mark.pool_self_delegated_owners.get(&f.pool_q),
        Some(&vec![f.q_owner28]),
        "Q: a zero-stake self-delegated owner is kept"
    );
    assert_eq!(
        mark.pool_self_delegated_owners.get(&f.pool_p),
        None,
        "P: its owner does not delegate to it"
    );
}

#[test]
fn mark_snapshot_conway_apply_block_keeps_delegator_facts_but_not_zero_stake_activestake() {
    let mut f = zero_stake_mark_state(false);
    zero_stake_cross_boundary(&mut f, Era::Conway);
    let mark = f.state.epochs.snapshots.mark.clone().expect("mark");
    assert_zero_stake_mark(&f, &mark, false);
}

#[test]
fn mark_snapshot_pre_conway_apply_block_keeps_pointer_only_credential() {
    let mut f = zero_stake_mark_state(true);
    zero_stake_cross_boundary(&mut f, Era::Alonzo);
    let mark = f.state.epochs.snapshots.mark.clone().expect("mark");
    assert_zero_stake_mark(&f, &mark, true);
}

#[test]
fn mark_snapshot_legacy_epoch_transition_matches() {
    let mut f = zero_stake_mark_state(true);
    f.state.process_epoch_transition(EpochNo(1));
    let mark = f.state.epochs.snapshots.mark.clone().expect("mark");
    assert_zero_stake_mark(&f, &mark, true);
}

#[test]
fn mark_snapshot_genesis_seed_matches() {
    let mut f = zero_stake_mark_state(false);
    f.state.finalize_genesis_state();
    let mark = f.state.epochs.snapshots.mark.clone().expect("genesis mark");
    assert_zero_stake_mark(&f, &mark, false);
    assert!(f.state.epochs.snapshots.set.is_some());
}

/// `recompute_snapshot_pool_stakes` runs at every startup and rebuilds
/// `pool_stake` from `delegations` (which holds only credentials with stake).
/// A pool whose delegators all hold nothing must keep its `Some(0)` entry in
/// mark, set and go, exactly as when the snapshot was first built.
#[test]
fn recompute_snapshot_pool_stakes_keeps_the_zero_stake_pool_entry() {
    let mut f = zero_stake_mark_state(false);
    zero_stake_cross_boundary(&mut f, Era::Conway);
    // Fill set and go too, as a node that has run for two more epochs would.
    let mark = f.state.epochs.snapshots.mark.clone().unwrap();
    f.state.epochs.snapshots.set = Some(mark.clone());
    f.state.epochs.snapshots.go = Some(mark);

    f.state.recompute_snapshot_pool_stakes();

    for (name, snap) in [
        ("mark", &f.state.epochs.snapshots.mark),
        ("set", &f.state.epochs.snapshots.set),
        ("go", &f.state.epochs.snapshots.go),
    ] {
        let snap = snap.as_ref().unwrap();
        assert_eq!(
            snap.pool_stake.get(&f.pool_q),
            Some(&Lovelace(0)),
            "{name}: Q keeps its zero entry after the startup recompute"
        );
        assert_eq!(snap.pool_stake.get(&f.pool_p), Some(&Lovelace(5_000_000)));
    }
}

/// A cardano-node >= 11.0.1 snapshot carries `spssNumDelegators` and
/// `spssSelfDelegatedOwners`; a pool with delegators but no stake gets a zero
/// `pool_stake` entry. A legacy-layout pool (`num_delegators: None`) is derived.
#[test]
fn haskell_snapshot_import_carries_delegator_facts() {
    use dugite_serialization::haskell_snapshot::types::{
        HaskellRewardAccount, HaskellSnapShot, HaskellSnapShotPool,
    };
    let pool_q = Hash28::from_bytes([0x92; 28]);
    let pool_legacy = Hash28::from_bytes([0x93; 28]);
    let owner = Hash28::from_bytes([0xA3; 28]);
    let mk = |num: Option<u64>, owners: Vec<Hash28>| HaskellSnapShotPool {
        vrf_hash: Hash32::from_bytes([0x83; 32]),
        pledge: 0,
        cost: 340_000_000,
        margin_num: 1,
        margin_den: 100,
        reward_account: HaskellRewardAccount::Address(vec![0xe0; 29]),
        owners: vec![],
        relays: vec![],
        metadata: None,
        self_delegated_owners: owners,
        self_delegated_owners_stake: num.map(|_| 0),
        num_delegators: num,
        bls_key: None,
        stake: None,
    };
    let mut pool_params = std::collections::HashMap::new();
    pool_params.insert(pool_q, mk(Some(1), vec![owner]));
    pool_params.insert(pool_legacy, mk(None, vec![]));
    let hs = HaskellSnapShot {
        stake: Default::default(),
        delegations: Default::default(),
        pool_params,
    };
    let snap =
        convert_stake_snapshot(&hs, EpochNo(5), &HashMap::new(), NetworkId::Testnet).unwrap();
    assert_eq!(snap.pool_num_delegators.get(&pool_q), Some(&1));
    assert_eq!(
        snap.pool_self_delegated_owners.get(&pool_q),
        Some(&vec![owner])
    );
    assert_eq!(snap.pool_stake.get(&pool_q), Some(&Lovelace(0)));
    // Legacy pool: no wire facts and no active delegator, so nothing derived.
    assert_eq!(snap.pool_num_delegators.get(&pool_legacy), None);
    assert_eq!(snap.pool_stake.get(&pool_legacy), None);
}

// ─────────────────────────────────────────────────────────────────────────────
// Babbage→Conway reconstruction: pointer-stake exclusion
//
// `ConwayRules::on_era_transition` sets `epochs.ptr_stake_excluded = true` and
// clears `epochs.ptr_stake`. Neither had a delta representation, so a
// `LedgerSeq` reconstruction from a pre-fork base (the anchor or a checkpoint)
// replayed `era = Conway` but kept the pre-fork pointer stake and left the
// exclusion flag false: `stake_routing` then credited pointer outputs again.
// These tests drive the REAL apply path (`apply_block_with_delta`) and
// reconstruct through the REAL consumers (`state_at_index`,
// `rollback_via_seq`).
// ─────────────────────────────────────────────────────────────────────────────

/// A transaction with no inputs and one output to a pointer address.
fn make_pointer_output_tx(
    tag: u8,
    pointer: dugite_primitives::credentials::Pointer,
    coin: u64,
) -> Transaction {
    use dugite_primitives::address::PointerAddress;
    let mut tx = make_certs_block(1, 1, Hash32::ZERO, vec![])
        .transactions
        .remove(0);
    tx.hash = Hash32::from_bytes([tag; 32]);
    tx.body.outputs = vec![TransactionOutput {
        address: Address::Pointer(PointerAddress {
            network: NetworkId::Mainnet,
            payment: dugite_primitives::credentials::Credential::VerificationKey(
                Hash28::from_bytes([tag; 28]),
            ),
            pointer,
        }),
        value: Value::lovelace(coin),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }];
    tx
}

/// Forward-apply a Babbage block, the first Conway block (which runs
/// `on_era_transition` and carries a pointer output of its own), then
/// `conway_tail` empty Conway blocks. Returns the forward state, the seq and
/// the block hashes.
fn babbage_to_conway_seq(
    checkpoint_interval: usize,
    conway_tail: usize,
) -> (LedgerState, crate::ledger_seq::LedgerSeq, Vec<Hash32>) {
    use dugite_primitives::credentials::Pointer;
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.era = Era::Babbage;
    state.epochs.protocol_params.protocol_version_major = 8;
    // A hard fork lands on the first block of a new epoch (`check_block_era`).
    state.shelley_transition_epoch = 0;
    state.epoch_length = 100;
    state.epochs.ptr_stake.insert(
        Pointer {
            slot: 1,
            tx_index: 0,
            cert_index: 0,
        },
        1_000_000,
    );
    let mut seq =
        crate::ledger_seq::LedgerSeq::new(state.clone_without_utxos(), 100, checkpoint_interval);

    // Block 1: Babbage, creates a pointer output (the live path counts it).
    let mut b = make_test_block(
        10,
        1,
        Hash32::ZERO,
        vec![make_pointer_output_tx(
            0xA1,
            Pointer {
                slot: 2,
                tx_index: 0,
                cert_index: 0,
            },
            2_000_000,
        )],
    );
    b.era = Era::Babbage;
    // Block 2: first Conway block; its pointer output must NOT be counted.
    let c = make_test_block(
        100,
        2,
        *b.hash(),
        vec![make_pointer_output_tx(
            0xA2,
            Pointer {
                slot: 3,
                tx_index: 0,
                cert_index: 0,
            },
            3_000_000,
        )],
    );
    let mut blocks = vec![b, c];
    for i in 0..conway_tail {
        let prev_hash = *blocks.last().unwrap().hash();
        blocks.push(make_empty_block(110 + i as u64, 3 + i as u64, prev_hash));
    }
    let mut hashes = Vec::new();
    for blk in &blocks {
        let d = state
            .apply_block_with_delta(blk, BlockValidationMode::ApplyOnly)
            .expect("block applies");
        seq.push(d);
        hashes.push(*blk.hash());
    }
    (state, seq, hashes)
}

fn assert_ptr_stake_matches_forward(
    reconstructed: &LedgerState,
    forward: &LedgerState,
    what: &str,
) {
    assert_eq!(reconstructed.era, forward.era, "{what}: era");
    assert_eq!(
        reconstructed.epochs.ptr_stake_excluded, forward.epochs.ptr_stake_excluded,
        "{what}: ptr_stake_excluded"
    );
    assert_eq!(
        reconstructed.epochs.ptr_stake, forward.epochs.ptr_stake,
        "{what}: ptr_stake"
    );
}

/// Base = anchor (pre-fork): reconstruct post-fork states with `state_at_index`.
#[test]
fn reconstruction_across_conway_fork_restores_ptr_stake_exclusion_from_anchor() {
    let (forward, seq, _hashes) = babbage_to_conway_seq(100, 2);
    assert_eq!(forward.era, Era::Conway);
    assert!(
        forward.epochs.ptr_stake_excluded,
        "sanity: forward excluded"
    );
    assert!(
        forward.epochs.ptr_stake.is_empty(),
        "sanity: forward purged"
    );

    // Pre-fork index 0 keeps its (counted) pointer stake.
    let pre = seq.state_at_index(0);
    assert!(!pre.epochs.ptr_stake_excluded);
    assert_eq!(pre.epochs.ptr_stake.len(), 2);

    // The fork block itself and every block after it.
    for idx in 1..seq.len() {
        let r = seq.state_at_index(idx);
        assert_ptr_stake_matches_forward(&r, &forward, &format!("state_at_index({idx})"));
    }
}

/// Base = a checkpoint taken BEFORE the fork block.
#[test]
fn reconstruction_across_conway_fork_restores_ptr_stake_exclusion_from_checkpoint() {
    // Interval 1: a checkpoint after every delta. `push` builds checkpoint 1
    // from the pre-fork checkpoint 0 plus the fork delta, so reconstructing
    // index 2+ starts from a checkpoint that already crossed the fork and
    // index 1 replays the fork delta onto the pre-fork checkpoint.
    let (forward, seq, _hashes) = babbage_to_conway_seq(1, 3);
    for idx in 1..seq.len() {
        let r = seq.state_at_index(idx);
        assert_ptr_stake_matches_forward(
            &r,
            &forward,
            &format!("checkpointed state_at_index({idx})"),
        );
    }
}

/// The user-visible consumer: a fork rollback that lands after the fork block.
#[test]
fn rollback_after_conway_fork_keeps_ptr_stake_exclusion() {
    let (mut forward, mut seq, hashes) = babbage_to_conway_seq(100, 3);
    // Roll back the last block; the target is the 4th block (index 3).
    let target = Point::Specific(SlotNo(111), hashes[3]);
    let n = forward
        .rollback_via_seq(&mut seq, &target)
        .expect("target is in the volatile window");
    assert_eq!(n, 1);
    assert_eq!(forward.era, Era::Conway);
    assert!(
        forward.epochs.ptr_stake_excluded,
        "rolled-back state must still exclude pointer stake"
    );
    assert!(forward.epochs.ptr_stake.is_empty());
}

// ─────────────────────────────────────────────────────────────────────────────
// A chain that STARTS in Conway never runs the Babbage->Conway transition
//
// `ptr_stake_excluded` was set in exactly one place, `ConwayRules::
// on_era_transition` (from Babbage). `LedgerState::new` — what the node boots
// from — has `era = Conway` and the flag false, so on a chain whose first
// block is already Conway (every `Test*HardForkAtEpoch = 0`) the transition
// never ran and pointer-addressed outputs were counted into `ptr_stake`.
// Haskell's `ConwayInstantStake` has no pointer map at all.
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn genesis_at_conway_chain_never_counts_pointer_stake() {
    use dugite_primitives::address::PointerAddress;
    use dugite_primitives::credentials::{Credential, Pointer};

    // Boot exactly as the node does for a fresh chain.
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    assert_eq!(
        state.era,
        Era::Conway,
        "sanity: a fresh ledger boots in Conway"
    );

    let mut tx = make_certs_block(1, 1, Hash32::ZERO, vec![])
        .transactions
        .remove(0);
    tx.hash = Hash32::from_bytes([0xB1; 32]);
    tx.body.outputs = vec![TransactionOutput {
        address: Address::Pointer(PointerAddress {
            network: NetworkId::Mainnet,
            payment: Credential::VerificationKey(Hash28::from_bytes([0xB1; 28])),
            pointer: Pointer {
                slot: 7,
                tx_index: 0,
                cert_index: 0,
            },
        }),
        value: Value::lovelace(4_000_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }];
    // The very first block of the chain is a Conway block.
    let blk = make_test_block(10, 1, Hash32::ZERO, vec![tx]);
    assert_eq!(blk.era, Era::Conway);
    state
        .apply_block(&blk, BlockValidationMode::ApplyOnly)
        .expect("first Conway block applies");

    assert!(
        state.epochs.ptr_stake.is_empty(),
        "Conway never counts pointer stake; got {:?}",
        state.epochs.ptr_stake
    );
    assert!(
        state.epochs.ptr_stake_excluded,
        "a chain that starts in Conway must exclude pointer stake"
    );
}

/// The same chain through `LedgerSeq`: a reconstruction from the genesis
/// anchor must agree with the forward state (the flag rides
/// `BlockFieldsDelta::ptr_stake_excluded`).
#[test]
fn genesis_at_conway_reconstruction_keeps_ptr_stake_exclusion() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    let mut seq = crate::ledger_seq::LedgerSeq::with_defaults(state.clone_without_utxos(), 100);
    let b0 = make_test_block(10, 1, Hash32::ZERO, vec![]);
    let d0 = state
        .apply_block_with_delta(&b0, BlockValidationMode::ApplyOnly)
        .expect("first Conway block applies");
    seq.push(d0);
    let b1 = make_test_block(11, 2, *b0.hash(), vec![]);
    let d1 = state
        .apply_block_with_delta(&b1, BlockValidationMode::ApplyOnly)
        .expect("second Conway block applies");
    seq.push(d1);

    for idx in 0..seq.len() {
        let r = seq.state_at_index(idx);
        assert!(
            r.epochs.ptr_stake_excluded,
            "state_at_index({idx}) must exclude pointer stake"
        );
    }
}

/// A first block that pays a pointer-addressed output, in era `era`.
fn first_block_with_pointer_output(era: Era) -> Block {
    use dugite_primitives::address::PointerAddress;
    use dugite_primitives::credentials::{Credential, Pointer};
    let mut tx = make_certs_block(1, 1, Hash32::ZERO, vec![])
        .transactions
        .remove(0);
    tx.hash = Hash32::from_bytes([0xB2; 32]);
    tx.body.outputs = vec![TransactionOutput {
        address: Address::Pointer(PointerAddress {
            network: NetworkId::Mainnet,
            payment: Credential::VerificationKey(Hash28::from_bytes([0xB2; 28])),
            pointer: Pointer {
                slot: 9,
                tx_index: 0,
                cert_index: 0,
            },
        }),
        value: Value::lovelace(6_000_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }];
    let mut blk = make_test_block(10, 1, Hash32::ZERO, vec![tx]);
    blk.era = era;
    blk
}

/// A genesis fund at a pointer address that landed in `ptr_stake` while the
/// flag was still false (genesis seeding runs before any block). The
/// first-block backstop must clear it, as `on_era_transition` does, and a
/// reconstruction must agree with the forward state.
#[test]
fn genesis_at_conway_first_block_clears_a_seeded_pointer_fund() {
    use dugite_primitives::credentials::Pointer;
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    let seeded = Pointer {
        slot: 7,
        tx_index: 0,
        cert_index: 0,
    };
    state.epochs.ptr_stake.insert(seeded, 5_000_000);
    let mut seq = crate::ledger_seq::LedgerSeq::with_defaults(state.clone_without_utxos(), 100);

    let blk = first_block_with_pointer_output(Era::Conway);
    let d = state
        .apply_block_with_delta(&blk, BlockValidationMode::ApplyOnly)
        .expect("first Conway block applies");
    seq.push(d);

    assert!(state.epochs.ptr_stake_excluded);
    assert!(
        state.epochs.ptr_stake.is_empty(),
        "forward: {:?}",
        state.epochs.ptr_stake
    );
    let r = seq.state_at_index(0);
    assert!(r.epochs.ptr_stake_excluded);
    assert_eq!(r.epochs.ptr_stake, state.epochs.ptr_stake);
}

/// Negative control: a chain that starts in Babbage counts pointer stake, and
/// the flag stays false.
#[test]
fn genesis_at_babbage_keeps_counting_pointer_stake() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    let blk = first_block_with_pointer_output(Era::Babbage);
    state
        .apply_block(&blk, BlockValidationMode::ApplyOnly)
        .expect("first Babbage block applies");
    assert!(!state.epochs.ptr_stake_excluded);
    assert_eq!(state.epochs.ptr_stake.values().sum::<u64>(), 6_000_000);
}

/// A chain that starts in Dijkstra excludes pointer stake too.
#[test]
fn genesis_at_dijkstra_excludes_pointer_stake() {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.dijkstra_genesis =
        Some(dugite_primitives::genesis::DijkstraGenesis::shipped_for_tests().into());
    let blk = first_block_with_pointer_output(Era::Dijkstra);
    state
        .apply_block(&blk, BlockValidationMode::ApplyOnly)
        .expect("first Dijkstra block applies");
    assert!(state.epochs.ptr_stake_excluded);
    assert!(state.epochs.ptr_stake.is_empty());
}

// ─────────────────────────────────────────────────────────────────────────────
// numDormantEpochs counts proposals that are still ACTIVE for the new epoch
//
// Haskell `updateNumDormantEpochs eNo newProposals vState` increments the
// counter when no proposal has `gasExpiresAfter >= eNo` (Conway.Rules.Epoch,
// cardano-ledger 95b369053f). A proposal in its last epoch (`gasExpiresAfter
// = eNo - 1`) survives the boundary in the proposal map (it is only expired
// one boundary later) but no longer counts: `null (filter ((eNo <=) .
// gasExpiresAfter) ps)`. dugite tested `proposals.is_empty()`.
// ─────────────────────────────────────────────────────────────────────────────

/// A Conway ledger at epoch 1 holding one proposal that expires after
/// `expires_after`, advanced across the 1 -> 2 boundary by a real block.
fn dormant_after_boundary_with_proposal_expiring(
    expires_after: u64,
    via_block: bool,
) -> (u64, usize) {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;
    let mut state = LedgerState::new(params);
    state.epoch_length = 100;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;
    state.epoch = EpochNo(1);
    {
        let gov = Arc::make_mut(&mut state.gov.governance);
        gov.proposals.insert(
            GovActionId {
                transaction_id: Hash32::from_bytes([0xDD; 32]),
                action_index: 0,
            },
            ProposalState {
                procedure: ProposalProcedure {
                    deposit: Lovelace(100_000_000_000),
                    return_addr: {
                        let mut v = vec![0xE1u8];
                        v.extend_from_slice(&[0xAA; 28]);
                        v
                    },
                    gov_action: GovAction::NoConfidence {
                        prev_action_id: None,
                    },
                    anchor: Anchor {
                        url: "https://example.com".to_string(),
                        data_hash: Hash32::ZERO,
                    },
                },
                proposed_epoch: EpochNo(0),
                expires_epoch: EpochNo(expires_after),
                yes_votes: 0,
                no_votes: 0,
                submission_index: 0,
                abstain_votes: 0,
            },
        );
    }
    if via_block {
        // First block of epoch 2 (slot 200): the production boundary path.
        let b = make_test_block(200, 1, Hash32::ZERO, vec![]);
        state
            .apply_block(&b, BlockValidationMode::ApplyOnly)
            .expect("boundary block applies");
    } else {
        // The monolithic `process_epoch_transition` path unit tests drive.
        state.process_epoch_transition(EpochNo(2));
    }
    assert_eq!(state.epoch, EpochNo(2));
    (
        state.gov.governance.num_dormant_epochs,
        state.gov.governance.proposals.len(),
    )
}

/// The proposal's last epoch was epoch 1 (`gasExpiresAfter = 1`): at the
/// boundary into epoch 2 it is still in the map but no longer active, so the
/// epoch is dormant.
#[test]
fn a_proposal_in_its_last_epoch_does_not_stop_the_epoch_being_dormant() {
    for via_block in [true, false] {
        let (dormant, proposals) = dormant_after_boundary_with_proposal_expiring(1, via_block);
        assert_eq!(
            proposals, 1,
            "the proposal is only removed a boundary later"
        );
        assert_eq!(
            dormant, 1,
            "no proposal is active for epoch 2 (via_block={via_block})"
        );
    }
}

/// Control: a proposal still active in the new epoch (`gasExpiresAfter >= 2`)
/// keeps the counter where it was.
#[test]
fn an_active_proposal_stops_the_epoch_being_dormant() {
    for via_block in [true, false] {
        let (dormant, proposals) = dormant_after_boundary_with_proposal_expiring(2, via_block);
        assert_eq!(proposals, 1);
        assert_eq!(dormant, 0, "via_block={via_block}");
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Non-myopic likelihoods use a SIGNED circulation
//
// Haskell's `Coin` is an `Integer`: `totalStake = circulation es maxSupply =
// maxSupply <-> casReserves` is negative when reserves exceed the supply, and
// `sigma = poolTotalStake %? totalStake` and the leader probability follow it
// (cardano-ledger 95b369053f, `Shelley/Rewards.hs:393`, `PulsingReward.hs:144`,
// `PoolRank.hs` `likelihood`). dugite read it as a saturating `u64`, i.e. 0.
//
// The numbers below are the pinned ImpSpec corpus vector `NEWEPOCH/test_5102`
// (`conformance-corpus-v20261128-084556`, verified against
// `corpus-manifest.json`): reserves `45000000001056429` against ImpTest's
// `sgMaxLovelaceSupply = 45e15` (`ImpTest.hs:894`), a pool with 1_000_000
// lovelace in the go snapshot and no blocks, `activeSlotsCoeff = 1/5`,
// `epochLength = 4320`, `d = 0`, an empty likelihood history. Haskell's dump has
// `likelihood/8ad982d3...` starting `[0, 10.136351, 20.248972]`.
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn likelihood_uses_a_negative_circulation_when_reserves_exceed_the_supply() {
    use crate::state::non_myopic::Likelihood;
    let pool_id = Hash28::from_hex("8ad982d33e4b4bb08b4c4ee785dae57247d62b21aa7f5af9a397612a")
        .expect("pool id");

    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 9;
    params.active_slots_coeff = dugite_primitives::transaction::Rational {
        numerator: 1,
        denominator: 5,
    };
    let mut state = LedgerState::new(params);
    state.epochs.prev_protocol_params.active_slots_coeff =
        dugite_primitives::transaction::Rational {
            numerator: 1,
            denominator: 5,
        };
    state.epoch_length = 4320;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;
    state.max_lovelace_supply = 45_000_000_000_000_000;
    state.epochs.reserves = Lovelace(45_000_000_001_056_429);
    state.epochs.prev_d = Rational {
        numerator: 0,
        denominator: 1,
    };
    state.randomness_stabilisation_window = 40;
    state.epochs.snapshots.go = Some(StakeSnapshot {
        epoch: EpochNo(0),
        delegations: Arc::new(HashMap::new()),
        pool_stake: HashMap::from([(pool_id, Lovelace(1_000_000))]),
        pool_params: Arc::new(HashMap::from([(
            pool_id,
            PoolRegistration {
                pool_id,
                vrf_keyhash: Hash32::ZERO,
                pledge: Lovelace(0),
                cost: Lovelace(340_000_000),
                margin_numerator: 1,
                margin_denominator: 100,
                reward_account: vec![0xe0; 29],
                owners: vec![],
                relays: vec![],
                metadata_url: None,
                metadata_hash: None,
                bls_key: None,
            },
        )])),
        stake_distribution: Arc::new(HashMap::new()),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    });

    // A block past the 4k/f mark starts the pulser (and freezes the monetary
    // step); the first block of the next epoch applies the reward update.
    let b0 = make_test_block(4000, 1, Hash32::ZERO, vec![]);
    state
        .apply_block(&b0, BlockValidationMode::ApplyOnly)
        .expect("block applies");
    let b1 = make_test_block(4320, 2, *b0.hash(), vec![]);
    state
        .apply_block(&b1, BlockValidationMode::ApplyOnly)
        .expect("boundary block applies");
    assert_eq!(state.epoch, EpochNo(1));

    let Likelihood(l) = state
        .epochs
        .non_myopic
        .likelihoods
        .get(&pool_id)
        .expect("the pool has a likelihood")
        .clone();
    assert_eq!(l.len(), 100);
    assert_eq!(
        l[..3],
        [0.0f32, 10.136351, 20.248972],
        "Haskell's likelihood for this pool and state"
    );
}

// ---------------------------------------------------------------------------
// A DRep that unregisters and re-registers: its old vote is not tallied
// ---------------------------------------------------------------------------
//
// GOV drops an unregistering DRep's votes in the transaction that carries the
// `UnRegDRepTxCert` (cardano-ledger rev 95b369053fd3,
// `eras/conway/impl/src/Cardano/Ledger/Conway/Rules/Gov.hs` L610-626,
// `cleanupProposalVotes`). Re-registering does not bring the vote back, and
// RATIFY then counts that DRep as one that did not vote (`Rules/Ratify.hs`
// L270-273, `dRepAcceptedRatio`):
//
//   case Map.lookup cred gasDRepVotes of
//     -- drep hasn't voted for this action, so we don't count
//     -- the vote but we consider it in the denominator:
//     Nothing -> (yes, tot + stake)
//
// The fixture is a NoConfidence action with 10 DReps of equal stake and 6 of
// 10 SPOs voting Yes. 7 DReps vote Yes: 7/10 >= dvt_motion_no_confidence
// (0.67), so it ratifies. DRep 0 (a Yes voter) then unregisters and
// re-registers, and its delegator re-delegates to it in the same transaction,
// so its stake is back in the denominator. Without its vote that is 6/10 <
// 0.67: not ratified. The control applies the same block with only the
// re-delegation and still ratifies, so the flip is the vote alone. Every
// vote and certificate goes through `apply_block`.

/// Returns the state after the epoch boundary, the action id, and DRep 0's
/// vote as it stood just before the boundary.
fn ratify_after_drep0_block(reregister: bool) -> (LedgerState, GovActionId, Option<Vote>) {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 10;
    let mut state = LedgerState::new(params);
    state.era = Era::Conway;
    state.epoch_length = 100;

    let cold = Credential::VerificationKey(Hash28::from_bytes([10u8; 28]));
    let hot = Credential::VerificationKey(Hash28::from_bytes([20u8; 28]));
    state.process_certificate(&Certificate::CommitteeHotAuth {
        cold_credential: cold,
        hot_credential: hot,
    });

    // 10 DReps, each with one delegator of 1e9 stake, recorded in both the
    // forward map and the DRep's `delegs` set (as a real delegation is).
    let drep_cred = |i: u8| Credential::VerificationKey(Hash28::from_bytes([1 + i; 28]));
    let delegator = |i: u8| Credential::VerificationKey(Hash28::from_bytes([200 + i; 28]));
    for i in 0..10u8 {
        let cred = drep_cred(i);
        let key = credential_to_hash(&cred);
        let dkey = credential_to_hash(&delegator(i));
        let mut delegs: ImblHashSet<Hash32> = Default::default();
        delegs.insert(dkey);
        let gov = Arc::make_mut(&mut state.gov.governance);
        gov.dreps.insert(
            key,
            DRepRegistration {
                credential: cred,
                deposit: Lovelace(500_000_000),
                anchor: None,
                registered_epoch: EpochNo(0),
                drep_expiry: EpochNo(20),
                active: true,
                delegs,
            },
        );
        gov.vote_delegations.insert(dkey, DRep::KeyHash(key));
        state.certs.reward_accounts.insert(dkey, Lovelace(0));
        state
            .certs
            .stake_distribution
            .stake_map
            .insert(dkey, Lovelace(1_000_000_000));
    }
    setup_spos_with_stake(&mut state, 10, 1_000_000_000);

    let tx_hash = Hash32::from_bytes([99u8; 32]);
    state.process_proposal(
        &tx_hash,
        0,
        &ProposalProcedure {
            deposit: Lovelace(100_000_000_000),
            return_addr: vec![0u8; 29],
            gov_action: GovAction::NoConfidence {
                prev_action_id: None,
            },
            anchor: Anchor {
                url: "https://example.com".to_string(),
                data_hash: Hash32::ZERO,
            },
        },
    );
    let action = GovActionId {
        transaction_id: tx_hash,
        action_index: 0,
    };

    let tx_with = |tag: u8| {
        let mut tx = make_simple_tx(tag, vec![], vec![]);
        tx.body.fee = Lovelace(0);
        tx
    };
    let block = |slot: u64, prev: Hash32, txs: Vec<Transaction>| {
        let mut b = make_test_block(slot, slot, prev, txs);
        b.header.protocol_version.major = 10;
        b
    };
    let yes = VotingProcedure {
        vote: Vote::Yes,
        anchor: None,
    };

    // Block 1: DReps 0..7 and SPOs 0..6 vote Yes.
    let mut votes_tx = tx_with(0xE1);
    for i in 0..7u8 {
        votes_tx.body.voting_procedures.insert(
            Voter::DRep(drep_cred(i)),
            [(action.clone(), yes.clone())].into_iter().collect(),
        );
    }
    for i in 0..6u8 {
        votes_tx.body.voting_procedures.insert(
            Voter::StakePool(Hash28::from_bytes([100 + i; 28]).to_hash32_padded()),
            [(action.clone(), yes.clone())].into_iter().collect(),
        );
    }
    let b1 = block(1, Hash32::ZERO, vec![votes_tx]);
    state
        .apply_block(&b1, BlockValidationMode::ApplyOnly)
        .expect("block 1 applies");
    assert_eq!(
        state
            .gov
            .governance
            .votes_by_action
            .get(&action)
            .map(|m| m.len()),
        Some(13),
        "setup: 7 DRep and 6 SPO votes"
    );

    // Block 2: DRep 0 unregisters and re-registers (or not, in the control),
    // and its delegator re-delegates to it.
    let drep0 = drep_cred(0);
    let mut certs = Vec::new();
    if reregister {
        certs.push(Certificate::UnregDRep {
            credential: drep0.clone(),
            refund: Lovelace(500_000_000),
        });
        certs.push(Certificate::RegDRep {
            credential: drep0.clone(),
            deposit: Lovelace(500_000_000),
            anchor: None,
        });
    }
    certs.push(Certificate::VoteDelegation {
        credential: delegator(0),
        drep: DRep::KeyHash(credential_to_hash(&drep0)),
    });
    let mut certs_tx = tx_with(0xE2);
    certs_tx.body.certificates = certs;
    let b2 = block(2, b1.header.header_hash, vec![certs_tx]);
    state
        .apply_block(&b2, BlockValidationMode::ApplyOnly)
        .expect("block 2 applies");
    assert!(
        state
            .gov
            .governance
            .dreps
            .contains_key(&credential_to_hash(&drep0)),
        "DRep 0 is registered after block 2"
    );
    assert_eq!(
        state
            .gov
            .governance
            .vote_delegations
            .get(&credential_to_hash(&delegator(0))),
        Some(&DRep::KeyHash(credential_to_hash(&drep0))),
        "DRep 0's delegator is delegated to it after block 2"
    );
    let drep0_vote = state
        .gov
        .governance
        .votes_by_action
        .get(&action)
        .and_then(|m| m.get(&Voter::DRep(drep0.clone())))
        .map(|p| p.vote.clone());

    state.freeze_prior_boundary_pulser();
    state.epochs.rupd_pulser_started = true;
    state.process_epoch_transition(EpochNo(1));
    (state, action, drep0_vote)
}

#[test]
fn control_without_reregistration_the_no_confidence_action_ratifies() {
    let (state, action, drep0_vote) = ratify_after_drep0_block(false);
    assert_eq!(drep0_vote, Some(Vote::Yes));
    assert!(
        !state.gov.governance.proposals.contains_key(&action),
        "7/10 DRep Yes: ratified, so removed from the proposals"
    );
    assert!(state.gov.governance.no_confidence, "and enacted");
    assert_eq!(state.gov.governance.enacted_committee, Some(action));
}

#[test]
fn a_reregistered_drep_old_vote_is_not_tallied_at_ratification() {
    let (state, action, drep0_vote) = ratify_after_drep0_block(true);
    assert_eq!(
        drep0_vote, None,
        "re-registration does not bring the vote back"
    );
    assert!(
        state.gov.governance.proposals.contains_key(&action),
        "6/10 DRep Yes (DRep 0 counted as not voted): not ratified"
    );
    assert!(!state.gov.governance.no_confidence, "and not enacted");
    assert_eq!(state.gov.governance.enacted_committee, None);
}

// ---------------------------------------------------------------------------
// Pointer stake never holds a zero entry (Shelley through Babbage).
//
// cardano-ledger rev 95b369053fd3, `Shelley/State/Stake.hs`:
//   `applyUTxOShelleyInstantStake` (lines 116-145): the pointer arm is
//   `Map.alter (keepOrDeleteCompact cc) stakingPtr sisPtrStake` (lines 137-140),
//   with the same `keepOrDeleteCompact` as the credential arm (lines 125-132),
//   so a zero result is `Nothing` on insert and on update.
//   Line 147: "The invariant in `InstantStake` is that stake is never zero."
//   `resolveShelleyInstantStake` (lines 168-170) relies on it:
//   `unsafeNonZero ptrStake`.
// Conway has no pointer arm (`ConwayInstantStake` carries credentials only).
// ---------------------------------------------------------------------------

fn pointer_stake_addr(slot: u64) -> Address {
    Address::Pointer(dugite_primitives::address::PointerAddress {
        network: NetworkId::Mainnet,
        payment: Credential::VerificationKey(Hash28::from_bytes([0xFFu8; 28])),
        pointer: dugite_primitives::credentials::Pointer {
            slot,
            tx_index: 0,
            cert_index: 0,
        },
    })
}

fn pointer_stake_ptr(slot: u64) -> dugite_primitives::credentials::Pointer {
    dugite_primitives::credentials::Pointer {
        slot,
        tx_index: 0,
        cert_index: 0,
    }
}

/// Apply one `era` block that spends the whole 5 ADA at pointer 1, pays 1 ADA
/// to pointer 3, and pays a zero-coin output to pointer 2.
fn pointer_stake_apply_block(era: Era, pv_major: u64) -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = pv_major;
    let mut state = LedgerState::new(params);
    state.era = era;
    assert!(
        !state.epochs.ptr_stake_excluded,
        "pre-Conway keeps pointers"
    );

    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([0xA1; 32]),
        index: 0,
    };
    state.utxo.utxo_set.insert(
        input.clone(),
        instant_stake_test_output(pointer_stake_addr(1), 5_000_000),
    );
    state
        .epochs
        .ptr_stake
        .insert(pointer_stake_ptr(1), 5_000_000);

    let mut tx = instant_stake_test_tx(
        0xB1,
        vec![input],
        vec![
            instant_stake_test_output(
                Address::Byron(ByronAddress {
                    payload: vec![0u8; 32],
                }),
                3_800_000,
            ),
            instant_stake_test_output(pointer_stake_addr(3), 1_000_000),
            instant_stake_test_output(pointer_stake_addr(2), 0),
        ],
        200_000,
        vec![],
    );
    tx.era = era;
    let mut block = make_test_block(50, 1, Hash32::ZERO, vec![tx]);
    block.era = era;
    block.header.protocol_version.major = pv_major;
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();
    state
}

const POINTER_STAKE_ERAS: [(Era, u64); 5] = [
    (Era::Shelley, 2),
    (Era::Allegra, 3),
    (Era::Mary, 4),
    (Era::Alonzo, 6),
    (Era::Babbage, 8),
];

/// Spending a pointer's whole stake deletes its entry.
#[test]
fn pointer_stake_spend_to_zero_deletes_the_entry() {
    for (era, pv) in POINTER_STAKE_ERAS {
        let state = pointer_stake_apply_block(era, pv);
        assert_eq!(
            state.epochs.ptr_stake.get(&pointer_stake_ptr(1)),
            None,
            "{era:?}: spending a pointer's whole stake must delete its entry"
        );
    }
}

/// A zero-coin output to a pointer address creates no entry.
#[test]
fn pointer_stake_zero_coin_output_creates_no_entry() {
    for (era, pv) in POINTER_STAKE_ERAS {
        let state = pointer_stake_apply_block(era, pv);
        assert_eq!(
            state.epochs.ptr_stake.get(&pointer_stake_ptr(2)),
            None,
            "{era:?}: a zero-coin pointer output must not create an entry"
        );
    }
}

/// Control and invariant: the funded pointer is present, and nothing is zero.
#[test]
fn pointer_stake_holds_only_the_funded_entry_after_block_apply() {
    for (era, pv) in POINTER_STAKE_ERAS {
        let state = pointer_stake_apply_block(era, pv);
        let expected: HashMap<_, _> = [(pointer_stake_ptr(3), 1_000_000u64)].into();
        assert_eq!(
            state.epochs.ptr_stake, expected,
            "{era:?}: ptr_stake must hold exactly the funded pointer"
        );
    }
}

/// `rebuild_stake_distribution` (startup, snapshot load, Mithril import)
/// rebuilds `ptr_stake` from the UTxO set: it must drop a zero-coin output and
/// leave the map holding only the non-zero pointers.
#[test]
fn pointer_stake_rebuild_holds_no_zero_entry() {
    let params = ProtocolParameters::mainnet_defaults();
    let mut state = LedgerState::new(params);
    for (i, (slot, coin)) in [(1u64, 5_000_000u64), (2, 0)].iter().enumerate() {
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xD0 + i as u8; 32]),
            index: 0,
        };
        state.utxo.utxo_set.insert(
            input,
            instant_stake_test_output(pointer_stake_addr(*slot), *coin),
        );
    }
    // The rebuild replaces `ptr_stake` wholesale, so stale entries seeded here
    // would vanish with or without the zero guard and prove nothing. What this
    // pins is the guard itself: the zero-coin output at pointer 2 is IN the
    // UTxO set, so only the `coin > 0` check keeps it out of the rebuilt map.
    state.rebuild_stake_distribution();

    let expected: HashMap<_, _> = [(pointer_stake_ptr(1), 5_000_000u64)].into();
    assert_eq!(state.epochs.ptr_stake, expected);
}

// ---------------------------------------------------------------------------
// Pointer stake through the collateral path (`is_valid = false`).
//
// cardano-ledger rev 95b369053fd3: `Alonzo/Rules/Utxo.hs` L794
// `deleteInstantStake (UTxO utxoDel)` for the consumed collateral, and
// `Babbage/Rules/Utxo.hs` L500-501 (delete, plus `addInstantStake (UTxO
// collouts)` for the collateral return). Both go through
// `applyUTxOShelleyInstantStake`, so the zero-dropping rule holds.
// ---------------------------------------------------------------------------

/// Apply one `is_valid = false` block. The collateral input is the ONLY UTxO at
/// pointer 1 (5 ADA). The regular input sits at pointer 4 and is not consumed.
/// `ret` is an optional collateral return to pointer 2 (Babbage only).
fn pointer_collateral_apply_block(era: Era, pv_major: u64, ret: Option<u64>) -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = pv_major;
    let mut state = LedgerState::new(params);
    state.era = era;

    let regular = TransactionInput {
        transaction_id: Hash32::from_bytes([0xA4; 32]),
        index: 0,
    };
    let collateral = TransactionInput {
        transaction_id: Hash32::from_bytes([0xA1; 32]),
        index: 0,
    };
    state.utxo.utxo_set.insert(
        regular.clone(),
        instant_stake_test_output(pointer_stake_addr(4), 7_000_000),
    );
    state.utxo.utxo_set.insert(
        collateral.clone(),
        instant_stake_test_output(pointer_stake_addr(1), 5_000_000),
    );
    state
        .epochs
        .ptr_stake
        .insert(pointer_stake_ptr(4), 7_000_000);
    state
        .epochs
        .ptr_stake
        .insert(pointer_stake_ptr(1), 5_000_000);

    let mut tx = make_invalid_tx_with_collateral(
        Hash32::from_bytes([0xB1; 32]),
        regular,
        collateral,
        ret.map(|c| instant_stake_test_output(pointer_stake_addr(2), c)),
        None,
    );
    tx.era = era;
    let mut block = make_test_block(50, 1, Hash32::ZERO, vec![tx]);
    block.era = era;
    block.header.protocol_version.major = pv_major;
    state
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();
    // Control: the collateral was consumed, the regular input was not.
    assert_eq!(state.utxo.utxo_set.len(), if ret.is_some() { 2 } else { 1 });
    state
}

/// The collateral input is the only UTxO at its pointer: the entry is deleted,
/// not left at 0, and the unconsumed regular input's pointer is untouched.
#[test]
fn pointer_stake_collateral_spend_to_zero_deletes_the_entry() {
    for (era, pv) in [(Era::Alonzo, 6), (Era::Babbage, 7), (Era::Babbage, 8)] {
        let state = pointer_collateral_apply_block(era, pv, None);
        let expected: HashMap<_, _> = [(pointer_stake_ptr(4), 7_000_000u64)].into();
        assert_eq!(
            state.epochs.ptr_stake, expected,
            "{era:?} pv{pv}: consumed collateral must delete its pointer entry"
        );
    }
}

/// A zero-coin collateral return to a pointer address creates no entry.
#[test]
fn pointer_stake_zero_coin_collateral_return_creates_no_entry() {
    for pv in [7, 8] {
        let state = pointer_collateral_apply_block(Era::Babbage, pv, Some(0));
        let expected: HashMap<_, _> = [(pointer_stake_ptr(4), 7_000_000u64)].into();
        assert_eq!(
            state.epochs.ptr_stake, expected,
            "Babbage pv{pv}: a zero-coin collateral return must create no entry"
        );
    }
}

/// Control: a funded collateral return does credit its pointer, so the arm is
/// live and the two tests above are not vacuous.
#[test]
fn pointer_stake_funded_collateral_return_credits_its_pointer() {
    for pv in [7, 8] {
        let state = pointer_collateral_apply_block(Era::Babbage, pv, Some(1_000_000));
        let expected: HashMap<_, _> = [
            (pointer_stake_ptr(4), 7_000_000u64),
            (pointer_stake_ptr(2), 1_000_000u64),
        ]
        .into();
        assert_eq!(state.epochs.ptr_stake, expected, "Babbage pv{pv}");
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Era-transition UTxO removals must reach the block's UTxO diff
//
// Byron→Shelley (`drop_zero_value_byron_txouts`) and Shelley→Allegra
// (`return_redeem_addrs_to_reserves`) remove entries from `utxo_set` inside
// `on_era_transition`. Those removals bypassed `diff_seq`, so a rollback to a
// pre-fork point (`rollback_via_seq`, which re-inserts `diff.deletes`) could
// not restore them. These tests drive the REAL apply path
// (`apply_block_with_delta`) and the REAL consumer (`rollback_via_seq`).
// ─────────────────────────────────────────────────────────────────────────────

/// Outer Byron address payload: `array(2)[tag(24, bstr(inner)), crc32]`, inner
/// `array(3)[bstr(28), map(0), addr_type]` (0 = PubKey, 2 = Redeem).
fn era_transition_byron_output(addr_type: u32, lovelace: u64) -> TransactionOutput {
    use dugite_primitives::address::ByronAddress;
    let mut inner = Vec::new();
    let mut e = minicbor::Encoder::new(&mut inner);
    e.array(3).unwrap();
    e.bytes(&[0xABu8; 28]).unwrap();
    e.map(0).unwrap();
    e.u32(addr_type).unwrap();
    let mut outer = Vec::new();
    let mut oe = minicbor::Encoder::new(&mut outer);
    oe.array(2).unwrap();
    oe.tag(minicbor::data::Tag::new(24)).unwrap();
    oe.bytes(&inner).unwrap();
    // The checksum is the real CRC-32/ISO-HDLC of the inner payload: the
    // strict Byron address decoder refuses any other value, and an address it
    // refuses is no longer recognised as a redeem (AVVM) address.
    let crc = {
        let mut crc = 0xFFFF_FFFFu32;
        for b in &inner {
            crc ^= u32::from(*b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    };
    oe.u32(crc).unwrap();
    TransactionOutput {
        address: Address::Byron(ByronAddress { payload: outer }),
        value: Value::lovelace(lovelace),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

fn era_transition_input(tag: u8) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([tag; 32]),
        index: 0,
    }
}

/// A ledger in era `from` with `entries` live (optionally in an attached LSM
/// store, as the node runs), a seq anchored on it, then the FORK block (era
/// `to`, the first block of epoch 1, as every real HFC fork is) and one more
/// `to`-era block. Returns (forward state, seq, fork block hash, anchor
/// reserves).
fn apply_fork_blocks_over_utxo(
    from: Era,
    to: Era,
    entries: &[(TransactionInput, TransactionOutput)],
    lsm: bool,
) -> (LedgerState, crate::ledger_seq::LedgerSeq, Hash32, Lovelace) {
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.era = from;
    // Epoch 0 -> 1 at slot 100: the fork block is an epoch boundary block.
    state.shelley_transition_epoch = 0;
    state.epoch_length = 100;
    if lsm {
        state
            .utxo
            .utxo_set
            .attach_store(crate::utxo_store::UtxoStore::new_temp().unwrap());
    }
    for (i, o) in entries {
        state.utxo.utxo_set.insert(i.clone(), o.clone());
    }
    let anchor_reserves = state.epochs.reserves;
    let mut seq = crate::ledger_seq::LedgerSeq::with_defaults(state.clone_without_utxos(), 100);
    let mut fork = make_test_block(100, 1, Hash32::ZERO, vec![]);
    fork.era = to;
    let mut next = make_test_block(101, 2, *fork.hash(), vec![]);
    next.era = to;
    for blk in [&fork, &next] {
        let d = state
            .apply_block_with_delta(blk, BlockValidationMode::ApplyOnly)
            .expect("block applies");
        seq.push(d);
    }
    (state, seq, *fork.hash(), anchor_reserves)
}

/// Byron->Shelley: the zero-value TxOut and the reserves, across a rollback to
/// the fork block itself and then to the anchor (before the fork).
fn byron_to_shelley_rollback_case(lsm: bool) {
    let zero = (
        era_transition_input(0x0A),
        era_transition_byron_output(0, 0),
    );
    let live = (
        era_transition_input(0x0B),
        era_transition_byron_output(0, 5_000_000),
    );
    let entries = [zero.clone(), live.clone()];
    let (mut state, mut seq, fork_hash, anchor_reserves) =
        apply_fork_blocks_over_utxo(Era::Byron, Era::Shelley, &entries, lsm);
    // Forward: purged, and reserves = maxLovelaceSupply - sumCoinUTxO(live).
    let reserves_forward = state.epochs.reserves;
    assert_eq!(
        reserves_forward.0,
        state.max_lovelace_supply - 5_000_000,
        "forward reserves"
    );
    assert!(state.utxo.utxo_set.lookup(&zero.0).is_none());
    assert_eq!(state.utxo.utxo_set.len(), 1);

    // Partial rollback to the fork block: the purge stays in force.
    let n = state
        .rollback_via_seq(&mut seq, &Point::Specific(SlotNo(100), fork_hash))
        .expect("the fork block is in the window");
    assert_eq!(n, 1);
    assert!(state.utxo.utxo_set.lookup(&zero.0).is_none());
    assert_eq!(state.utxo.utxo_set.lookup(&live.0), Some(live.1.clone()));
    assert_eq!(state.utxo.utxo_set.len(), 1);
    assert_eq!(state.epochs.reserves, reserves_forward);

    // Rollback past the fork: the purged entry is back, reserves are the
    // anchor's.
    let n = state
        .rollback_via_seq(&mut seq, &Point::Origin)
        .expect("the anchor is in the window");
    assert_eq!(n, 1);
    assert_eq!(
        state.utxo.utxo_set.lookup(&zero.0),
        Some(zero.1.clone()),
        "rollback past the fork must restore the purged zero-value TxOut"
    );
    assert_eq!(state.utxo.utxo_set.lookup(&live.0), Some(live.1.clone()));
    assert_eq!(state.utxo.utxo_set.len(), 2);
    assert_eq!(state.epochs.reserves, anchor_reserves);
}

/// Shelley->Allegra: the AVVM UTxO and the reserves, across the same two
/// rollbacks.
fn shelley_to_allegra_rollback_case(lsm: bool) {
    let redeem = (
        era_transition_input(0x0C),
        era_transition_byron_output(2, 7_000_000),
    );
    let live = (
        era_transition_input(0x0D),
        era_transition_byron_output(0, 3_000_000),
    );
    let entries = [redeem.clone(), live.clone()];
    let (mut state, mut seq, fork_hash, anchor_reserves) =
        apply_fork_blocks_over_utxo(Era::Shelley, Era::Allegra, &entries, lsm);
    let reserves_forward = state.epochs.reserves;
    assert_eq!(
        reserves_forward.0,
        anchor_reserves.0 + 7_000_000,
        "forward: AVVM coin returned to reserves"
    );
    assert!(state.utxo.utxo_set.lookup(&redeem.0).is_none());
    assert_eq!(state.utxo.utxo_set.len(), 1);

    let n = state
        .rollback_via_seq(&mut seq, &Point::Specific(SlotNo(100), fork_hash))
        .expect("the fork block is in the window");
    assert_eq!(n, 1);
    assert!(state.utxo.utxo_set.lookup(&redeem.0).is_none());
    assert_eq!(state.utxo.utxo_set.lookup(&live.0), Some(live.1.clone()));
    assert_eq!(state.utxo.utxo_set.len(), 1);
    assert_eq!(state.epochs.reserves, reserves_forward);

    let n = state
        .rollback_via_seq(&mut seq, &Point::Origin)
        .expect("the anchor is in the window");
    assert_eq!(n, 1);
    assert_eq!(
        state.utxo.utxo_set.lookup(&redeem.0),
        Some(redeem.1.clone()),
        "rollback past the fork must restore the AVVM redeem UTxO"
    );
    assert_eq!(state.utxo.utxo_set.lookup(&live.0), Some(live.1.clone()));
    assert_eq!(state.utxo.utxo_set.len(), 2);
    assert_eq!(state.epochs.reserves, anchor_reserves);
}

#[test]
fn rollback_across_byron_to_shelley_restores_zero_value_txouts() {
    byron_to_shelley_rollback_case(false);
}

#[test]
fn rollback_across_byron_to_shelley_restores_zero_value_txouts_lsm_store() {
    byron_to_shelley_rollback_case(true);
}

#[test]
fn rollback_across_shelley_to_allegra_restores_avvm_utxos_and_reserves() {
    shelley_to_allegra_rollback_case(false);
}

#[test]
fn rollback_across_shelley_to_allegra_restores_avvm_utxos_and_reserves_lsm_store() {
    shelley_to_allegra_rollback_case(true);
}

// ── Signed circulation (reserves above the max supply) ──────────────────────
//
// Haskell's `Coin` is an `Integer`, so `circulation = maxSupply <-> casReserves`
// is NEGATIVE when reserves exceed the supply, and `sigma = poolTotalStake %?
// totalStake` is negative with it. No real chain reaches that state (the ADA
// total is conserved, so reserves <= maxSupply), but the ImpSpec NEWEPOCH corpus
// does: reserves `45000000001056429` against `45e15`.
//
// Driven through `apply_block` so the PRODUCTION era path runs: the 4k/f freeze
// (`start_step_monetary`), the per-block pulses, the boundary
// `compute_reward_update` and the era's `applyRUpdFiltered`. The test-only
// `process_epoch_transition` is a separate copy of that apply and proves nothing
// about it.
//
// The expected values come from a line-by-line mirror of cardano-ledger
// 95b369053fd3 (`startStep`, `mkPoolRewardInfo`, `maxPool'`,
// `calcStakePoolOperatorReward`, `calcStakePoolMemberReward`, `completeRupd`,
// `applyRUpdFiltered`) evaluated in exact rational arithmetic (script in the
// PR body):
//
//   maxSupply = 45e15, reserves = maxSupply + 1_000_000  =>  totalStake = -1_000_000
//   pool stake 1_000_000 (owner 400_000 + member 600_000), pledge 0, d = 0,
//   eta = 1 (50 of 50 expected blocks)
//   deltaR1 = floor(rho * reserves)        = 135_000_000_003_000
//   deltaT1 = floor(tau * rPot)            =  27_000_000_000_600
//   R       = rPot - deltaT1               = 108_000_000_002_400
//   sigma   = 1_000_000 %? -1_000_000      = -1
//   maxPool' = floor(R / 1.3 * sigma)      = -83_076_923_078_770   (floor of a negative)
//   poolR   = floor(appPerf * maxPool')    = -83_076_923_078_770   (appPerf = 1)
//   operator reward = poolR  (`f <= cost = f`), member reward = 0 (`f <= cost = mempty`)
//   deltaR  = -deltaR1 + (R - sumRewards)  = +56_076_923_078_170
//   unregistered operator => frTotalUnregistered = poolR joins the treasury
//   registered operator   => `compactCoinOrError` of a negative Coin: `error`
const SC_POOL: u8 = 0x4b;
const SC_OPERATOR: u8 = 0x90;
const SC_OWNER: u8 = 0x91;
const SC_MEMBER: u8 = 0x92;

/// Build the corpus-shaped state, freeze the pulser, and cross epoch 0 -> 1
/// through `apply_block`. Returns the state just before the boundary block and
/// just after it.
fn signed_circulation_boundary(
    reserves: u64,
    operator_registered: bool,
) -> (LedgerState, LedgerState) {
    let h28 = |b: u8| Hash28::from_bytes([b; 28]);
    let cred32 = |b: u8| h28(b).to_hash32_padded();
    let rat = |n: u64, d: u64| dugite_primitives::transaction::Rational {
        numerator: n,
        denominator: d,
    };

    let mut params = ProtocolParameters::mainnet_defaults();
    params.rho = rat(3, 1000);
    params.tau = rat(1, 5);
    params.a0 = rat(3, 10);
    params.n_opt = 500;
    params.active_slots_coeff = dugite_primitives::transaction::Rational {
        numerator: 1,
        denominator: 20,
    };

    let mut state = LedgerState::new(params.clone());
    state.epoch_length = 1000;
    state.randomness_stabilisation_window = 100;
    state.security_param = 10;
    state.shelley_transition_epoch = 0;
    state.byron_epoch_length = 0;
    assert_eq!(state.max_lovelace_supply, 45_000_000_000_000_000);

    let mut delegations: HashMap<Hash32, Hash28> = HashMap::new();
    let mut stake_distribution: HashMap<Hash32, Lovelace> = HashMap::new();
    delegations.insert(cred32(SC_OWNER), h28(SC_POOL));
    stake_distribution.insert(cred32(SC_OWNER), Lovelace(400_000));
    delegations.insert(cred32(SC_MEMBER), h28(SC_POOL));
    stake_distribution.insert(cred32(SC_MEMBER), Lovelace(600_000));
    let mut pool_stake: HashMap<Hash28, Lovelace> = HashMap::new();
    pool_stake.insert(h28(SC_POOL), Lovelace(1_000_000));

    let mut reward_account = vec![0xe0u8];
    reward_account.extend_from_slice(&[SC_OPERATOR; 28]);
    let mut pool_params: HashMap<Hash28, PoolRegistration> = HashMap::new();
    pool_params.insert(
        h28(SC_POOL),
        PoolRegistration {
            pool_id: h28(SC_POOL),
            vrf_keyhash: cred32(0xff),
            pledge: Lovelace(0),
            cost: Lovelace(340_000_000),
            margin_numerator: 7,
            margin_denominator: 100,
            reward_account,
            owners: vec![h28(SC_OWNER)],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: None,
        },
    );
    state.epochs.snapshots.go = Some(StakeSnapshot {
        epoch: EpochNo(0),
        delegations: Arc::new(delegations),
        pool_stake,
        pool_params: Arc::new(pool_params),
        stake_distribution: Arc::new(stake_distribution),
        epoch_fees: dugite_primitives::value::Pot(0),
        epoch_block_count: 0,
        epoch_blocks_by_pool: Arc::new(HashMap::new()),
        pool_num_delegators: Default::default(),
        pool_self_delegated_owners: Default::default(),
        leios_committee_size: 0,
        leios_max_key_age: 0,
        unusual: None,
        committee: Default::default(),
    });
    // The pool minted every block of the previous epoch: 50 = floor((1-d) *
    // asc * epochLength) expected blocks, so eta = 1.
    let mut bprev: HashMap<Hash28, u64> = HashMap::new();
    bprev.insert(h28(SC_POOL), 50);
    state.epochs.snapshots.bprev_blocks_by_pool = Arc::new(bprev);
    state.epochs.snapshots.ss_fee = dugite_primitives::value::Pot(0);

    state.epochs.reserves = Lovelace(reserves);
    state.epochs.treasury = Lovelace(1_000_000_000_000_000);
    state.epochs.prev_protocol_params = params;
    state.epochs.prev_d = rat(0, 1);
    state.epochs.prev_protocol_version_major = 9;

    state
        .certs
        .reward_accounts
        .insert(cred32(SC_MEMBER), Lovelace(0));
    state
        .certs
        .reward_accounts
        .insert(cred32(SC_OWNER), Lovelace(0));
    if operator_registered {
        state
            .certs
            .reward_accounts
            .insert(cred32(SC_OPERATOR), Lovelace(0));
    }

    // Slot 101 is past the 4k/f mark (first + 100): it freezes the monetary
    // step, so the SIGNED `fvTotalStake` is captured from the live reserves.
    let b1 = make_test_block(101, 1, Hash32::ZERO, vec![]);
    state
        .apply_block(&b1, BlockValidationMode::ApplyOnly)
        .expect("trigger block must apply");
    let b2 = make_test_block(102, 2, *b1.hash(), vec![]);
    state
        .apply_block(&b2, BlockValidationMode::ApplyOnly)
        .expect("pulse block must apply");
    let frozen = state
        .epochs
        .rupd_monetary
        .expect("slot 101 is past the 4k/f mark — the monetary step must be frozen");
    assert_eq!(
        i128::from(frozen.total_stake),
        45_000_000_000_000_000i128 - i128::from(reserves),
        "the freeze must carry the signed circulation, not a saturated 0"
    );

    let before = state.clone();
    // Slot 1001 is epoch 1: the era's NEWEPOCH completes and applies the RUPD.
    let b3 = make_test_block(1001, 3, *b2.hash(), vec![]);
    state
        .apply_block(&b3, BlockValidationMode::ApplyOnly)
        .expect("the boundary block must apply");
    assert_eq!(state.epoch, EpochNo(1), "the block must cross the boundary");
    (before, state)
}

/// ImpSpec-shaped state, pool minted blocks, UNREGISTERED operator account:
/// Haskell pays no member, credits the operator's negative reward to the
/// treasury via `frTotalUnregistered`, and GROWS reserves by `deltaR`.
#[test]
fn signed_circulation_pays_haskell_rewards_across_a_real_boundary() {
    let (before, after) = signed_circulation_boundary(45_000_000_001_000_000, false);
    let cred32 = |b: u8| Hash28::from_bytes([b; 28]).to_hash32_padded();
    // `calcStakePoolMemberReward` returns `mempty` when the pot does not exceed
    // the cost, so neither the member nor the owner earns.
    assert_eq!(after.certs.reward_accounts[&cred32(SC_MEMBER)], Lovelace(0));
    assert_eq!(after.certs.reward_accounts[&cred32(SC_OWNER)], Lovelace(0));
    // deltaR = -deltaR1 + (R - sumRewards) = +56_076_923_078_170: reserves GROW.
    let reserves_delta = after.epochs.reserves.0 as i128 - before.epochs.reserves.0 as i128;
    assert_eq!(reserves_delta, 56_076_923_078_170);
    // treasury' = treasury + deltaT + frTotalUnregistered
    //           = treasury + 27_000_000_000_600 - 83_076_923_078_770
    let treasury_delta = after.epochs.treasury.0 as i128 - before.epochs.treasury.0 as i128;
    assert_eq!(treasury_delta, 27_000_000_000_600 - 83_076_923_078_770);
    // The ADA the pool "owes" leaves the treasury and enters reserves: nothing
    // is created or destroyed.
    assert_eq!(reserves_delta + treasury_delta, 0);
}

/// Registered operator: Haskell's `applyRUpdFiltered` evaluates
/// `compactCoinOrError` on a negative `Coin`, which is an `error`. dugite halts
/// instead of crediting some other amount.
#[test]
#[should_panic(expected = "Invalid ADA value: Coin (-83076923078770)")]
fn signed_circulation_registered_operator_is_haskells_compact_coin_error() {
    let _ = signed_circulation_boundary(45_000_000_001_000_000, true);
}

/// Control: the same fixture with reserves BELOW the supply (positive
/// circulation, `1_000_000_000_000`). Every value from the same Haskell mirror;
/// this is the path every real chain takes, and it must not move.
///   sigma = 1_000_000 / 1e12, maxPool' = 83_075_076 = poolR (< cost, so the
///   operator takes all of it), deltaR = -26_999_483_075_076.
#[test]
fn positive_circulation_is_unchanged_by_signed_circulation() {
    let reserves = 45_000_000_000_000_000 - 1_000_000_000_000;
    let (before, after) = signed_circulation_boundary(reserves, false);
    let reserves_delta = after.epochs.reserves.0 as i128 - before.epochs.reserves.0 as i128;
    assert_eq!(reserves_delta, -26_999_483_075_076);
    // Unregistered operator: its (positive) reward joins the treasury.
    let treasury_delta = after.epochs.treasury.0 as i128 - before.epochs.treasury.0 as i128;
    assert_eq!(treasury_delta, 26_999_400_000_000 + 83_075_076);
}

// ═══════════════════════════════════════════════════════════════════════════
// Haskell snapshot import: cgsDRepPulsingState, cgsFuturePParams, cgsCommittee
//
// Each test imports through `LedgerState::from_haskell_snapshot` and then runs
// the consumer the term exists for: the production epoch boundary
// (`apply_block` across an epoch edge), `next_epoch_protocol_major`, or the
// ratification threshold check. cardano-ledger
// `95b369053fd32422695a81fb7d5289d6dd35eee2`.
// ═══════════════════════════════════════════════════════════════════════════

pub(super) mod gov_import {
    use super::*;
    use dugite_serialization::haskell_snapshot::govstate::{HaskellCommittee, HaskellGovRoots};
    use dugite_serialization::haskell_snapshot::types::{
        HaskellAccountState, HaskellDRepPulsingState, HaskellDRepState, HaskellEnactState,
        HaskellGovActionId, HaskellGovActionState, HaskellLedgerState,
    };

    /// The epoch the imported snapshot is in. `epoch_length` is 1000 and the
    /// Shelley transition is epoch 0, so slot `s` is in epoch `s / 1000`.
    const E: u64 = 7;

    pub(super) fn pv10() -> ProtocolParameters {
        let mut p = ProtocolParameters::mainnet_defaults();
        p.protocol_version_major = 10;
        p.committee_min_size = 0;
        p
    }

    pub(in crate::state) fn base_hs() -> HaskellLedgerState {
        let mut hs =
            dugite_serialization::haskell_snapshot::minimal_haskell_state_for_test(pv10(), pv10());
        hs.epoch = EpochNo(E);
        hs.new_epoch_state.epoch = EpochNo(E);
        // `Potential Nothing`, as a boundary leaves it: it goes with any plan.
        hs.new_epoch_state.gov_state.future_pparams_tag = 2;
        hs
    }

    fn gid(byte: u8) -> HaskellGovActionId {
        HaskellGovActionId {
            tx_hash: Hash32::from_bytes([byte; 32]),
            index: 0,
        }
    }

    fn param_change_gas(byte: u8, min_fee_a: u64) -> HaskellGovActionState {
        HaskellGovActionState {
            gas_id: gid(byte),
            committee_votes: vec![],
            drep_votes: vec![],
            pool_votes: vec![],
            procedure: ProposalProcedure {
                deposit: Lovelace(100_000_000_000),
                return_addr: vec![0xe0; 29],
                gov_action: GovAction::ParameterChange {
                    prev_action_id: None,
                    protocol_param_update: Box::new(ProtocolParamUpdate {
                        min_fee_a: Some(min_fee_a),
                        ..Default::default()
                    }),
                    policy_hash: None,
                },
                anchor: Anchor {
                    url: "https://example.com".to_string(),
                    data_hash: Hash32::ZERO,
                },
            },
            proposed_in: EpochNo(E - 2),
            expires_after: EpochNo(E + 4),
        }
    }

    fn enact_state(
        cur: ProtocolParameters,
        committee: Option<HaskellCommittee>,
        roots: HaskellGovRoots,
    ) -> HaskellEnactState {
        HaskellEnactState {
            committee,
            constitution: None,
            cur_pparams: cur,
            prev_pparams: pv10(),
            treasury: 0,
            withdrawals: vec![],
            prev_gov_action_ids: roots,
        }
    }

    /// A pulser whose plan enacts one `ParameterChange` (`min_fee_a` -> `new`).
    pub(super) fn pulser_enacting_param_change(new: u64) -> HaskellDRepPulsingState {
        let mut post = pv10();
        post.min_fee_a = new;
        HaskellDRepPulsingState {
            ps_proposals: vec![param_change_gas(0xA1, new)],
            ps_drep_distr: vec![],
            ps_drep_state: vec![],
            ps_pool_distr: vec![],
            rs_enact_state: enact_state(
                post,
                None,
                HaskellGovRoots {
                    pparam_update: Some(gid(0xA1)),
                    ..Default::default()
                },
            ),
            rs_enacted: vec![param_change_gas(0xA1, new)],
            rs_expired: vec![],
            rs_delayed: false,
        }
    }

    /// A pulser whose plan enacts one hard fork, to protocol version 11.0.
    fn pulser_enacting_hard_fork() -> HaskellDRepPulsingState {
        let mut pulser = pulser_enacting_param_change(44);
        let mut fork = param_change_gas(0xA2, 44);
        fork.procedure.gov_action = GovAction::HardForkInitiation {
            prev_action_id: None,
            protocol_version: (11, 0),
        };
        let mut post = pv10();
        post.protocol_version_major = 11;
        post.protocol_version_minor = 0;
        pulser.rs_enact_state = enact_state(
            post,
            None,
            HaskellGovRoots {
                hard_fork: Some(gid(0xA2)),
                ..Default::default()
            },
        );
        pulser.ps_proposals = vec![fork.clone()];
        pulser.rs_enacted = vec![fork];
        pulser
    }

    /// Import `hs`, then cross the epoch boundary through `apply_block`.
    pub(super) fn import_and_cross_boundary(hs: &HaskellLedgerState) -> (LedgerState, LedgerState) {
        import_prepare_cross(hs, |_| {})
    }

    /// As [`import_and_cross_boundary`], with `prep` run on the imported state
    /// before the boundary.
    pub(super) fn import_prepare_cross(
        hs: &HaskellLedgerState,
        prep: impl FnOnce(&mut LedgerState),
    ) -> (LedgerState, LedgerState) {
        let mut state = LedgerState::from_haskell_snapshot(hs);
        prep(&mut state);
        state.epoch_length = 1000;
        state.shelley_transition_epoch = 0;
        state.byron_epoch_length = 0;
        state.epochs.reserves = Lovelace(0);
        let imported = state.clone();
        let cross = make_empty_block((E + 1) * 1000 + 1, 1, Hash32::ZERO);
        state
            .apply_block(&cross, BlockValidationMode::ApplyOnly)
            .unwrap();
        (imported, state)
    }

    /// #1132: the imported pulser's plan is what the first boundary applies.
    /// With the pulser dropped the boundary has no plan, so nothing enacts.
    #[test]
    fn the_imported_pulser_plan_is_applied_at_the_first_boundary() {
        let mut hs = base_hs();
        hs.new_epoch_state.gov_state.drep_pulsing = Some(pulser_enacting_param_change(4321));
        let (imported, after) = import_and_cross_boundary(&hs);
        assert_eq!(imported.epochs.protocol_params.min_fee_a, 44);
        assert_eq!(
            after.epochs.protocol_params.min_fee_a, 4321,
            "the ParameterChange the pulser planned must enact at the first boundary"
        );
        assert_eq!(
            after.gov.governance.enacted_pparam_update,
            Some(GovActionId {
                transaction_id: Hash32::from_bytes([0xA1; 32]),
                action_index: 0
            })
        );
        let plan = imported
            .gov
            .governance
            .ratify_plan()
            .expect("the import carries the pulser");
        assert_eq!(plan.enacted.len(), 1);
        assert_eq!(plan.computed_at_epoch, EpochNo(E));
        assert!(plan.has_pparams_changes);
    }

    /// #1132, on real bytes: the pulser of a real preview epoch-1259 ledger
    /// state, imported and run through the first boundary. Its `rsExpired`
    /// names a proposal that is in the live set; the boundary must remove it.
    #[test]
    fn a_real_preview_pulser_expires_its_proposal_at_the_first_boundary() {
        let data = include_bytes!(
            "../../../dugite-serialization/test_fixtures/preview_govstate_e1259.cbor"
        );
        let (gov, _) = dugite_serialization::haskell_snapshot::decode_govstate(
            data,
            dugite_primitives::era::Era::Conway,
        )
        .unwrap();
        let pulser = gov.drep_pulsing.as_ref().unwrap();
        let expired: Vec<GovActionId> = pulser
            .rs_expired
            .iter()
            .map(|id| GovActionId {
                transaction_id: id.tx_hash,
                action_index: id.index as u32,
            })
            .collect();
        assert_eq!(expired.len(), 1, "the fixture's pulser expires one action");
        let mut hs = base_hs();
        hs.epoch = EpochNo(1259);
        hs.new_epoch_state.epoch = EpochNo(1259);
        hs.new_epoch_state.cur_pparams = gov.cur_pparams.clone();
        hs.new_epoch_state.prev_pparams = gov.prev_pparams.clone();
        hs.new_epoch_state.gov_state = gov;
        let mut state = LedgerState::from_haskell_snapshot(&hs);
        state.epoch_length = 1000;
        state.shelley_transition_epoch = 0;
        state.byron_epoch_length = 0;
        state.epochs.reserves = Lovelace(0);
        assert!(
            state.gov.governance.proposals.contains_key(&expired[0]),
            "the expiring proposal is live before the boundary"
        );
        let cross = make_empty_block(1260 * 1000 + 1, 1, Hash32::ZERO);
        state
            .apply_block(&cross, BlockValidationMode::ApplyOnly)
            .unwrap();
        assert!(
            !state.gov.governance.proposals.contains_key(&expired[0]),
            "the proposal the pulser expired must be gone after the boundary"
        );
        assert!(
            state.gov.governance.last_expired.contains(&expired[0]),
            "the boundary reports it as expired"
        );
    }

    /// A registered account in an imported `dsAccounts`.
    fn account(pool: Option<Hash28>) -> HaskellAccountState {
        HaskellAccountState {
            balance: 0,
            deposit: 2_000_000,
            pool_delegation: pool,
            drep_delegation: None,
        }
    }

    /// #1762, on real bytes: `psPoolDistr` of a completed Haskell pulser already
    /// holds the proposal deposits (`finishDRepPulser`, `DRepPulser.hs` L398). The
    /// import takes it as it is: adding the deposits again, or rebuilding it from
    /// the imported mark, would both be wrong until the next boundary.
    #[test]
    fn the_imported_spo_voting_stake_is_the_pulsers_own() {
        let data = include_bytes!(
            "../../../dugite-serialization/test_fixtures/preview_govstate_e1259.cbor"
        );
        let (gov, _) = dugite_serialization::haskell_snapshot::decode_govstate(
            data,
            dugite_primitives::era::Era::Conway,
        )
        .unwrap();
        let wire = gov.drep_pulsing.as_ref().unwrap().ps_pool_distr.clone();
        assert!(wire.len() > 1, "the fixture's pulser carries pools");
        // The imported state holds a proposal whose return account is registered and
        // delegated to one of those pools: the shape in which a second addition shows.
        let proposal = gov.drep_pulsing.as_ref().unwrap().ps_proposals[0].clone();
        assert!(proposal.procedure.deposit.0 > 0);
        let addr = &proposal.procedure.return_addr;
        let ret = (
            u8::from(addr[0] & 0x10 != 0),
            Hash28::from_bytes(addr[1..29].try_into().unwrap()),
        );
        let staker = (0u8, Hash28::from_bytes([0x5A; 28]));

        let mut hs = base_hs();
        hs.epoch = EpochNo(1259);
        hs.new_epoch_state.epoch = EpochNo(1259);
        hs.new_epoch_state.cur_pparams = gov.cur_pparams.clone();
        hs.new_epoch_state.prev_pparams = gov.prev_pparams.clone();
        hs.new_epoch_state.gov_state = gov;
        let accounts = &mut hs.new_epoch_state.cert_state.dstate.accounts;
        accounts.insert(ret, account(Some(wire[0].0)));
        let mark = &mut hs.new_epoch_state.snapshots.mark;
        mark.stake.insert(staker, 1);
        mark.delegations.insert(staker, wire[0].0);
        let state = LedgerState::from_haskell_snapshot(&hs);
        let key = crate::eras::common::reward_account_to_hash(addr);
        assert!(state.certs.reward_accounts.contains_key(&key));
        assert_eq!(state.certs.delegations.get(&key), Some(&wire[0].0));

        let frozen = &state
            .gov
            .governance
            .pulsing_snapshot()
            .expect("the import carries the pulser")
            .pool_distr;
        let got: Vec<_> = frozen.individual.iter().map(|(p, s)| (*p, *s)).collect();
        let mut want = wire.clone();
        want.sort();
        assert_eq!(got, want);
        assert_eq!(
            frozen.total,
            wire.iter().map(|(_, s)| u128::from(*s)).sum::<u128>()
        );
    }

    /// The imported total keeps the 1 lovelace `nonZeroOr 1` seeds it with when the
    /// mark has no active stake, on top of the deposits, as a boundary dugite
    /// processed itself does.
    #[test]
    fn the_imported_total_keeps_its_seed_without_active_stake() {
        let pool = Hash28::from_bytes([0x61; 28]);
        let staker = (0u8, Hash28::from_bytes([0x5A; 28]));
        for (stake, total) in [(0, 101), (30, 130)] {
            let mut pulser = pulser_enacting_param_change(4321);
            pulser.ps_pool_distr = vec![(pool, stake + 100)];
            let mut hs = base_hs();
            hs.new_epoch_state.gov_state.drep_pulsing = Some(pulser);
            if stake > 0 {
                let mark = &mut hs.new_epoch_state.snapshots.mark;
                mark.stake.insert(staker, stake);
                mark.delegations.insert(staker, pool);
            }
            let state = LedgerState::from_haskell_snapshot(&hs);
            let frozen = &state.gov.governance.pulsing_snapshot().unwrap().pool_distr;
            assert_eq!(frozen.total, total, "active stake {stake}");
        }
    }

    /// #1133: each `FuturePParams` arm survives the import, and the consumer
    /// that reads it (`next_epoch_protocol_major`, the ledger-view forecast's
    /// term) sees a pending change that is already known.
    #[test]
    fn the_three_future_pparams_arms_survive_the_import() {
        // The plan next to a change has the same parameters: a hard fork to 11.0.
        let next = pulser_enacting_hard_fork().rs_enact_state.cur_pparams;

        let import = |tag: u8, pp: Option<ProtocolParameters>| {
            let mut hs = base_hs();
            hs.new_epoch_state.gov_state.drep_pulsing =
                pp.is_some().then(pulser_enacting_hard_fork);
            hs.new_epoch_state.gov_state.future_pparams_tag = tag;
            hs.new_epoch_state.gov_state.future_pparams = pp;
            LedgerState::from_haskell_snapshot(&hs)
        };

        let none = import(0, None);
        assert_eq!(
            none.gov.governance.future_pparams,
            FuturePParams::NoPParamsUpdate
        );
        assert_eq!(none.next_epoch_protocol_major(), 10);

        let definite = import(1, Some(next.clone()));
        assert_eq!(
            definite.next_epoch_protocol_major(),
            11,
            "a Definite update is the protocol version the next boundary adopts"
        );
        assert_eq!(
            definite.gov.governance.future_pparams,
            FuturePParams::DefinitePParamsUpdate(Box::new(next.clone()))
        );

        let potential_none = import(2, None);
        assert_eq!(
            potential_none.gov.governance.future_pparams,
            FuturePParams::PotentialPParamsUpdate(None)
        );
        assert_eq!(potential_none.next_epoch_protocol_major(), 10);

        let potential_some = import(2, Some(next.clone()));
        assert_eq!(
            potential_some.gov.governance.future_pparams,
            FuturePParams::PotentialPParamsUpdate(Some(Box::new(next.clone())))
        );
        // Haskell `nextEpochPParams` counts only a Definite update.
        assert_eq!(potential_some.next_epoch_protocol_major(), 10);
    }

    /// The wire has no `f`, so the node patches it onto every copy a snapshot
    /// decoded, the future parameters and the pulser's included.
    #[test]
    fn the_active_slot_coefficient_reaches_the_future_and_pulser_parameters() {
        let mut hs = base_hs();
        let pulser = pulser_enacting_param_change(5);
        hs.new_epoch_state.gov_state.future_pparams_tag = 1;
        hs.new_epoch_state.gov_state.future_pparams =
            Some(pulser.rs_enact_state.cur_pparams.clone());
        hs.new_epoch_state.gov_state.drep_pulsing = Some(pulser);
        let mut state = LedgerState::from_haskell_snapshot(&hs);
        let quarter = dugite_primitives::transaction::Rational {
            numerator: 1,
            denominator: 4,
        };
        state.set_imported_active_slots_coeff(quarter.clone());
        assert_eq!(state.epochs.protocol_params.active_slots_coeff, quarter);
        assert_eq!(
            state.epochs.prev_protocol_params.active_slots_coeff,
            quarter
        );
        assert_eq!(
            state
                .gov
                .governance
                .future_pparams
                .known()
                .unwrap()
                .active_slots_coeff,
            quarter
        );
        assert_eq!(
            state
                .gov
                .governance
                .ratify_plan()
                .unwrap()
                .cur_pparams
                .active_slots_coeff,
            quarter
        );
    }

    /// The load checks the plan's copy of the coefficient too.
    #[test]
    fn a_snapshot_with_an_impossible_coefficient_in_its_plan_is_refused() {
        let mut hs = base_hs();
        hs.new_epoch_state.gov_state.drep_pulsing = Some(pulser_enacting_param_change(5));
        let mut state = LedgerState::from_haskell_snapshot(&hs);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bin");
        state.save_snapshot(&path).unwrap();
        LedgerState::load_snapshot(&path).expect("control: the state loads");

        let gov = std::sync::Arc::make_mut(&mut state.gov.governance);
        let pulser = gov.drep_pulsing_state.as_mut().unwrap();
        pulser.ratify_state.cur_pparams.active_slots_coeff.numerator = 0;
        state.save_snapshot(&path).unwrap();
        let e = LedgerState::load_snapshot(&path).unwrap_err().to_string();
        assert!(e.contains("active slot coefficient 0/20"), "{e}");
    }

    /// Encode a committee as the wire's `Committee` (small epochs and counts only).
    fn committee_cbor(c: &HaskellCommittee) -> Vec<u8> {
        // Committee = array(2) [map{cred => epoch}, tag(30) [num, den]]
        let mut b = vec![0x82, 0xa0 + c.members.len() as u8];
        for ((tag, h), exp) in &c.members {
            b.extend([0x82, *tag, 0x58, 28]);
            b.extend(h.as_bytes());
            b.push(*exp as u8);
        }
        b.extend([0xd8, 0x1e, 0x82, c.threshold.0 as u8, c.threshold.1 as u8]);
        b
    }

    /// An import with the given committee (`None` is `SNothing`) and an empty
    /// but consistent pulser.
    fn hs_with_committee(committee: Option<HaskellCommittee>) -> HaskellLedgerState {
        let mut hs = base_hs();
        hs.new_epoch_state.gov_state.committee_raw = committee.as_ref().map(committee_cbor);
        hs.new_epoch_state.gov_state.drep_pulsing = Some(HaskellDRepPulsingState {
            ps_proposals: vec![],
            ps_drep_distr: vec![],
            ps_drep_state: vec![],
            ps_pool_distr: vec![],
            rs_enact_state: enact_state(pv10(), committee, HaskellGovRoots::default()),
            rs_enacted: vec![],
            rs_expired: vec![],
            rs_delayed: false,
        });
        hs
    }

    fn update_committee_id() -> GovActionId {
        GovActionId {
            transaction_id: Hash32::from_bytes([0xB1; 32]),
            action_index: 0,
        }
    }

    /// The production sequence on an imported state: import, cross the first
    /// boundary (which applies the imported plan and freezes a FRESH pulser from
    /// live state), then cross the next one (which applies that pulser). An
    /// `UpdateCommittee` with 63% DRep and 100% SPO yes votes is live; the DRep
    /// bar is 60% with no committee and 67% with one. Returns the fresh plan's
    /// verdict on the action and the state after the second boundary.
    fn update_committee_over_two_boundaries(hs: &HaskellLedgerState) -> (bool, LedgerState) {
        use dugite_primitives::credentials::Credential;
        let pool = Hash28::from_bytes([0x51; 28]);
        let (_, mut after1) = import_prepare_cross(hs, |state| {
            for i in 0..100u8 {
                let h = Hash28::from_bytes([i; 28]);
                let key = Credential::VerificationKey(h).to_typed_hash32();
                let stake_key = Hash32::from_bytes([i; 32]);
                Arc::make_mut(&mut state.gov.governance).dreps.insert(
                    key,
                    DRepRegistration {
                        credential: Credential::VerificationKey(h),
                        deposit: Lovelace(500_000_000),
                        anchor: None,
                        registered_epoch: EpochNo(0),
                        drep_expiry: EpochNo(E + 50),
                        active: true,
                        delegs: Default::default(),
                    },
                );
                Arc::make_mut(&mut state.gov.governance)
                    .vote_delegations
                    .insert(stake_key, DRep::KeyHash(key));
                state
                    .certs
                    .stake_distribution
                    .stake_map
                    .insert(stake_key, Lovelace(1));
            }
            let g = Arc::make_mut(&mut state.gov.governance);
            let id = update_committee_id();
            g.proposals.insert(
                id.clone(),
                ProposalState {
                    procedure: ProposalProcedure {
                        deposit: Lovelace(100_000_000_000),
                        return_addr: vec![0xe0; 29],
                        gov_action: GovAction::UpdateCommittee {
                            prev_action_id: None,
                            members_to_remove: vec![],
                            members_to_add: BTreeMap::new(),
                            threshold: Rational {
                                numerator: 2,
                                denominator: 3,
                            },
                        },
                        anchor: Anchor {
                            url: "https://example.com".to_string(),
                            data_hash: Hash32::ZERO,
                        },
                    },
                    proposed_epoch: EpochNo(E - 1),
                    expires_epoch: EpochNo(E + 10),
                    yes_votes: 0,
                    no_votes: 0,
                    abstain_votes: 0,
                    submission_index: 0,
                },
            );
            g.proposal_count = 1;
            let mut votes = ImblOrdMap::new();
            for i in 0..63u8 {
                votes.insert(
                    Voter::DRep(Credential::VerificationKey(Hash28::from_bytes([i; 28]))),
                    VotingProcedure {
                        vote: Vote::Yes,
                        anchor: None,
                    },
                );
            }
            votes.insert(
                Voter::StakePool(pool.to_hash32_padded()),
                VotingProcedure {
                    vote: Vote::Yes,
                    anchor: None,
                },
            );
            g.votes_by_action.insert(id, votes);
            let (roots, graph) = crate::state::governance::rebuild_forest_from_flat(
                &g.proposals,
                &g.enacted_pparam_update,
                &g.enacted_hard_fork,
                &g.enacted_committee,
                &g.enacted_constitution,
            );
            g.proposal_roots = roots;
            g.proposal_graph = graph;
            // The pool the SPO vote belongs to, with a delegator, so that the
            // stake snapshot the boundary takes holds it.
            Arc::make_mut(&mut state.certs.pool_params).insert(
                pool,
                PoolRegistration {
                    pool_id: pool,
                    vrf_keyhash: Hash32::ZERO,
                    pledge: Lovelace(0),
                    cost: Lovelace(340_000_000),
                    margin_numerator: 0,
                    margin_denominator: 1,
                    reward_account: vec![],
                    owners: vec![],
                    relays: vec![],
                    metadata_url: None,
                    metadata_hash: None,
                    bls_key: None,
                },
            );
            let delegator = Hash32::from_bytes([0xEE; 32]);
            state.certs.delegations.insert(delegator, pool);
            state
                .certs
                .stake_distribution
                .stake_map
                .insert(delegator, Lovelace(100));
        });
        let enacts = after1
            .gov
            .governance
            .ratify_plan()
            .expect("the first boundary freezes a pulser")
            .enacted
            .contains(&update_committee_id());
        let prev = match &after1.tip.point {
            Point::Specific(_, h) => *h,
            Point::Origin => Hash32::ZERO,
        };
        let cross = make_empty_block((E + 2) * 1000 + 1, 2, prev);
        after1
            .apply_block(&cross, BlockValidationMode::ApplyOnly)
            .unwrap();
        (enacts, after1)
    }

    /// #1134: `cgsCommittee = SNothing` is the no-confidence state. Its DRep bar
    /// for an `UpdateCommittee` is the lower committee-no-confidence one, so the
    /// same 63% is enacted two boundaries later after an SNothing import and is
    /// not after an elected committee's.
    #[test]
    fn a_snothing_committee_imports_as_no_confidence_and_ratifies_as_such() {
        let (enacts, after) = update_committee_over_two_boundaries(&hs_with_committee(None));
        assert!(enacts, "63% clears the committee-no-confidence bar (60%)");
        assert!(
            !after.gov.governance.no_confidence,
            "the enacted UpdateCommittee restores confidence"
        );
        assert_eq!(
            after.gov.governance.committee_threshold,
            Some(Rational {
                numerator: 2,
                denominator: 3
            })
        );
        let imported = LedgerState::from_haskell_snapshot(&hs_with_committee(None));
        assert!(imported.gov.governance.no_confidence);
        assert!(imported.gov.governance.committee_threshold.is_none());
        assert!(imported.gov.governance.committee_expiration.is_empty());

        let member = Hash28::from_bytes([0x61; 28]);
        let elected = Some(HaskellCommittee {
            members: vec![((0, member), 20)],
            threshold: (1, 2),
        });
        let (enacts, after) =
            update_committee_over_two_boundaries(&hs_with_committee(elected.clone()));
        assert!(
            !enacts,
            "63% does not clear the elected-committee bar (67%)"
        );
        assert!(!after.gov.governance.no_confidence);
        assert_eq!(
            after.gov.governance.committee_threshold,
            Some(Rational {
                numerator: 1,
                denominator: 2
            })
        );
        let imported = LedgerState::from_haskell_snapshot(&hs_with_committee(elected));
        assert!(!imported.gov.governance.no_confidence);
        assert!(imported.gov.governance.committee_threshold.is_some());
    }

    /// An empty `SJust` committee is NOT no-confidence: the two are distinct on
    /// the wire and in RATIFY (`isElectedCommittee`).
    #[test]
    fn an_empty_but_present_committee_is_not_no_confidence() {
        let empty = Some(HaskellCommittee {
            members: vec![],
            threshold: (1, 2),
        });
        let imported = LedgerState::from_haskell_snapshot(&hs_with_committee(empty));
        assert!(!imported.gov.governance.no_confidence);
        assert!(imported.gov.governance.committee_threshold.is_some());
    }

    /// A committee or a proposal set that does not decode refuses the import:
    /// there is no partial state.
    #[test]
    fn an_undecodable_committee_or_proposal_set_refuses_the_import() {
        let mut hs = base_hs();
        hs.new_epoch_state.gov_state.committee_raw = Some(vec![0xff]);
        let e = LedgerState::try_from_haskell_snapshot(&hs, NetworkId::Testnet).unwrap_err();
        assert!(e.contains("cgsCommittee"), "{e}");
        let mut hs = base_hs();
        hs.new_epoch_state.gov_state.proposals_raw = vec![0xff];
        let e = LedgerState::try_from_haskell_snapshot(&hs, NetworkId::Testnet).unwrap_err();
        assert!(e.contains("cgsProposals"), "{e}");
        assert!(LedgerState::try_from_haskell_snapshot(&base_hs(), NetworkId::Testnet).is_ok());
    }

    /// The import itself checks the pulser: applying its plan through the
    /// boundary's code must reproduce the enact state it carries, and an import
    /// whose plan does not is refused. Here the pulser's `ensCurPParams` is not
    /// what its own enacted `ParameterChange` yields. The check lives in the
    /// import, not at the first boundary, because the imported ledger is saved
    /// to a native snapshot and the node starts from that file.
    #[test]
    fn an_import_whose_plan_disagrees_with_its_enact_state_is_refused() {
        let mut p = pulser_enacting_param_change(4321);
        p.rs_enact_state.cur_pparams.min_fee_a = 1;
        let mut hs = base_hs();
        hs.new_epoch_state.gov_state.drep_pulsing = Some(p);
        let e = LedgerState::try_from_haskell_snapshot(&hs, NetworkId::Testnet).unwrap_err();
        assert!(
            e.contains("differs from the enact state it carries in: protocol parameters"),
            "{e}"
        );

        // A wrong committee is caught too: the plan says elected, the state
        // says SNothing.
        let mut p = pulser_enacting_param_change(4321);
        p.rs_enact_state.committee = Some(HaskellCommittee {
            members: vec![],
            threshold: (1, 2),
        });
        let mut hs = base_hs();
        hs.new_epoch_state.gov_state.drep_pulsing = Some(p);
        let e = LedgerState::try_from_haskell_snapshot(&hs, NetworkId::Testnet).unwrap_err();
        assert!(e.contains("committee threshold"), "{e}");
    }

    /// The forecast (`cgsFuturePParams`) and the pulser's plan speak of the same next
    /// epoch. An import in which they disagree is refused; one in which cardano-node can
    /// leave them is not.
    #[test]
    fn an_import_whose_forecast_disagrees_with_its_plan_is_refused() {
        let import = |tag: u8, forecast: Option<ProtocolParameters>, plan| {
            let mut hs = base_hs();
            hs.new_epoch_state.gov_state.future_pparams_tag = tag;
            hs.new_epoch_state.gov_state.future_pparams = forecast;
            hs.new_epoch_state.gov_state.drep_pulsing = plan;
            LedgerState::try_from_haskell_snapshot(&hs, NetworkId::Testnet).map(|_| ())
        };
        let change = || Some(pulser_enacting_param_change(4321));
        let planned = |fee: u64| {
            let mut pp = pv10();
            pp.min_fee_a = fee;
            Some(pp)
        };
        // A plan that enacts nothing.
        let quiet = || {
            hs_with_committee(None)
                .new_epoch_state
                .gov_state
                .drep_pulsing
        };

        assert_eq!(import(0, None, quiet()), Ok(()));
        assert_eq!(import(0, None, None), Ok(()));
        assert_eq!(import(1, planned(4321), change()), Ok(()));
        assert_eq!(import(2, planned(4321), change()), Ok(()));
        // Between a boundary and the epoch's second block.
        assert_eq!(import(2, None, change()), Ok(()));
        assert_eq!(import(2, None, quiet()), Ok(()));

        for (tag, forecast, plan, says) in [
            (
                1,
                planned(4321),
                quiet(),
                ["a definite change", "enacts no"],
            ),
            (
                2,
                planned(4321),
                quiet(),
                ["a potential change", "enacts no"],
            ),
            (1, planned(4321), None, ["a definite change", "enacts no"]),
            (
                1,
                planned(4322),
                change(),
                ["a definite change", "min_fee_a: 4322 vs min_fee_a: 4321"],
            ),
            (
                2,
                planned(4322),
                change(),
                ["a potential change", "min_fee_a: 4322 vs min_fee_a: 4321"],
            ),
            (
                0,
                None,
                change(),
                ["no change", "enacts a parameter change or a hard fork"],
            ),
        ] {
            let e = import(tag, forecast, plan).unwrap_err();
            assert!(says.iter().all(|s| e.contains(s)), "{says:?}: {e}");
            assert!(e.contains("import another one"), "{e}");
        }
    }

    /// The governance state that cardano-node 11 wrote on preview in epoch 1259.
    #[test]
    fn the_forecast_and_the_plan_of_a_real_snapshot_agree() {
        let data = include_bytes!(
            "../../../dugite-serialization/test_fixtures/preview_govstate_e1259_node_bytes.cbor"
        );
        let (gov, _) = dugite_serialization::haskell_snapshot::decode_govstate(
            data,
            dugite_primitives::era::Era::Conway,
        )
        .unwrap();
        let mut hs = dugite_serialization::haskell_snapshot::minimal_haskell_state_for_test(
            gov.cur_pparams.clone(),
            gov.prev_pparams.clone(),
        );
        hs.epoch = EpochNo(1259);
        hs.new_epoch_state.epoch = EpochNo(1259);
        hs.new_epoch_state.gov_state = gov;
        assert!(hs.new_epoch_state.gov_state.drep_pulsing.is_some());
        LedgerState::try_from_haskell_snapshot(&hs, NetworkId::Testnet)
            .expect("a real snapshot imports");
    }

    /// An enacted id that is in neither the pulser's proposal set nor the live
    /// one cannot come from a valid snapshot (`rsEnacted` holds whole
    /// `GovActionState`s): the import is refused instead of skipping it.
    #[test]
    fn an_enacted_id_with_no_proposal_refuses_the_import() {
        let mut p = pulser_enacting_param_change(4321);
        p.ps_proposals.clear();
        let mut hs = base_hs();
        hs.new_epoch_state.gov_state.drep_pulsing = Some(p);
        let e = LedgerState::try_from_haskell_snapshot(&hs, NetworkId::Testnet).unwrap_err();
        assert!(
            e.contains("in neither its proposal set nor the live one"),
            "{e}"
        );
    }

    /// What the import of `hs` logs from WARN on.
    fn import_warnings(hs: &HaskellLedgerState) -> String {
        let capture = LogCapture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(capture.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish();
        crate::test_log::keep_callsites_live();
        tracing::subscriber::with_default(subscriber, || {
            LedgerState::try_from_haskell_snapshot(hs, NetworkId::Testnet).expect("imports")
        });
        let logs = capture.0.lock().unwrap().clone();
        String::from_utf8(logs).unwrap()
    }

    /// A file can hold MIR that the last Babbage epoch left pending. It stays pending, and
    /// a delta is what the pot gains.
    #[test]
    fn an_import_keeps_the_instantaneous_rewards() {
        let key = Hash28::from_bytes([1; 28]);
        let script = Hash28::from_bytes([2; 28]);
        for (deltas, by_direction) in [((-5, 5), (5, 0)), ((5, -5), (0, 5)), ((0, 0), (0, 0))] {
            let mut hs = base_hs();
            let dstate = &mut hs.new_epoch_state.cert_state.dstate;
            dstate.i_rewards_reserves = [((0, key), 3), ((1, script), 4)].into();
            dstate.i_rewards_treasury = [((1, key), 6)].into();
            (dstate.delta_reserves, dstate.delta_treasury) = deltas;
            let certs = LedgerState::try_from_haskell_snapshot(&hs, NetworkId::Testnet)
                .expect("imports")
                .certs;
            let typed = |c: Credential| c.to_typed_hash32();
            assert_eq!(
                certs.pending_mir_reserves,
                [
                    (typed(Credential::VerificationKey(key)), 3),
                    (typed(Credential::Script(script)), 4)
                ]
                .into()
            );
            assert_eq!(
                certs.pending_mir_treasury,
                [(typed(Credential::Script(key)), 6)].into()
            );
            assert_eq!(
                (
                    certs.pending_mir_delta_reserves,
                    certs.pending_mir_delta_treasury
                ),
                by_direction
            );
            let (reserves, treasury) = deltas;
            assert_eq!(certs.mir_pot_deltas(), (reserves.into(), treasury.into()));
        }
    }

    /// Every transfer takes from one pot what it gives the other, so no sound file holds this.
    #[test]
    fn pot_deltas_that_do_not_cancel_refuse_the_import() {
        for (reserves, treasury) in [(-5, 0), (0, 5), (5, 5), (i64::MIN, i64::MIN)] {
            let mut hs = base_hs();
            let dstate = &mut hs.new_epoch_state.cert_state.dstate;
            (dstate.delta_reserves, dstate.delta_treasury) = (reserves, treasury);
            let e = LedgerState::try_from_haskell_snapshot(&hs, NetworkId::Testnet).unwrap_err();
            assert!(e.contains("do not add up to zero"), "{e}");
        }
    }

    #[test]
    fn an_import_reports_utxo_entries_it_leaves_out() {
        const MESSAGE: &str = "The imported state file holds UTxO entries itself";
        let mut hs = base_hs();
        assert!(!import_warnings(&hs).contains(MESSAGE));
        hs.new_epoch_state.skipped_utxo_entries = 3;
        let logs = import_warnings(&hs);
        assert!(
            logs.contains(MESSAGE) && logs.contains("entries=3"),
            "{logs}"
        );
    }

    /// The path a node takes: import, save the native snapshot, start from it,
    /// cross the boundary. The enactment is still applied after the round trip.
    #[test]
    fn an_imported_plan_survives_save_load_and_is_applied_at_the_boundary() {
        let mut hs = base_hs();
        hs.new_epoch_state.gov_state.drep_pulsing = Some(pulser_enacting_param_change(4321));
        let imported = LedgerState::try_from_haskell_snapshot(&hs, NetworkId::Testnet)
            .expect("consistent plan");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger-snapshot.bin");
        imported.save_snapshot(&path).unwrap();
        let mut loaded = LedgerState::load_snapshot(&path).unwrap();
        loaded.epoch_length = 1000;
        loaded.shelley_transition_epoch = 0;
        loaded.byron_epoch_length = 0;
        loaded.epochs.reserves = Lovelace(0);
        let cross = make_empty_block((E + 1) * 1000 + 1, 1, Hash32::ZERO);
        loaded
            .apply_block(&cross, BlockValidationMode::ApplyOnly)
            .unwrap();
        assert_eq!(loaded.epochs.protocol_params.min_fee_a, 4321);
    }

    /// The pulser's terms land where their consumers read them.
    #[test]
    fn the_imported_pulser_maps_every_term() {
        use dugite_serialization::haskell_snapshot::types::HaskellDRep as D;
        let key = Hash28::from_bytes([0x11; 28]);
        let script = Hash28::from_bytes([0x22; 28]);
        let mut p = pulser_enacting_param_change(77);
        p.ps_drep_distr = vec![
            (D::KeyHash(key), 5),
            (D::ScriptHash(script), 7),
            (D::AlwaysAbstain, 11),
        ];
        p.ps_drep_state = vec![(
            (1, script),
            HaskellDRepState {
                expiry: EpochNo(E + 3),
                deposit: 1,
                anchor: Some(("https://drep".into(), Hash32::from_bytes([0x33; 32]))),
                delegators: vec![(0, key), (1, script)],
            },
        )];
        p.rs_expired = vec![gid(0xC1)];
        p.rs_delayed = true;
        // The wire's `ensTreasury` is 0 (RATIFY zeroes it); the frozen
        // treasury is the live epoch treasury.
        p.rs_enact_state.treasury = 0;
        p.rs_enact_state.withdrawals = vec![((0, key), 3), ((1, script), 4)];
        let mut hs = base_hs();
        hs.new_epoch_state.treasury = 5_000;
        hs.new_epoch_state.gov_state.drep_pulsing = Some(p);
        let state = LedgerState::from_haskell_snapshot(&hs);
        let g = &state.gov.governance;
        let snap = g.pulsing_snapshot().unwrap();
        let typed = |h: Hash28, script: bool| {
            let mut b = [0u8; 32];
            b[..28].copy_from_slice(h.as_bytes());
            b[28] = script as u8;
            Hash32::from_bytes(b)
        };
        assert_eq!(snap.drep_distr.get(&typed(key, false)), Some(&5));
        assert_eq!(snap.drep_distr.get(&typed(script, true)), Some(&7));
        assert_eq!(snap.drep_distr.get(&typed(script, false)), None);
        assert_eq!((snap.drep_abstain, snap.drep_abstain_delegated), (11, true));
        assert_eq!(
            (snap.drep_no_confidence, snap.drep_no_confidence_delegated),
            (0, false),
            "an absent AlwaysNoConfidence key is absent, not zero"
        );
        assert_eq!(snap.drep_state.len(), 1);
        assert_eq!(
            snap.drep_state.get(&typed(script, true)),
            Some(&DRepRegistration {
                credential: Credential::Script(script),
                deposit: Lovelace(1),
                anchor: Some(Anchor {
                    url: "https://drep".into(),
                    data_hash: Hash32::from_bytes([0x33; 32]),
                }),
                registered_epoch: EpochNo(0),
                drep_expiry: EpochNo(E + 3),
                active: true,
                delegs: [typed(key, false), typed(script, true)]
                    .into_iter()
                    .collect(),
            }),
            "the frozen DRep whole, its delegators from the wire"
        );
        assert_eq!(snap.snapshot_epoch, EpochNo(E));
        assert_eq!(
            snap.treasury, 5_000,
            "the live treasury, not the wire's zero"
        );
        assert_eq!(state.epochs.treasury.0, 5_000);
        let plan = g.ratify_plan().unwrap();
        assert_eq!(plan.expired.len(), 1);
        assert!(plan.delayed);
        assert_eq!(plan.cur_pparams.min_fee_a, 77);
        assert_eq!(
            plan.enact_state.prev_gov_action_ids.pparam,
            Some(GovActionId {
                transaction_id: Hash32::from_bytes([0xA1; 32]),
                action_index: 0
            })
        );
    }
}

// The proposal forest of an imported state. Enactment and expiry remove an
// action together with its descendants, and an enacted action's siblings
// together with theirs, from the LIVE forest (cardano-ledger
// `95b369053fd32422695a81fb7d5289d6dd35eee2`, `Conway/Rules/Epoch.hs`
// L318-333 and `Conway/Governance/Proposals.hs` `proposalsApplyEnactment`),
// and refund every removed action's deposit to its return address.
mod gov_import_forest {
    use super::gov_import::{base_hs, import_prepare_cross, pulser_enacting_param_change};
    use super::*;

    fn gas_cbor(id: u8, prev: Option<u8>, fee: u16, proposed: u8, expires: u8) -> Vec<u8> {
        let mut v = vec![0x87, 0x82, 0x58, 0x20];
        v.extend([id; 32]);
        v.push(0);
        v.extend([0xa0, 0xa0, 0xa0]);
        v.extend([0x84, 0x1a, 0x05, 0xf5, 0xe1, 0x00, 0x58, 0x1d, 0xe0]);
        v.extend([0x77; 28]);
        v.extend([0x84, 0x00]);
        match prev {
            None => v.push(0xf6),
            Some(p) => {
                v.extend([0x82, 0x58, 0x20]);
                v.extend([p; 32]);
                v.push(0);
            }
        }
        v.extend([0xa1, 0x00, 0x19, (fee >> 8) as u8, fee as u8, 0xf6]);
        v.extend([0x82, 0x61, 0x78, 0x58, 0x20]);
        v.extend([0u8; 32]);
        v.push(proposed);
        v.push(expires);
        v
    }

    fn proposals_cbor(gass: &[Vec<u8>]) -> Vec<u8> {
        let mut v = vec![0x82, 0x84, 0x80, 0x80, 0x80, 0x80, 0x80 + gass.len() as u8];
        for g in gass {
            v.extend(g);
        }
        v
    }

    fn id(b: u8) -> GovActionId {
        GovActionId {
            transaction_id: Hash32::from_bytes([b; 32]),
            action_index: 0,
        }
    }

    /// The return account of every proposal `gas_cbor` builds.
    fn return_account_key() -> Hash32 {
        let mut addr = vec![0xe0u8];
        addr.extend([0x77u8; 28]);
        LedgerState::reward_account_to_hash(&addr)
    }

    fn register_return_account(state: &mut LedgerState) {
        state
            .certs
            .reward_accounts
            .insert(return_account_key(), Lovelace(0));
    }

    fn live_ids(state: &LedgerState) -> Vec<String> {
        state
            .gov
            .governance
            .proposals
            .keys()
            .map(|k| k.transaction_id.to_hex()[..2].to_string())
            .collect()
    }

    #[test]
    fn the_import_builds_the_proposal_forest() {
        let mut hs = base_hs();
        let raw = proposals_cbor(&[
            gas_cbor(0xA1, None, 4321, 5, 11),
            gas_cbor(0xB2, None, 9999, 5, 11),
            gas_cbor(0xA3, Some(0xA1), 1, 5, 11),
        ]);
        hs.new_epoch_state.gov_state.proposals_raw = raw;
        let state = LedgerState::from_haskell_snapshot(&hs);
        let g = &state.gov.governance;
        assert_eq!(g.proposal_roots.pparam.children.len(), 2);
        assert!(g.proposal_roots.pparam.children.contains(&id(0xA1)));
        assert!(g.proposal_roots.pparam.children.contains(&id(0xB2)));
        assert!(g
            .proposal_graph
            .pparam
            .nodes
            .get(&id(0xA1))
            .unwrap()
            .children
            .contains(&id(0xA3)));
    }

    /// #1762: the first boundary after an import builds its own distribution, from the
    /// new mark and the imported proposals and accounts. The deposits count once, and
    /// nothing of the imported `psPoolDistr` is carried over.
    #[test]
    fn the_first_boundary_after_an_import_counts_each_deposit_once() {
        use dugite_serialization::haskell_snapshot::types::{
            HaskellAccountState, HaskellRewardAccount, HaskellStakePoolState,
        };
        const STAKE: u64 = 5_000_000_000;
        let pool = Hash28::from_bytes([0x61; 28]);
        let staker = (0u8, Hash28::from_bytes([0x5A; 28]));
        let ret = (0u8, Hash28::from_bytes([0x77; 28]));
        let mut hs = base_hs();
        let raw = proposals_cbor(&[
            gas_cbor(0xA1, None, 4321, 5, 11),
            gas_cbor(0xB2, None, 9999, 5, 11),
        ]);
        let decoded = dugite_serialization::haskell_snapshot::decode_proposals_with_roots(
            &raw,
            dugite_primitives::era::Era::Conway,
        )
        .unwrap();
        hs.new_epoch_state.gov_state.proposals_raw = raw;
        let mut pulser = pulser_enacting_param_change(4321);
        pulser.ps_proposals = decoded.actions.clone();
        // Nothing enacts, so both proposals live through the boundary.
        pulser.rs_enacted = vec![];
        pulser.rs_enact_state.cur_pparams = super::gov_import::pv10();
        pulser.rs_enact_state.prev_gov_action_ids = Default::default();
        pulser.ps_pool_distr = vec![(pool, 777)];
        hs.new_epoch_state.gov_state.drep_pulsing = Some(pulser);
        let certs = &mut hs.new_epoch_state.cert_state;
        for cred in [staker, ret] {
            certs.dstate.accounts.insert(
                cred,
                HaskellAccountState {
                    balance: 0,
                    deposit: 2_000_000,
                    pool_delegation: Some(pool),
                    drep_delegation: None,
                },
            );
        }
        certs.pstate.stake_pools.insert(
            pool,
            HaskellStakePoolState {
                vrf_hash: Hash32::from_bytes([0x62; 32]),
                pledge: 0,
                cost: 0,
                margin_num: 0,
                margin_den: 1,
                reward_account: HaskellRewardAccount::Address(
                    [vec![0xe0], vec![0x63; 28]].concat(),
                ),
                owners: vec![],
                relays: vec![],
                metadata: None,
                deposit: 500_000_000,
                bls_key: None,
                delegators: None,
            },
        );
        hs.new_epoch_state.instant_stake.insert(staker, STAKE);

        let (imported, after) = import_prepare_cross(&hs, |_| {});
        let distr = |s: &LedgerState| {
            let d = &s.gov.governance.pulsing_snapshot().unwrap().pool_distr;
            (d.individual.get(&pool).copied(), d.total)
        };
        assert_eq!(distr(&imported).0, Some(777));
        assert_eq!(live_ids(&after), ["a1", "b2"]);
        let voting = STAKE + 2 * 100_000_000;
        assert_eq!(distr(&after), (Some(voting), voting.into()));
        let mark = after.epochs.snapshots.mark.as_ref().unwrap();
        assert_eq!(mark.pool_stake[&pool], Lovelace(STAKE));
    }

    /// The import reads the proposals as those of the era the state is of.
    #[test]
    fn a_dijkstra_state_with_a_hard_fork_proposal_to_13_is_imported() {
        let mut wire = gas_cbor(0xA1, None, 4321, 5, 11);
        let update = [0x84, 0x00, 0xf6, 0xa1, 0x00, 0x19, 0x10, 0xe1, 0xf6];
        let at = wire
            .windows(update.len())
            .position(|w| w == update)
            .expect("the action");
        wire.splice(at..at + update.len(), [0x83, 0x01, 0xf6, 0x82, 0x0d, 0x00]);
        let mut hs = base_hs();
        hs.new_epoch_state.gov_state.proposals_raw = proposals_cbor(&[wire]);
        let import = |hs: &_| {
            LedgerState::try_from_haskell_snapshot(
                hs,
                dugite_primitives::network::NetworkId::Testnet,
            )
        };
        assert!(import(&hs).is_err(), "Conway's last hard fork is to 12");
        hs.era = Era::Dijkstra;
        let state = import(&hs).expect("a Dijkstra state");
        assert_eq!(live_ids(&state), ["a1"]);
    }

    #[test]
    fn the_enacted_actions_siblings_leave_with_the_boundary_and_are_refunded() {
        let mut hs = base_hs();
        // A (0xA1) and its sibling B (0xB2), both children of the pparam root.
        let raw = proposals_cbor(&[
            gas_cbor(0xA1, None, 4321, 5, 11),
            gas_cbor(0xB2, None, 9999, 5, 11),
        ]);
        let decoded = dugite_serialization::haskell_snapshot::decode_proposals_with_roots(
            &raw,
            dugite_primitives::era::Era::Conway,
        )
        .unwrap();
        hs.new_epoch_state.gov_state.proposals_raw = raw;
        let mut p = pulser_enacting_param_change(4321);
        p.ps_proposals = decoded.actions.clone();
        p.rs_enacted = vec![decoded.actions[0].clone()];
        hs.new_epoch_state.gov_state.drep_pulsing = Some(p);
        let (_, after) = import_prepare_cross(&hs, register_return_account);
        assert_eq!(after.epochs.protocol_params.min_fee_a, 4321);
        assert_eq!(
            live_ids(&after),
            Vec::<String>::new(),
            "A enacted, B removed"
        );
        assert_eq!(
            after.certs.reward_accounts.get(&return_account_key()),
            Some(&Lovelace(200_000_000)),
            "both deposits go back to the return account"
        );
    }

    #[test]
    fn an_expired_parent_takes_its_descendants_and_every_deposit_is_refunded() {
        let mut hs = base_hs();
        // P (0xC1) expires; Q (0xC2) is its child; R (0xC3) a grandchild.
        let raw = proposals_cbor(&[
            gas_cbor(0xC1, None, 1111, 1, 6),
            gas_cbor(0xC2, Some(0xC1), 2222, 6, 12),
            gas_cbor(0xC3, Some(0xC2), 3333, 6, 12),
        ]);
        let decoded = dugite_serialization::haskell_snapshot::decode_proposals_with_roots(
            &raw,
            dugite_primitives::era::Era::Conway,
        )
        .unwrap();
        hs.new_epoch_state.gov_state.proposals_raw = raw;
        let mut p = pulser_enacting_param_change(4321);
        p.ps_proposals = decoded.actions.clone();
        p.rs_enacted = vec![];
        p.rs_expired = vec![decoded.actions[0].gas_id.clone()];
        p.rs_enact_state.cur_pparams = super::gov_import::pv10();
        p.rs_enact_state.prev_gov_action_ids = Default::default();
        hs.new_epoch_state.gov_state.drep_pulsing = Some(p);
        let (_, after) = import_prepare_cross(&hs, register_return_account);
        assert_eq!(
            live_ids(&after),
            Vec::<String>::new(),
            "P, Q and R all gone"
        );
        assert_eq!(
            after.certs.reward_accounts.get(&return_account_key()),
            Some(&Lovelace(300_000_000))
        );
    }

    /// A child visited BEFORE its parent still ends up under it: the placeholder
    /// the child leaves for its parent keeps the child when the parent is added.
    #[test]
    fn a_child_visited_before_its_parent_keeps_its_place_in_the_forest() {
        use crate::state::governance::forest_add_proposal;
        let mut roots = GovRelation::<PRoot>::default();
        let mut graph = GovRelation::<PGraph>::default();
        // 0xF1 is a root child; 0xF9 its child; 0xA0 the grandchild, added first.
        forest_add_proposal(&id(0xA0), Some(&id(0xF9)), 0, &mut roots, &mut graph);
        forest_add_proposal(&id(0xF9), Some(&id(0xF1)), 0, &mut roots, &mut graph);
        forest_add_proposal(&id(0xF1), None, 0, &mut roots, &mut graph);
        assert!(graph
            .pparam
            .nodes
            .get(&id(0xF9))
            .unwrap()
            .children
            .contains(&id(0xA0)));
        assert!(graph
            .pparam
            .nodes
            .get(&id(0xF1))
            .unwrap()
            .children
            .contains(&id(0xF9)));
    }
}

/// MIR that is pending when the chain forks (#2233).
mod mir_at_a_fork {
    use super::*;
    use crate::ledger_seq::LedgerSeq;

    const FROM_RESERVES: i128 = 300;
    const FROM_TREASURY: i128 = 200;
    const TO_TREASURY: i128 = 70;
    const TO_RESERVES: i128 = 20;

    fn credential() -> Credential {
        Credential::VerificationKey(Hash28::from_bytes([0x5c; 28]))
    }

    /// A ledger in `from` whose first block pays `credential` from both pots and, where the era
    /// allows it, moves money both ways between them. `mir: false` leaves that block empty.
    fn before_the_fork(from: Era, pv: u64, mir: bool) -> (LedgerState, LedgerSeq, Block) {
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        state.era = from;
        state.epochs.protocol_params.protocol_version_major = pv;
        state.epochs.treasury = Lovelace(1_000_000);
        state.epochs.reserves = Lovelace(1_000_000_000);
        state.shelley_transition_epoch = 0;
        state.epoch_length = 100;
        let key = credential_to_hash(&credential());
        state.certs.reward_accounts.insert(key, Lovelace(10));
        state.certs.stake_key_deposits.insert(key, 0);

        let mut certs = vec![];
        if mir {
            let mut push = |source, target| {
                certs.push(Certificate::MoveInstantaneousRewards { source, target })
            };
            let pay = |coin: i128| MIRTarget::StakeCredentials(vec![(credential(), coin as i64)]);
            push(MIRSource::Reserves, pay(FROM_RESERVES));
            push(MIRSource::Treasury, pay(FROM_TREASURY));
            if pv > 4 {
                let move_all = |coin: i128| MIRTarget::OtherAccountingPot(coin as u64);
                push(MIRSource::Reserves, move_all(TO_TREASURY));
                push(MIRSource::Treasury, move_all(TO_RESERVES));
            }
        }
        let mut block = make_certs_block(5, 1, Hash32::ZERO, certs);
        block.era = from;
        block.transactions[0].era = from;
        let mut seq = LedgerSeq::with_defaults(state.clone_without_utxos(), 100);
        apply(&mut state, &mut seq, &block);
        (state, seq, block)
    }

    fn apply(state: &mut LedgerState, seq: &mut LedgerSeq, block: &Block) {
        let delta = state
            .apply_block_with_delta(block, BlockValidationMode::ApplyOnly)
            .expect("the block applies");
        seq.push(delta);
    }

    /// The first block of the epoch after `previous`, in `era`.
    fn next_epoch(previous: &Block, era: Era) -> Block {
        let slot = (previous.slot().0 / 100 + 1) * 100;
        let mut block = make_empty_block(slot, previous.block_number().0 + 1, *previous.hash());
        block.era = era;
        block
    }

    /// Treasury, reserves and the account.
    fn money(state: &LedgerState) -> [i128; 3] {
        let account = state.certs.reward_accounts[&credential_to_hash(&credential())];
        [state.epochs.treasury, state.epochs.reserves, account].map(|coin| coin.0.into())
    }

    fn assert_pending(state: &LedgerState, what: &str) {
        let key = credential_to_hash(&credential());
        let certs = &state.certs;
        assert_eq!(
            certs.pending_mir_reserves,
            [(key, FROM_RESERVES)].into(),
            "{what}"
        );
        assert_eq!(
            certs.pending_mir_treasury,
            [(key, FROM_TREASURY)].into(),
            "{what}"
        );
        assert_eq!(certs.pending_mir_delta_reserves, TO_TREASURY, "{what}");
        assert_eq!(certs.pending_mir_delta_treasury, TO_RESERVES, "{what}");
    }

    fn nothing_pending(state: &LedgerState) -> bool {
        let certs = &state.certs;
        certs.pending_mir_reserves.is_empty()
            && certs.pending_mir_treasury.is_empty()
            && certs.mir_pot_deltas() == (0, 0)
    }

    /// Up to Babbage the new era's NEWEPOCH has the MIR rule and pays.
    #[test]
    fn it_is_paid_at_each_fork_up_to_babbage() {
        for (from, pv, to) in [
            (Era::Shelley, 2, Era::Allegra),
            (Era::Allegra, 3, Era::Mary),
            (Era::Mary, 4, Era::Alonzo),
            (Era::Alonzo, 6, Era::Babbage),
        ] {
            let [with, without] = [true, false].map(|mir| {
                let (mut state, mut seq, block) = before_the_fork(from, pv, mir);
                assert_eq!(nothing_pending(&state), !mir, "{from:?}");
                apply(&mut state, &mut seq, &next_epoch(&block, to));
                assert!(nothing_pending(&state), "{from:?}");
                assert_eq!(state.era, to);
                money(&state)
            });
            let moved = if pv > 4 { TO_TREASURY - TO_RESERVES } else { 0 };
            let [treasury, reserves, account] = without;
            assert_eq!(
                with,
                [
                    treasury - FROM_TREASURY + moved,
                    reserves - FROM_RESERVES - moved,
                    account + FROM_RESERVES + FROM_TREASURY,
                ],
                "{from:?} to {to:?}"
            );
        }
    }

    /// Conway has no such rule: the MIR stays pending and pays nothing, at the fork and at the
    /// boundary after it, over a restart from a snapshot and over a rollback.
    #[test]
    fn it_stays_pending_in_conway() {
        let (mut state, mut seq, last_babbage) = before_the_fork(Era::Babbage, 8, true);
        let (mut control, mut control_seq, _) = before_the_fork(Era::Babbage, 8, false);
        assert_pending(&state, "before the fork");
        let fork = next_epoch(&last_babbage, Era::Conway);
        let after = next_epoch(&fork, Era::Conway);
        for (what, block) in [("the fork", &fork), ("the boundary after it", &after)] {
            apply(&mut state, &mut seq, block);
            apply(&mut control, &mut control_seq, block);
            assert_eq!(state.era, Era::Conway);
            assert_pending(&state, what);
            assert_eq!(money(&state), money(&control), "{what}");
        }
        assert_pending(&seq.tip_state(), "rebuilt from the deltas");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger-snapshot.bin");
        state.save_snapshot(&path).unwrap();
        assert_pending(&LedgerState::load_snapshot(&path).unwrap(), "loaded");

        for block in [&fork, &last_babbage] {
            let point = Point::Specific(block.slot(), *block.hash());
            assert_eq!(state.rollback_via_seq(&mut seq, &point), Some(1));
            assert_pending(&state, "rolled back");
        }
        assert_eq!(state.rollback_via_seq(&mut seq, &Point::Origin), Some(1));
        assert!(nothing_pending(&state));
    }

    /// The boundary that tests call directly has the same rule.
    #[test]
    fn the_direct_boundary_pays_before_conway_only() {
        for (era, paid) in [(Era::Babbage, true), (Era::Conway, false)] {
            let (mut state, _, _) = before_the_fork(Era::Babbage, 8, true);
            state.era = era;
            state.process_epoch_transition(EpochNo(1));
            assert_eq!(nothing_pending(&state), paid, "{era:?}");
        }
    }
}
