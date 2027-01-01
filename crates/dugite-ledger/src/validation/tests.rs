//! Tests for Phase-1 transaction validation.
//!
//! All tests live here so production modules stay focused on logic only.

#[cfg(test)]
#[allow(clippy::module_inception)]
mod tests {
    use std::collections::{BTreeMap, HashSet};

    use dugite_primitives::address::{Address, ByronAddress};
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::protocol_params::ProtocolParameters;
    use dugite_primitives::transaction::*;
    use dugite_primitives::value::Value;

    use crate::utxo::UtxoSet;

    // Public entry points
    use super::super::{validate_transaction, validate_transaction_with_pools, ValidationError};

    // Internal helpers exposed for testing
    use super::super::conway::{calculate_deposits_and_refunds, conway_only_certificate_name};
    use super::super::phase1::extract_reward_credential;
    use super::super::scripts::{
        calculate_ref_script_tiered_fee, calculate_ref_script_tiered_fee_rational, cbor_uint_size,
        check_script_data_hash, compute_min_fee, compute_script_ref_hash, estimate_value_cbor_size,
        evaluate_native_script, script_ref_byte_size, MAX_REF_SCRIPT_SIZE_TIER_CAP,
    };

    use dugite_primitives::hash::Hash28;
    use dugite_primitives::time::SlotNo;
    use dugite_primitives::value::{AssetName, Lovelace};

    fn make_simple_utxo_set() -> (UtxoSet, TransactionInput) {
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        let output = TransactionOutput {
            address: crate::byron_fixture::address(),
            value: Value::lovelace(10_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        utxo_set.insert(input.clone(), output);
        (utxo_set, input)
    }

    fn make_simple_tx(input: TransactionInput, output_value: u64, fee: u64) -> Transaction {
        Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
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
                donation: None,
                sub_transactions: vec![],
                starting_account_balance_intervals: Vec::new(),
                required_top_level_guards: Vec::new(),
                account_balance_intervals: vec![],
                direct_deposits: ::std::collections::BTreeMap::new(),
                guards: Vec::new(),
            },
            witness_set: TransactionWitnessSet {
                vkey_witnesses: vec![crate::byron_fixture::witness(&Hash32::ZERO)],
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
    fn test_valid_transaction() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let tx = make_simple_tx(input, 9_800_000, 200_000);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_ok());
    }

    #[test]
    fn test_no_inputs() {
        let (utxo_set, _) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(
            TransactionInput {
                transaction_id: Hash32::ZERO,
                index: 0,
            },
            0,
            0,
        );
        tx.body.inputs.clear();
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::NoInputs)));
    }

    #[test]
    fn test_input_not_found() {
        let (utxo_set, _) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let missing_input = TransactionInput {
            transaction_id: Hash32::from_bytes([99u8; 32]),
            index: 0,
        };
        let tx = make_simple_tx(missing_input, 9_800_000, 200_000);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
    }

    #[test]
    fn test_value_not_conserved() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let tx = make_simple_tx(input, 10_000_000, 200_000);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
    }

    #[test]
    fn test_fee_too_small() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let tx = make_simple_tx(input, 9_999_900, 100);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
    }

    #[test]
    fn test_output_too_small() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let tx = make_simple_tx(input, 1000, 9_999_000);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
    }

    #[test]
    fn test_ttl_expired() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.ttl = Some(SlotNo(50));
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
    }

    #[test]
    fn test_not_yet_valid() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.validity_interval_start = Some(SlotNo(200));
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
    }

    #[test]
    fn test_tx_too_large() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let tx = make_simple_tx(input, 9_800_000, 200_000);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 20000, None);
        assert!(result.is_err());
    }

    // ---------------------------------------------------------------------------
    // Native script evaluation
    // ---------------------------------------------------------------------------

    #[test]
    fn test_native_script_pubkey_match() {
        let key = Hash32::from_bytes([1u8; 32]);
        let script = NativeScript::ScriptPubkey(key);
        let signers: HashSet<Hash32> = [key].into();
        assert!(evaluate_native_script(&script, &signers, None, None));
    }

    #[test]
    fn test_native_script_pubkey_no_match() {
        let key = Hash32::from_bytes([1u8; 32]);
        let other_key = Hash32::from_bytes([2u8; 32]);
        let script = NativeScript::ScriptPubkey(key);
        let signers: HashSet<Hash32> = [other_key].into();
        assert!(!evaluate_native_script(&script, &signers, None, None));
    }

    #[test]
    fn test_native_script_all() {
        let k1 = Hash32::from_bytes([1u8; 32]);
        let k2 = Hash32::from_bytes([2u8; 32]);
        let script = NativeScript::ScriptAll(vec![
            NativeScript::ScriptPubkey(k1),
            NativeScript::ScriptPubkey(k2),
        ]);
        let signers: HashSet<Hash32> = [k1, k2].into();
        assert!(evaluate_native_script(&script, &signers, None, None));
        let partial: HashSet<Hash32> = [k1].into();
        assert!(!evaluate_native_script(&script, &partial, None, None));
    }

    #[test]
    fn test_native_script_any() {
        let k1 = Hash32::from_bytes([1u8; 32]);
        let k2 = Hash32::from_bytes([2u8; 32]);
        let script = NativeScript::ScriptAny(vec![
            NativeScript::ScriptPubkey(k1),
            NativeScript::ScriptPubkey(k2),
        ]);
        let signers: HashSet<Hash32> = [k2].into();
        assert!(evaluate_native_script(&script, &signers, None, None));
        let empty: HashSet<Hash32> = HashSet::new();
        assert!(!evaluate_native_script(&script, &empty, None, None));
    }

    #[test]
    fn test_native_script_n_of_k() {
        let k1 = Hash32::from_bytes([1u8; 32]);
        let k2 = Hash32::from_bytes([2u8; 32]);
        let k3 = Hash32::from_bytes([3u8; 32]);
        let script = NativeScript::ScriptNOfK(
            2,
            vec![
                NativeScript::ScriptPubkey(k1),
                NativeScript::ScriptPubkey(k2),
                NativeScript::ScriptPubkey(k3),
            ],
        );
        let signers: HashSet<Hash32> = [k1, k3].into();
        assert!(evaluate_native_script(&script, &signers, None, None));
        let one: HashSet<Hash32> = [k1].into();
        assert!(!evaluate_native_script(&script, &one, None, None));
    }

    /// Issue #787: `InvalidBefore(lockStart)` is evaluated against the TX'S
    /// OWN `invalid_before` (validity_interval_start), never a current/
    /// application slot — succeeds iff `invalid_before = Some(s)` with
    /// `lockStart <= s`; `None` (unset) always fails.
    #[test]
    fn test_native_script_invalid_before() {
        let script = NativeScript::InvalidBefore(SlotNo(50));
        let signers: HashSet<Hash32> = HashSet::new();
        assert!(evaluate_native_script(
            &script,
            &signers,
            Some(SlotNo(50)),
            None
        ));
        assert!(evaluate_native_script(
            &script,
            &signers,
            Some(SlotNo(100)),
            None
        ));
        assert!(!evaluate_native_script(
            &script,
            &signers,
            Some(SlotNo(49)),
            None
        ));
        // Unset validity-interval-start ⇒ always false (Haskell `SNothing`).
        assert!(!evaluate_native_script(&script, &signers, None, None));
    }

    /// Issue #787: `InvalidHereafter(lockExp)` is evaluated against the
    /// TX'S OWN `invalid_hereafter` (ttl), never a current/application
    /// slot — succeeds iff `invalid_hereafter = Some(e)` with
    /// `e <= lockExp`; `None` (unset) always fails.
    #[test]
    fn test_native_script_invalid_hereafter() {
        let script = NativeScript::InvalidHereafter(SlotNo(100));
        let signers: HashSet<Hash32> = HashSet::new();
        assert!(evaluate_native_script(
            &script,
            &signers,
            None,
            Some(SlotNo(99))
        ));
        // Non-strict upper bound on the tx side: ttl == lockExp succeeds.
        assert!(evaluate_native_script(
            &script,
            &signers,
            None,
            Some(SlotNo(100))
        ));
        assert!(!evaluate_native_script(
            &script,
            &signers,
            None,
            Some(SlotNo(101))
        ));
        // Unset ttl ⇒ always false (Haskell `SNothing`).
        assert!(!evaluate_native_script(&script, &signers, None, None));
    }

    #[test]
    fn test_native_script_nested_timelock_multisig() {
        let k1 = Hash32::from_bytes([1u8; 32]);
        let script = NativeScript::ScriptAll(vec![
            NativeScript::ScriptPubkey(k1),
            NativeScript::InvalidBefore(SlotNo(50)),
            NativeScript::InvalidHereafter(SlotNo(200)),
        ]);
        let signers: HashSet<Hash32> = [k1].into();
        // tx interval [100, 150] ⊆ [50, 200] and k1 signs — passes.
        assert!(evaluate_native_script(
            &script,
            &signers,
            Some(SlotNo(100)),
            Some(SlotNo(150))
        ));
        // tx invalid_before(49) < lockStart(50) — fails.
        assert!(!evaluate_native_script(
            &script,
            &signers,
            Some(SlotNo(49)),
            Some(SlotNo(150))
        ));
        // tx invalid_hereafter(201) > lockExp(200) — fails.
        assert!(!evaluate_native_script(
            &script,
            &signers,
            Some(SlotNo(100)),
            Some(SlotNo(201))
        ));
        // Interval satisfied but k1 does not sign — fails.
        let empty: HashSet<Hash32> = HashSet::new();
        assert!(!evaluate_native_script(
            &script,
            &empty,
            Some(SlotNo(100)),
            Some(SlotNo(150))
        ));
    }

    // ---------------------------------------------------------------------------
    // Certificates: deposits and refunds
    // ---------------------------------------------------------------------------

    #[test]
    fn test_stake_registration_deposit() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let key_deposit = params.key_deposit.0;
        let mut tx = make_simple_tx(input, 10_000_000 - 200_000 - key_deposit, 200_000);
        tx.body.certificates.push(Certificate::StakeRegistration(
            dugite_primitives::credentials::Credential::VerificationKey(
                dugite_primitives::hash::Hash28::from_bytes([5u8; 28]),
            ),
        ));
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_ok());
    }

    #[test]
    fn test_stake_deregistration_refund() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let key_deposit = params.key_deposit.0;
        // Create a signing key to produce a valid witness.
        let sk = dugite_crypto::keys::PaymentSigningKey::from_bytes(&[5u8; 32]).unwrap();
        let vk = sk.verification_key();
        let cred_hash = vk.hash();
        let mut tx = make_simple_tx(input, 10_000_000 - 200_000 + key_deposit, 200_000);
        tx.body.certificates.push(Certificate::StakeDeregistration(
            dugite_primitives::credentials::Credential::VerificationKey(cred_hash),
        ));
        let sig = sk.sign(tx.hash.as_bytes());
        tx.witness_set.vkey_witnesses.push(VKeyWitness {
            vkey: vk.to_bytes().to_vec(),
            signature: sig,
        });
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_ok());
    }

    #[test]
    fn test_deposit_not_accounted_fails() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.certificates.push(Certificate::StakeRegistration(
            dugite_primitives::credentials::Credential::VerificationKey(
                dugite_primitives::hash::Hash28::from_bytes([5u8; 28]),
            ),
        ));
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
    }

    #[test]
    fn test_deposits_and_refunds_calculation() {
        let params = ProtocolParameters::mainnet_defaults();
        let cred = dugite_primitives::credentials::Credential::VerificationKey(
            dugite_primitives::hash::Hash28::from_bytes([5u8; 28]),
        );
        let certs = vec![
            Certificate::StakeRegistration(cred.clone()),
            Certificate::StakeRegistration(cred.clone()),
            Certificate::StakeDeregistration(cred),
        ];
        let (deposits, refunds) = calculate_deposits_and_refunds(&certs, &params, None, None);
        assert_eq!(deposits, params.key_deposit.0 * 2);
        assert_eq!(refunds, params.key_deposit.0);
    }

    /// Pre-Conway StakeDeregistration refund uses stored per-credential deposit
    /// when key_deposit has changed via governance.
    #[test]
    fn test_deposits_and_refunds_uses_stored_deposit() {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.key_deposit = Lovelace(3_000_000); // Current param
        let cred = dugite_primitives::credentials::Credential::VerificationKey(
            dugite_primitives::hash::Hash28::from_bytes([7u8; 28]),
        );
        let key = cred.to_typed_hash32();
        // Stored deposit was 2M when credential was registered
        let mut stored = imbl::HashMap::new();
        stored.insert(key, 2_000_000u64);
        let certs = vec![Certificate::StakeDeregistration(cred)];
        let (_, refunds) = calculate_deposits_and_refunds(&certs, &params, None, Some(&stored));
        // Should use stored 2M, not current 3M
        assert_eq!(refunds, 2_000_000);
    }

    /// Without stored deposits, pre-Conway StakeDeregistration falls back to current param.
    #[test]
    fn test_deposits_and_refunds_fallback_without_stored_deposit() {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.key_deposit = Lovelace(3_000_000);
        let cred = dugite_primitives::credentials::Credential::VerificationKey(
            dugite_primitives::hash::Hash28::from_bytes([8u8; 28]),
        );
        let certs = vec![Certificate::StakeDeregistration(cred)];
        let (_, refunds) = calculate_deposits_and_refunds(&certs, &params, None, None);
        // No stored deposit map → falls back to current key_deposit
        assert_eq!(refunds, 3_000_000);
    }

    // ---------------------------------------------------------------------------
    // Multi-asset
    // ---------------------------------------------------------------------------

    #[test]
    fn test_multi_asset_conservation_valid() {
        let policy = dugite_primitives::hash::Hash28::from_bytes([10u8; 28]);
        let asset = AssetName::new(b"Token".to_vec()).unwrap();
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        let mut input_value = Value::lovelace(10_000_000);
        input_value
            .multi_asset
            .entry(policy)
            .or_default()
            .insert(asset.clone(), 100);
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: input_value,
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let mut output_value = Value::lovelace(9_800_000);
        output_value
            .multi_asset
            .entry(policy)
            .or_default()
            .insert(asset, 100);
        let params = ProtocolParameters::mainnet_defaults();
        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: output_value,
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
                vkey_witnesses: vec![crate::byron_fixture::witness(&Hash32::ZERO)],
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
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_ok());
    }

    #[test]
    fn test_multi_asset_not_conserved() {
        let policy = dugite_primitives::hash::Hash28::from_bytes([10u8; 28]);
        let asset = AssetName::new(b"Token".to_vec()).unwrap();
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        let mut input_value = Value::lovelace(10_000_000);
        input_value
            .multi_asset
            .entry(policy)
            .or_default()
            .insert(asset.clone(), 100);
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: input_value,
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let mut output_value = Value::lovelace(9_800_000);
        output_value
            .multi_asset
            .entry(policy)
            .or_default()
            .insert(asset, 200);
        let params = ProtocolParameters::mainnet_defaults();
        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: output_value,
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
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        // ONE failure carrying both whole `Value`s, tokens included
        // (`ValueNotConservedUTxO (Mismatch RelEQ Value)`): 100 tokens consumed, 200 produced.
        let carried: Vec<_> = errors
            .iter()
            .filter_map(|e| match e {
                ValidationError::ValueNotConserved {
                    consumed, produced, ..
                } => Some((consumed.clone(), produced.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(carried.len(), 1, "{errors:?}");
        let qty = |v: &dugite_primitives::value::WideValue| {
            v.multi_asset
                .values()
                .flat_map(|a| a.values())
                .sum::<u128>()
        };
        assert_eq!((qty(&carried[0].0), qty(&carried[0].1)), (100, 200));
        assert_eq!(carried[0].0.coin, 10_000_000);
        assert_eq!(carried[0].1.coin, 10_000_000);
    }

    #[test]
    fn test_multi_asset_with_minting() {
        let script = NativeScript::ScriptAll(vec![]);
        let script_cbor = dugite_serialization::encode_native_script(&script);
        let mut tagged = vec![0x00];
        tagged.extend_from_slice(&script_cbor);
        let policy = dugite_primitives::hash::blake2b_224(&tagged);
        let asset = AssetName::new(b"Token".to_vec()).unwrap();
        let (utxo_set, input) = make_simple_utxo_set();
        let mut output_value = Value::lovelace(9_800_000);
        output_value
            .multi_asset
            .entry(policy)
            .or_default()
            .insert(asset.clone(), 50);
        let mut mint: BTreeMap<dugite_primitives::hash::PolicyId, BTreeMap<AssetName, i64>> =
            BTreeMap::new();
        mint.entry(policy).or_default().insert(asset, 50);
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.outputs[0].value = output_value;
        tx.body.mint = mint;
        tx.witness_set.native_scripts.push(script);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_ok());
    }

    #[test]
    fn test_multi_asset_burning() {
        let script = NativeScript::ScriptAll(vec![]);
        let script_cbor = dugite_serialization::encode_native_script(&script);
        let mut tagged = vec![0x00];
        tagged.extend_from_slice(&script_cbor);
        let policy = dugite_primitives::hash::blake2b_224(&tagged);
        let asset = AssetName::new(b"Token".to_vec()).unwrap();
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        let mut input_value = Value::lovelace(10_000_000);
        input_value
            .multi_asset
            .entry(policy)
            .or_default()
            .insert(asset.clone(), 100);
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: input_value,
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let mut output_value = Value::lovelace(9_800_000);
        output_value
            .multi_asset
            .entry(policy)
            .or_default()
            .insert(asset.clone(), 70);
        let mut mint: BTreeMap<dugite_primitives::hash::PolicyId, BTreeMap<AssetName, i64>> =
            BTreeMap::new();
        mint.entry(policy).or_default().insert(asset, -30);
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.outputs[0].value = output_value;
        tx.body.mint = mint;
        tx.witness_set.native_scripts.push(script);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_ok());
    }

    #[test]
    fn test_minting_without_script_rejected() {
        let policy = dugite_primitives::hash::Hash28::from_bytes([10u8; 28]);
        let asset = AssetName::new(b"Token".to_vec()).unwrap();
        let (utxo_set, input) = make_simple_utxo_set();
        let mut output_value = Value::lovelace(9_800_000);
        output_value
            .multi_asset
            .entry(policy)
            .or_default()
            .insert(asset.clone(), 50);
        let mut mint: BTreeMap<dugite_primitives::hash::PolicyId, BTreeMap<AssetName, i64>> =
            BTreeMap::new();
        mint.entry(policy).or_default().insert(asset, 50);
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.outputs[0].value = output_value;
        tx.body.mint = mint;
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors.iter().any(
            |e| matches!(e, ValidationError::MissingScriptWitness(h) if *h == policy.to_hex())
        ));
    }

    // ---------------------------------------------------------------------------
    // Collateral helpers
    // ---------------------------------------------------------------------------

    fn make_plutus_tx_with_collateral(
        input: TransactionInput,
        output_value: u64,
        fee: u64,
        collateral: Vec<TransactionInput>,
    ) -> Transaction {
        let mut tx = make_simple_tx(input, output_value, fee);
        tx.body.collateral = collateral;
        tx.witness_set.redeemers.push(Redeemer {
            tag: RedeemerTag::Spend,
            index: 0,
            data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
            ex_units: ExUnits {
                mem: 100,
                steps: 100,
            },
        });
        tx.witness_set.plutus_v2_scripts.push(vec![0x01]);
        let params = ProtocolParameters::mainnet_defaults();
        let computed_hash = dugite_serialization::compute_script_data_hash(
            &tx.witness_set.redeemers,
            &tx.witness_set.plutus_data,
            &params.cost_models,
            !tx.witness_set.plutus_v1_scripts.is_empty(),
            !tx.witness_set.plutus_v2_scripts.is_empty(),
            !tx.witness_set.plutus_v3_scripts.is_empty(),
            None,
            None,
            params.protocol_version_major >= 9,
        );
        tx.body.script_data_hash = Some(computed_hash);
        tx
    }

    /// `feesOK` runs the collateral group only `unless (null redeemers)`
    /// (`Alonzo/Rules/Utxo.hs:313-314`, `Babbage/Rules/Utxo.hs:208-209`, cardano-ledger
    /// 95b369053f). A Plutus script in the witness set with NO redeemer therefore gets no
    /// collateral failure (the transaction is refused for the script, not for collateral);
    /// the same transaction WITH a redeemer and no collateral inputs does.
    #[test]
    fn collateral_group_runs_on_redeemers_not_on_a_plutus_script_alone() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();

        let mut tx = make_simple_tx(input.clone(), 9_800_000, 200_000);
        tx.witness_set.plutus_v2_scripts.push(vec![0x01]);
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .expect_err("an unneeded Plutus script is refused");
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::ExtraneousScriptWitness { .. })),
            "refused for the extraneous script: {errors:?}"
        );
        assert!(
            !errors.iter().any(|e| matches!(
                e,
                ValidationError::NoCollateralInputs
                    | ValidationError::InsufficientCollateral { .. }
            )),
            "no collateral failure without a redeemer: {errors:?}"
        );

        let tx = make_plutus_tx_with_collateral(input, 9_800_000, 200_000, vec![]);
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .expect_err("no collateral inputs");
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::NoCollateralInputs)),
            "a redeemer brings the collateral group: {errors:?}"
        );
    }

    #[test]
    fn phase2_basis_invalidates_on_a_pv_or_cost_model_change_only() {
        use super::super::Phase2Basis;
        let params = ProtocolParameters::mainnet_defaults();
        let basis = Phase2Basis::of(&params);
        assert!(
            basis.invalidates(None),
            "no recorded basis fails CLOSED: the admission-time evaluation cannot be trusted"
        );
        assert!(!basis.invalidates(Some(&basis.clone())), "unchanged");

        let mut next = params.clone();
        next.protocol_version_major += 1;
        assert!(
            Phase2Basis::of(&next).invalidates(Some(&basis)),
            "PV change"
        );

        let mut next = params.clone();
        next.cost_models.plutus_v3 = Some(vec![1, 2, 3]);
        assert!(
            Phase2Basis::of(&next).invalidates(Some(&basis)),
            "cost-model change"
        );
    }

    #[test]
    fn test_plutus_collateral_valid() {
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let col_input = TransactionInput {
            transaction_id: Hash32::from_bytes([2u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            col_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let params = ProtocolParameters::mainnet_defaults();
        let tx = make_plutus_tx_with_collateral(input, 9_800_000, 200_000, vec![col_input]);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        if let Err(errors) = &result {
            assert!(
                !errors.iter().any(|e| matches!(
                    e,
                    ValidationError::InsufficientCollateral { .. }
                        | ValidationError::TooManyCollateralInputs { .. }
                        | ValidationError::CollateralHasTokens(_)
                        | ValidationError::CollateralMismatch { .. }
                )),
                "No collateral errors expected, got: {errors:?}"
            );
        }
    }

    #[test]
    fn test_plutus_collateral_not_found() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let missing_col = TransactionInput {
            transaction_id: Hash32::from_bytes([99u8; 32]),
            index: 0,
        };
        let tx = make_plutus_tx_with_collateral(input, 9_800_000, 200_000, vec![missing_col]);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::BadInputsUTxO(_))));
    }

    /// Haskell's bad-inputs check covers `spendInputs ∪ collInputs ∪ refInputs`
    /// with no condition on scripts, redeemers or `isValid`. A transaction with
    /// NO Plutus content that names an absent collateral input must be rejected.
    #[test]
    fn test_non_plutus_missing_collateral_is_rejected() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let missing_col = TransactionInput {
            transaction_id: Hash32::from_bytes([0x44u8; 32]),
            index: 0,
        };
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        assert!(!crate::validation::scripts::has_plutus_scripts(&tx));
        tx.body.collateral = vec![missing_col];
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .expect_err("a missing collateral input must be rejected");
        assert_eq!(
            bad_inputs(&errors),
            vec![vec![tx.body.collateral[0].clone()]],
            "exactly one BadInputsUTxO naming the collateral input, got {errors:?}"
        );
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::ValueNotConserved { .. })),
            "a missing COLLATERAL input is not a missing spend input: the conserved value still balances"
        );
    }

    /// Every `BadInputsUTxO` in `errors`, each as its member list.
    fn bad_inputs(errors: &[ValidationError]) -> Vec<Vec<TransactionInput>> {
        errors
            .iter()
            .filter_map(|e| match e {
                ValidationError::BadInputsUTxO(inputs) => Some(inputs.clone()),
                _ => None,
            })
            .collect()
    }

    fn txin_at(byte: u8, index: u32) -> TransactionInput {
        TransactionInput {
            transaction_id: Hash32::from_bytes([byte; 32]),
            index,
        }
    }

    /// Haskell reports ONE `BadInputsUTxO` holding the whole `Set TxIn`
    /// (`Shelley/Rules/Utxo.hs:468-476` `failureOnNonEmptySet`), not one failure
    /// per missing input. The members come out in `Set TxIn` order (TxId bytes,
    /// then index) whatever order the body listed them in.
    #[test]
    fn test_several_missing_spend_inputs_are_one_sorted_bad_inputs_set() {
        let (utxo_set, present) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(present, 9_800_000, 200_000);
        tx.body.inputs = vec![
            txin_at(0x90, 1),
            tx.body.inputs[0].clone(),
            txin_at(0x20, 7),
            txin_at(0x90, 0),
        ];
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert_eq!(
            bad_inputs(&errors),
            vec![vec![txin_at(0x20, 7), txin_at(0x90, 0), txin_at(0x90, 1)]],
            "one failure carrying every missing spend input, sorted: {errors:?}"
        );
    }

    /// A missing REFERENCE input is part of the same `Set TxIn`
    /// (`Babbage/TxBody.hs:230-235` `allInputsTxBodyF`), not a separate generic
    /// failure.
    #[test]
    fn test_missing_reference_input_is_bad_inputs() {
        let (utxo_set, present) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(present, 9_800_000, 200_000);
        tx.body.reference_inputs = vec![txin_at(0x66, 2)];
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert_eq!(
            bad_inputs(&errors),
            vec![vec![txin_at(0x66, 2)]],
            "got {errors:?}"
        );
        assert_eq!(errors.len(), 1, "nothing else is reported: {errors:?}");
    }

    /// A missing reference input must not hide the multi-asset conservation
    /// failure: Haskell reports `BadInputsUTxO` AND `ValueNotConserved` together
    /// (neither short-circuits), and dugite raised the reference-input failure
    /// AFTER Rule 3b before it joined the shared bad-inputs set.
    #[test]
    fn test_missing_reference_input_does_not_hide_multi_asset_imbalance() {
        let (utxo_set, present) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(present, 9_800_000, 200_000);
        tx.body.reference_inputs = vec![txin_at(0x66, 0)];
        tx.body.mint.insert(
            Hash28::from_bytes([10u8; 28]),
            BTreeMap::from([(AssetName::new(b"Token".to_vec()).unwrap(), 5i64)]),
        );
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert_eq!(bad_inputs(&errors).len(), 1, "{errors:?}");
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::ValueNotConserved { .. })),
            "MultiAssetNotConserved must still be reported: {errors:?}"
        );
    }

    /// An input that is both spent and named as collateral is ONE member of the
    /// set, not two failures; spend, collateral and reference members merge into
    /// the one failure.
    #[test]
    fn test_input_both_spent_and_collateral_is_listed_once() {
        let (utxo_set, present) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let both = txin_at(0x50, 0);
        let mut tx = make_simple_tx(present, 9_800_000, 200_000);
        tx.body.inputs.push(both.clone());
        tx.body.collateral = vec![both.clone(), txin_at(0x30, 0)];
        tx.body.reference_inputs = vec![txin_at(0x40, 0)];
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert_eq!(
            bad_inputs(&errors),
            vec![vec![txin_at(0x30, 0), txin_at(0x40, 0), both]],
            "got {errors:?}"
        );
    }

    /// No missing input of any kind suppresses the value-conservation check, and
    /// `BadInputsUTxO` precedes `ValueNotConserved` in the accumulated list. A
    /// missing SPEND input counts for nothing in `consumed`: Haskell sums
    /// `txInsFilter utxo inputs` (cardano-ledger 8af7a3a915 `Mary/UTxO.hs:72-81`),
    /// and cardano-node 11.2.4 reports both failures.
    #[test]
    fn test_value_is_balanced_over_the_inputs_that_exist() {
        let (utxo_set, present) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();

        // Unbalanced (outputs + fee < input) and a missing REFERENCE input: both fire.
        let mut tx = make_simple_tx(present.clone(), 1_000_000, 200_000);
        tx.body.reference_inputs = vec![txin_at(0x66, 0)];
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        let bad = errors
            .iter()
            .position(|e| matches!(e, ValidationError::BadInputsUTxO(_)))
            .expect("BadInputsUTxO");
        let cons = errors
            .iter()
            .position(|e| matches!(e, ValidationError::ValueNotConserved { .. }))
            .expect("a missing reference input does not suppress ValueNotConserved");
        assert!(
            bad < cons,
            "BadInputsUTxO precedes ValueNotConserved: {errors:?}"
        );

        // A missing SPEND input next to the 10 ada one: 10 ada consumed, 15 produced.
        let mut tx = make_simple_tx(present.clone(), 14_800_000, 200_000);
        tx.body.inputs.push(txin_at(0x66, 0));
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert_eq!(bad_inputs(&errors), vec![vec![txin_at(0x66, 0)]]);
        let position = |wanted: fn(&ValidationError) -> bool| errors.iter().position(wanted);
        let bad = position(|e| matches!(e, ValidationError::BadInputsUTxO(_)));
        let cons = position(|e| matches!(e, ValidationError::ValueNotConserved { .. }));
        assert!(cons.is_some() && bad < cons, "{errors:?}");
        for e in &errors {
            if let ValidationError::ValueNotConserved {
                consumed, produced, ..
            } = e
            {
                assert_eq!((consumed.coin, produced.coin), (10_000_000, 15_000_000));
            }
        }

        // What the inputs that exist hold is what the tx produces: no second failure.
        let mut tx = make_simple_tx(present, 9_800_000, 200_000);
        tx.body.inputs.push(txin_at(0x66, 0));
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::ValueNotConserved { .. })),
            "{errors:?}"
        );
    }

    /// A transaction without any input is told what it lacks too, and one failure holds the coin
    /// and the tokens: `validateInputSetEmptyUTxO` and `validateValueNotConservedUTxO` are a
    /// `runTest` each (cardano-ledger 12.0.1 `Babbage/Rules/Utxo.hs` L372-385,
    /// `Dijkstra/Rules/Utxo.hs` L366-400, where the second is asked with `isValid` only).
    #[test]
    fn value_is_balanced_over_no_input_as_well() {
        use dugite_primitives::era::Era;
        let (utxo_set, present) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let policy = Hash28::from_bytes([10u8; 28]);
        let token = AssetName::new(b"Token".to_vec()).unwrap();
        let of_token = |n: u128| BTreeMap::from([(policy, BTreeMap::from([(token.clone(), n)]))]);
        let judged = |tx: &Transaction| {
            let errors = validate_transaction(tx, &utxo_set, &params, 100, 300, None).unwrap_err();
            let balance: Vec<_> = errors
                .iter()
                .filter_map(|e| match e {
                    ValidationError::ValueNotConserved {
                        consumed, produced, ..
                    } => Some((consumed.clone(), produced.clone())),
                    _ => None,
                })
                .collect();
            let no_inputs = errors
                .iter()
                .any(|e| matches!(e, ValidationError::NoInputs));
            (no_inputs, balance)
        };
        for era in [Era::Conway, Era::Dijkstra] {
            let mut tx = make_simple_tx(present.clone(), 9_800_000, 200_000);
            tx.era = era;
            let minted = BTreeMap::from([(token.clone(), 5i64)]);
            tx.body.mint.insert(policy, minted);
            let (no_inputs, balance) = judged(&tx);
            assert!(!no_inputs);
            assert_eq!(balance.len(), 1, "{era:?}: one for coin and tokens");
            assert_eq!(
                (balance[0].0.coin, balance[0].1.coin),
                (10_000_000, 10_000_000)
            );
            assert_eq!(balance[0].0.multi_asset, of_token(5), "{era:?}");
            assert!(balance[0].1.multi_asset.is_empty());

            tx.body.inputs.clear();
            tx.body.mint = BTreeMap::from([(policy, BTreeMap::from([(token.clone(), -7i64)]))]);
            let (no_inputs, balance) = judged(&tx);
            assert!(no_inputs);
            assert_eq!(balance.len(), 1, "{era:?}: also without inputs");
            assert_eq!((balance[0].0.coin, balance[0].1.coin), (0, 10_000_000));
            assert!(balance[0].0.multi_asset.is_empty());
            assert_eq!(balance[0].1.multi_asset, of_token(7), "{era:?}");

            tx.is_valid = false;
            let asked = era == Era::Conway;
            assert_eq!(judged(&tx).1.len(), usize::from(asked), "{era:?}");
        }
    }

    /// Dijkstra asks for the time of the end of the interval when there are redeemers, and Conway's
    /// rule cannot fail. The first slot without a time is the horizon itself.
    #[test]
    fn the_end_of_an_interval_past_the_forecast_is_told_in_dijkstra() {
        use dugite_primitives::era::Era;
        use dugite_primitives::transaction::{ExUnits, PlutusData, Redeemer, RedeemerTag};
        let (utxo_set, present) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let slots = crate::plutus::SlotConfig::preview().with_safe_zone_horizon(400);
        let told = |era, end: Option<u64>, redeemers: usize| {
            let mut tx = make_simple_tx(present.clone(), 9_800_000, 200_000);
            tx.era = era;
            tx.body.ttl = end.map(SlotNo);
            tx.witness_set.redeemers = (0..redeemers as u32)
                .map(|index| Redeemer {
                    tag: RedeemerTag::Spend,
                    index,
                    data: PlutusData::Integer(0.into()),
                    ex_units: ExUnits { mem: 1, steps: 1 },
                })
                .collect();
            let verdict = validate_transaction(&tx, &utxo_set, &params, 100, 300, Some(&slots));
            let errors = verdict.err().unwrap_or_default();
            let of_the_forecast = errors.iter().filter_map(|e| match e {
                ValidationError::OutsideForecast { slot } => Some(*slot),
                _ => None,
            });
            of_the_forecast.collect::<Vec<_>>()
        };
        assert_eq!(told(Era::Dijkstra, Some(400), 1), [400]);
        assert!(told(Era::Dijkstra, Some(399), 1).is_empty());
        assert!(told(Era::Dijkstra, Some(400), 0).is_empty());
        assert!(told(Era::Dijkstra, None, 1).is_empty());
        assert!(told(Era::Conway, Some(400), 1).is_empty());
    }

    /// The same shape with the collateral input present is not flagged for it.
    #[test]
    fn test_non_plutus_present_collateral_is_not_flagged() {
        let (mut utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let col = TransactionInput {
            transaction_id: Hash32::from_bytes([0x44u8; 32]),
            index: 0,
        };
        let out = utxo_set.lookup(&input).unwrap();
        utxo_set.insert(col.clone(), out);
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.collateral = vec![col];
        if let Err(errors) = validate_transaction(&tx, &utxo_set, &params, 100, 300, None) {
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::BadInputsUTxO(_))),
                "present collateral must not be flagged: {errors:?}"
            );
        }
    }

    #[test]
    fn test_plutus_collateral_has_tokens() {
        let policy = dugite_primitives::hash::Hash28::from_bytes([10u8; 28]);
        let asset = AssetName::new(b"Token".to_vec()).unwrap();
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let col_input = TransactionInput {
            transaction_id: Hash32::from_bytes([2u8; 32]),
            index: 0,
        };
        let mut col_value = Value::lovelace(5_000_000);
        col_value
            .multi_asset
            .entry(policy)
            .or_default()
            .insert(asset, 100);
        utxo_set.insert(
            col_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: col_value,
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let params = ProtocolParameters::mainnet_defaults();
        let tx = make_plutus_tx_with_collateral(input, 9_800_000, 200_000, vec![col_input]);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::CollateralHasTokens(_))));
    }

    #[test]
    fn test_plutus_too_many_collateral_inputs() {
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let mut collateral = Vec::new();
        for i in 2..=5u8 {
            let col = TransactionInput {
                transaction_id: Hash32::from_bytes([i; 32]),
                index: 0,
            };
            utxo_set.insert(
                col.clone(),
                TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(1_000_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                },
            );
            collateral.push(col);
        }
        let params = ProtocolParameters::mainnet_defaults();
        let tx = make_plutus_tx_with_collateral(input, 9_800_000, 200_000, collateral);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::TooManyCollateralInputs { .. })));
    }

    #[test]
    fn test_plutus_ex_units_exceeded() {
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let col_input = TransactionInput {
            transaction_id: Hash32::from_bytes([2u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            col_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_plutus_tx_with_collateral(input, 9_800_000, 200_000, vec![col_input]);
        tx.witness_set.redeemers[0].ex_units = ExUnits {
            mem: u64::MAX,
            steps: u64::MAX,
        };
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::ExUnitsExceeded { .. })));
    }

    // ---------------------------------------------------------------------------
    // Reference inputs
    // ---------------------------------------------------------------------------

    #[test]
    fn test_reference_input_valid() {
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let ref_input = TransactionInput {
            transaction_id: Hash32::from_bytes([2u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            ref_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.reference_inputs = vec![ref_input];
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_ok());
    }

    #[test]
    fn test_reference_input_not_found() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let missing_ref = TransactionInput {
            transaction_id: Hash32::from_bytes([99u8; 32]),
            index: 0,
        };
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.reference_inputs = vec![missing_ref];
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::BadInputsUTxO(_))));
    }

    #[test]
    fn test_reference_input_overlaps_input() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input.clone(), 9_800_000, 200_000);
        tx.body.reference_inputs = vec![input];
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::ReferenceInputOverlapsInput(_))));
    }

    #[test]
    fn test_required_signer_missing() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.required_signers = vec![Hash32::from_bytes([0xAA; 32])];
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::MissingRequiredSigner(_))));
    }

    #[test]
    fn test_duplicate_input() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input.clone(), 9_800_000, 200_000);
        tx.body.inputs.push(input);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::DuplicateInput(_))));
    }

    #[test]
    fn test_native_script_validation_in_tx() {
        use dugite_primitives::address::EnterpriseAddress;
        use dugite_primitives::credentials::Credential;

        // Create a native script that requires a signer not present in witnesses
        let required_key = Hash32::from_bytes([0xBB; 32]);
        let script = NativeScript::ScriptPubkey(required_key);

        // Compute the script hash so we can create a script-locked input
        let script_cbor = dugite_serialization::encode_native_script(&script);
        let mut tagged = vec![0x00];
        tagged.extend_from_slice(&script_cbor);
        let script_hash = dugite_primitives::hash::blake2b_224(&tagged);

        // Create a UTxO set with a script-locked input (so the script is "needed")
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: dugite_primitives::network::NetworkId::Testnet,
                    payment: Credential::Script(script_hash),
                }),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.witness_set.native_scripts.push(script);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::NativeScriptFailed { .. })));
    }

    #[test]
    fn test_native_script_timelock_in_tx() {
        use dugite_primitives::address::EnterpriseAddress;
        use dugite_primitives::credentials::Credential;

        // Create a timelock native script
        let script = NativeScript::InvalidBefore(SlotNo(200));

        // Compute the script hash so we can create a script-locked input
        let script_cbor = dugite_serialization::encode_native_script(&script);
        let mut tagged = vec![0x00];
        tagged.extend_from_slice(&script_cbor);
        let script_hash = dugite_primitives::hash::blake2b_224(&tagged);

        // Create a UTxO set with a script-locked input (so the script is "needed")
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: dugite_primitives::network::NetworkId::Testnet,
                    payment: Credential::Script(script_hash),
                }),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.witness_set.native_scripts.push(script);

        // Issue #787: timelocks are evaluated against the TX'S OWN
        // ValidityInterval (`body.validity_interval_start`), never the
        // `current_slot` argument passed to `validate_transaction`.
        //
        // Unset validity_interval_start ⇒ `InvalidBefore` always evaluates
        // to False (Haskell `SNothing`), regardless of current_slot.
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let result = validate_transaction(&tx, &utxo_set, &params, 200, 300, None);
        assert!(
            result.is_err(),
            "unset validity_interval_start must still fail InvalidBefore(200) \
             even when current_slot (200) would have satisfied the old buggy check"
        );

        // Setting the tx's own validity_interval_start to 200 satisfies
        // InvalidBefore(200) (200 <= 200). `current_slot` only needs to
        // clear the UNRELATED Rule 8 floor (`current_slot >= start`) — a
        // current_slot far above 200 still passes Rule 13, demonstrating
        // that the native-script timelock itself no longer depends on
        // `current_slot` beyond that separate rule.
        tx.body.validity_interval_start = Some(SlotNo(200));
        let result = validate_transaction(&tx, &utxo_set, &params, 5_000_000, 300, None);
        assert!(
            result.is_ok(),
            "tx validity_interval_start(200) must satisfy InvalidBefore(200) \
             regardless of current_slot (5_000_000); got {result:?}"
        );

        // A tx bound that does NOT satisfy the lock (e.g. 199 < 200) fails,
        // even at a high current_slot.
        tx.body.validity_interval_start = Some(SlotNo(199));
        let result = validate_transaction(&tx, &utxo_set, &params, 1_000_000, 300, None);
        assert!(
            result.is_err(),
            "tx validity_interval_start(199) must NOT satisfy InvalidBefore(200); got {result:?}"
        );
    }

    #[test]
    fn test_witness_signature_verification() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.witness_set.vkey_witnesses.push(VKeyWitness {
            vkey: vec![1u8; 32],
            signature: vec![0u8; 64],
        });
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors.iter().any(|e| matches!(
            e,
            ValidationError::InvalidWitnessSignature(_) | ValidationError::InvalidWitnessKey { .. }
        )));
    }

    #[test]
    fn test_collateral_return_reduces_effective_collateral() {
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let col_input = TransactionInput {
            transaction_id: Hash32::from_bytes([2u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            col_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_plutus_tx_with_collateral(input, 9_800_000, 200_000, vec![col_input]);
        tx.body.collateral_return = Some(TransactionOutput {
            address: crate::byron_fixture::address(),
            value: Value::lovelace(4_700_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        });
        tx.body.total_collateral = Some(Lovelace(300_000));
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        if let Err(errors) = &result {
            assert!(
                !errors.iter().any(|e| matches!(
                    e,
                    ValidationError::InsufficientCollateral { .. }
                        | ValidationError::TooManyCollateralInputs { .. }
                        | ValidationError::CollateralHasTokens(_)
                        | ValidationError::CollateralMismatch { .. }
                )),
                "No collateral errors expected, got: {errors:?}"
            );
        }
    }

    #[test]
    fn test_collateral_return_mismatch_total() {
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let col_input = TransactionInput {
            transaction_id: Hash32::from_bytes([2u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            col_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_plutus_tx_with_collateral(input, 9_800_000, 200_000, vec![col_input]);
        tx.body.collateral_return = Some(TransactionOutput {
            address: crate::byron_fixture::address(),
            value: Value::lovelace(4_700_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        });
        tx.body.total_collateral = Some(Lovelace(500_000)); // wrong
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::CollateralMismatch { .. })));
    }

    #[test]
    fn test_reference_script_minting_validation() {
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let pubkey_hash = Hash32::from_bytes([42u8; 32]);
        let native_script = NativeScript::ScriptPubkey(pubkey_hash);
        let script_hash = compute_script_ref_hash(&ScriptRef::native(native_script.clone()));
        let ref_input = TransactionInput {
            transaction_id: Hash32::from_bytes([3u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            ref_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(2_000_000),
                datum: OutputDatum::None,
                script_ref: Some(ScriptRef::native(native_script)),
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let asset = AssetName(b"Token".to_vec());
        let mut mint: BTreeMap<dugite_primitives::hash::PolicyId, BTreeMap<AssetName, i64>> =
            BTreeMap::new();
        mint.entry(script_hash)
            .or_default()
            .insert(asset.clone(), 10);
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.mint = mint;
        tx.body.reference_inputs.push(ref_input);
        tx.body.outputs[0]
            .value
            .multi_asset
            .entry(script_hash)
            .or_default()
            .insert(asset, 10);
        let params = ProtocolParameters::mainnet_defaults();
        // The reference script SATISFIES the policy-presence check (no
        // missing-script error), but it is a native script that
        // must still be EVALUATED: `ScriptPubkey` of a key that never signed
        // fails, so Haskell answers `ScriptWitnessNotValidatingUTXOW {h}`. This
        // test used to assert `is_ok()`, which pinned a false accept.
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert_eq!(errors.len(), 1, "only the native failure: {errors:?}");
        assert!(
            matches!(&errors[0], ValidationError::NativeScriptFailed { hashes }
                if *hashes == vec![script_hash.to_hex()]),
            "{errors:?}"
        );
    }

    // ---------------------------------------------------------------------------
    // Issue #155: minting policy satisfied by script_ref on a spending input
    //
    // Haskell's `scriptsProvided` collects script_refs from BOTH spending inputs
    // and reference inputs.  Our original Rule 3c and collect_available_script_hashes
    // only scanned reference_inputs, causing false missing-script rejections.
    // ---------------------------------------------------------------------------

    #[test]
    fn test_minting_policy_satisfied_by_spending_input_script_ref() {
        // Scenario: the spending input's UTxO itself carries a script_ref whose hash
        // matches the minting policy.  No reference_inputs are needed.
        let native_script = NativeScript::ScriptAll(vec![]);
        let script_hash = compute_script_ref_hash(&ScriptRef::native(native_script.clone()));

        let mut utxo_set = UtxoSet::new();
        // Spending input carries the script_ref
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                // script_ref on the spending input — the fix makes this count
                script_ref: Some(ScriptRef::native(native_script.clone())),
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let asset = AssetName(b"Coin".to_vec());
        let mut mint: BTreeMap<dugite_primitives::hash::PolicyId, BTreeMap<AssetName, i64>> =
            BTreeMap::new();
        mint.entry(script_hash)
            .or_default()
            .insert(asset.clone(), 100);

        let mut output_value = Value::lovelace(9_800_000);
        output_value
            .multi_asset
            .entry(script_hash)
            .or_default()
            .insert(asset, 100);

        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.mint = mint;
        tx.body.outputs[0].value = output_value;
        // No reference_inputs; the script comes from the spending input's UTxO

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(
            result.is_ok(),
            "Minting policy satisfied via spending-input script_ref should be accepted: {result:?}"
        );
    }

    #[test]
    fn test_minting_policy_spending_input_script_ref_wrong_hash_fails() {
        // Script_ref on the spending input does NOT match the minting policy hash.
        // The policy is still a missing script.
        let native_script = NativeScript::ScriptAll(vec![]);
        let wrong_policy = Hash28::from_bytes([0xde; 28]); // not the script's hash

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: Some(ScriptRef::native(native_script)),
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let asset = AssetName(b"Coin".to_vec());
        let mut mint: BTreeMap<dugite_primitives::hash::PolicyId, BTreeMap<AssetName, i64>> =
            BTreeMap::new();
        mint.entry(wrong_policy)
            .or_default()
            .insert(asset.clone(), 100);
        let mut output_value = Value::lovelace(9_800_000);
        output_value
            .multi_asset
            .entry(wrong_policy)
            .or_default()
            .insert(asset, 100);

        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.mint = mint;
        tx.body.outputs[0].value = output_value;

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(
            errors.iter().any(
                |e| matches!(e, ValidationError::MissingScriptWitness(h) if *h == wrong_policy.to_hex())
            ),
            "a script_ref with another hash does not provide the policy: {errors:?}"
        );
    }

    #[test]
    fn test_witness_completeness_script_input_satisfied_by_spending_input_script_ref() {
        // Rule 9b: a script-locked input's script can be satisfied by a script_ref
        // on another spending input (not just reference inputs).
        use dugite_primitives::address::EnterpriseAddress;
        use dugite_primitives::credentials::Credential;

        let native_script = NativeScript::ScriptAll(vec![]);
        let script_hash = compute_script_ref_hash(&ScriptRef::native(native_script.clone()));

        let mut utxo_set = UtxoSet::new();

        // Input 0: carries the script_ref (the "provider" input)
        let provider_input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            provider_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(1_000_000),
                datum: OutputDatum::None,
                script_ref: Some(ScriptRef::native(native_script)),
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Input 1: locked by the script whose hash is script_hash
        let script_input = TransactionInput {
            transaction_id: Hash32::from_bytes([2u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            script_input.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: dugite_primitives::network::NetworkId::Testnet,
                    payment: Credential::Script(script_hash),
                }),
                value: Value::lovelace(9_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(provider_input.clone(), 9_800_000, 200_000);
        // Spend both inputs together
        tx.body.inputs.push(script_input);
        // Recalculate value conservation: 1_000_000 + 9_000_000 = 10_000_000
        tx.body.outputs[0].value = Value::lovelace(9_800_000);
        // No explicit scripts in the witness_set — only the spending input's script_ref

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        // After the fix, Rule 9b finds the script via the spending input's script_ref.
        match result {
            Ok(()) => {}
            Err(ref errors) => {
                assert!(
                    !errors.iter().any(|e| matches!(e, ValidationError::MissingScriptWitness(_))),
                    "Script witness should be satisfied via spending-input script_ref, got: {errors:?}"
                );
            }
        }
    }

    #[test]
    fn test_compute_script_ref_hash_plutus_v2() {
        let script_bytes = vec![0x01, 0x02, 0x03, 0x04];
        let hash = compute_script_ref_hash(&ScriptRef::PlutusV2(script_bytes.clone()));
        let mut tagged = vec![0x02];
        tagged.extend_from_slice(&script_bytes);
        let expected = dugite_primitives::hash::blake2b_224(&tagged);
        assert_eq!(hash, expected);
    }

    #[test]
    fn test_ref_script_tiered_fee_calculation() {
        assert_eq!(calculate_ref_script_tiered_fee(15, 1000), 15_000);
        assert_eq!(calculate_ref_script_tiered_fee(15, 25_600), 384_000);
        let fee = calculate_ref_script_tiered_fee(15, 26_600);
        assert_eq!(fee, 384_000 + 18_000);
        assert_eq!(calculate_ref_script_tiered_fee(15, 0), 0);
        assert_eq!(
            calculate_ref_script_tiered_fee(15, 25_600 * 3),
            1_397_760,
            "3 tiers must use exact rational arithmetic (21.6 not 21)"
        );
    }

    #[test]
    fn test_script_ref_byte_size() {
        let v2_script = ScriptRef::PlutusV2(vec![0u8; 500]);
        assert_eq!(script_ref_byte_size(&v2_script), 500);
        let v3_script = ScriptRef::PlutusV3(vec![0u8; 1024]);
        assert_eq!(script_ref_byte_size(&v3_script), 1024);
    }

    #[test]
    fn test_auxiliary_data_hash_without_data() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_000_000, 1_000_000);
        tx.body.auxiliary_data_hash = Some(Hash32::from_bytes([0xAB; 32]));
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::AuxiliaryDataHashWithoutData)));
    }

    #[test]
    fn test_auxiliary_data_without_hash() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_000_000, 1_000_000);
        tx.auxiliary_data = Some(AuxiliaryData {
            metadata: BTreeMap::new(),
            native_scripts: vec![],
            plutus_v1_scripts: vec![],
            plutus_v2_scripts: vec![],
            plutus_v3_scripts: vec![],
            plutus_v4_scripts: Vec::new(),
            raw_cbor: None,
        });
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::AuxiliaryDataWithoutHash)));
    }

    #[test]
    fn test_auxiliary_data_with_hash_valid() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_000_000, 1_000_000);
        tx.body.auxiliary_data_hash = Some(Hash32::from_bytes([0xAB; 32]));
        tx.auxiliary_data = Some(AuxiliaryData {
            metadata: BTreeMap::new(),
            native_scripts: vec![],
            plutus_v1_scripts: vec![],
            plutus_v2_scripts: vec![],
            plutus_v3_scripts: vec![],
            plutus_v4_scripts: Vec::new(),
            raw_cbor: None,
        });
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_ok());
    }

    #[test]
    fn test_cbor_uint_size() {
        assert_eq!(cbor_uint_size(0), 1);
        assert_eq!(cbor_uint_size(23), 1);
        assert_eq!(cbor_uint_size(24), 2);
        assert_eq!(cbor_uint_size(255), 2);
        assert_eq!(cbor_uint_size(256), 3);
        assert_eq!(cbor_uint_size(65535), 3);
        assert_eq!(cbor_uint_size(65536), 5);
        assert_eq!(cbor_uint_size(0xFFFF_FFFF), 5);
        assert_eq!(cbor_uint_size(0x1_0000_0000), 9);
    }

    #[test]
    fn test_estimate_value_cbor_size_ada_only() {
        let value = Value::lovelace(1_000_000);
        let size = estimate_value_cbor_size(&value);
        assert_eq!(size, cbor_uint_size(1_000_000));
    }

    /// Issue #793: `estimate_value_cbor_size` now returns the EXACT
    /// serialized length (`dugite_serialization::encode_value(v).len()`)
    /// rather than a hand-rolled estimate. The prior estimate under-counted
    /// the 28-byte policy-ID bytestring header (real encoding: `0x58 0x1c`
    /// = 2 bytes, not 1), so the old expected value here (45) was itself
    /// the bug this issue fixes — the true encoded length is 46:
    /// array(2)=1 + coin(1_000_000 range)=5 + outer map(1)=1 +
    /// policy(2-byte header + 28 bytes)=30 + inner map(1)=1 +
    /// asset-name "Token" (1-byte header + 5 bytes)=6 + qty(100)=2.
    #[test]
    fn test_estimate_value_cbor_size_multi_asset() {
        let policy = dugite_primitives::hash::Hash28::from_bytes([10u8; 28]);
        let asset = AssetName::new(b"Token".to_vec()).unwrap();
        let mut value = Value::lovelace(2_000_000);
        value
            .multi_asset
            .entry(policy)
            .or_default()
            .insert(asset, 100);
        let size = estimate_value_cbor_size(&value);
        let exact = dugite_serialization::encode_value(&value).len() as u64;
        assert_eq!(size, exact, "must equal the true serialized length");
        assert_eq!(size, 46);
    }

    #[test]
    fn test_output_value_too_large() {
        let policy = dugite_primitives::hash::Hash28::from_bytes([10u8; 28]);
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(100_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let mut output_value = Value::lovelace(99_800_000);
        for i in 0..100u8 {
            let asset = AssetName::new(vec![i; 32]).unwrap();
            output_value
                .multi_asset
                .entry(policy)
                .or_default()
                .insert(asset, 1_000_000);
        }
        let mut params = ProtocolParameters::mainnet_defaults();
        params.max_val_size = 50;
        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: output_value,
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
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::OutputValueTooLarge { .. })));
    }

    /// Haskell's `validateOutputTooBigUTxO` measures the serialised value of
    /// EVERY output, an ADA-only one included. 9_800_000 lovelace is a 5-byte
    /// CBOR uint (`1a 0095 ...`), so with `maxValSize = 1` it is too big.
    /// (This used to assert the opposite, pinning the defect.)
    #[test]
    fn test_ada_only_output_is_measured_against_max_val_size() {
        let (utxo_set, input) = make_simple_utxo_set();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.max_val_size = 1;
        let tx = make_simple_tx(input, 9_800_000, 200_000);
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .expect_err("a 5-byte ADA-only value exceeds maxValSize = 1");
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::OutputValueTooLarge {
                    maximum: 1,
                    actual: 5,
                    ..
                }
            )),
            "got {errors:?}"
        );
    }

    /// The comparison is strictly greater-than: a value exactly `maxValSize`
    /// bytes long passes (5 bytes against a limit of 5).
    #[test]
    fn test_ada_only_output_at_exactly_max_val_size_passes() {
        let (utxo_set, input) = make_simple_utxo_set();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.max_val_size = 5;
        let tx = make_simple_tx(input, 9_800_000, 200_000);
        if let Err(errors) = validate_transaction(&tx, &utxo_set, &params, 100, 300, None) {
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::OutputValueTooLarge { .. })),
                "got {errors:?}"
            );
        }
    }

    /// Babbage/Conway measure the collateral-return output as well
    /// (`allSizedOutputsTxBodyF`).
    #[test]
    fn test_collateral_return_is_measured_against_max_val_size() {
        let (utxo_set, input) = make_simple_utxo_set();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.max_val_size = 1;
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        // Make the regular output fit so only the collateral return can trip it.
        tx.body.outputs[0].value = Value::lovelace(5);
        tx.body.collateral_return = Some(tx.body.outputs[0].clone());
        tx.body.collateral_return.as_mut().unwrap().value = Value::lovelace(9_800_000);
        let errors =
            validate_transaction(&tx, &utxo_set, &params, 100, 300, None).expect_err("rejected");
        let too_big = errors
            .iter()
            .filter(|e| matches!(e, ValidationError::OutputValueTooLarge { .. }))
            .count();
        assert_eq!(
            too_big, 1,
            "only the collateral return exceeds 1 byte: {errors:?}"
        );
    }

    #[test]
    fn test_redeemer_index_out_of_range() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input.clone(), 9_000_000, 1_000_000);
        tx.witness_set.redeemers.push(Redeemer {
            tag: RedeemerTag::Spend,
            index: 5,
            data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
            ex_units: ExUnits {
                mem: 100,
                steps: 100,
            },
        });
        tx.witness_set.plutus_v2_scripts.push(vec![0x01, 0x02]);
        let col_input = TransactionInput {
            transaction_id: Hash32::from_bytes([2u8; 32]),
            index: 0,
        };
        let mut utxo = utxo_set;
        utxo.insert(
            col_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        tx.body.collateral = vec![col_input];
        let result = validate_transaction(&tx, &utxo, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::RedeemerIndexOutOfRange { .. })));
    }

    #[test]
    fn test_script_locked_input_missing_redeemer() {
        use dugite_primitives::address::EnterpriseAddress;
        use dugite_primitives::credentials::Credential;

        // The Plutus V2 script body used below is `vec![0x01]`.
        // Its hash is blake2b_224_tagged(2, b"\x01") so the UTxO payment
        // credential must use exactly this hash — otherwise `plutus_script_version_map`
        // returns version=0 (native) and no MissingSpendRedeemer is emitted.
        let plutus_script_bytes: Vec<u8> = vec![0x01];
        let script_hash = dugite_primitives::hash::blake2b_224_tagged(2, &plutus_script_bytes);
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([3u8; 32]),
            index: 0,
        };
        let mut utxo_set = UtxoSet::new();
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: dugite_primitives::network::NetworkId::Testnet,
                    payment: Credential::Script(script_hash),
                }),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let col_input = TransactionInput {
            transaction_id: Hash32::from_bytes([4u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            col_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let params = ProtocolParameters::mainnet_defaults();
        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(9_000_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                }],
                fee: Lovelace(1_000_000),
                ttl: None,
                certificates: vec![],
                withdrawals: BTreeMap::new(),
                auxiliary_data_hash: None,
                validity_interval_start: None,
                mint: BTreeMap::new(),
                script_data_hash: None,
                collateral: vec![col_input],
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
                plutus_v2_scripts: vec![vec![0x01]],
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
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::MissingSpendRedeemer { .. })));
    }

    #[test]
    fn test_script_locked_input_with_redeemer_ok() {
        use dugite_primitives::address::EnterpriseAddress;
        use dugite_primitives::credentials::Credential;

        let script_hash = Hash28::from_bytes([0xbb; 28]);
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([5u8; 32]),
            index: 0,
        };
        let mut utxo_set = UtxoSet::new();
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: dugite_primitives::network::NetworkId::Testnet,
                    payment: Credential::Script(script_hash),
                }),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let col_input = TransactionInput {
            transaction_id: Hash32::from_bytes([6u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            col_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let params = ProtocolParameters::mainnet_defaults();
        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(9_000_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                }],
                fee: Lovelace(1_000_000),
                ttl: None,
                certificates: vec![],
                withdrawals: BTreeMap::new(),
                auxiliary_data_hash: None,
                validity_interval_start: None,
                mint: BTreeMap::new(),
                script_data_hash: Some(Hash32::ZERO),
                collateral: vec![col_input],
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
                plutus_v2_scripts: vec![vec![0x01]],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                redeemers: vec![Redeemer {
                    tag: RedeemerTag::Spend,
                    index: 0,
                    data: PlutusData::Integer(num_bigint::BigInt::from(42i64)),
                    ex_units: ExUnits {
                        mem: 1000,
                        steps: 1000,
                    },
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
        };
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        match result {
            Ok(()) => {}
            Err(errors) => {
                assert!(!errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::MissingSpendRedeemer { .. })));
            }
        }
    }

    #[test]
    fn test_treasury_donation_value_conservation() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 8_800_000, 200_000);
        tx.body.donation = Some(Lovelace(1_000_000));
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_ok());
    }

    #[test]
    fn test_treasury_donation_value_not_conserved() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.donation = Some(Lovelace(1_000_000));
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::ValueNotConserved { .. })));
    }

    // ---------------------------------------------------------------------------
    // Bug fix tests
    // ---------------------------------------------------------------------------

    #[test]
    fn test_script_data_hash_mismatch_rejects() {
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let col_input = TransactionInput {
            transaction_id: Hash32::from_bytes([2u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            col_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.collateral = vec![col_input];
        tx.witness_set.plutus_v2_scripts.push(vec![0x01]);
        tx.witness_set.redeemers.push(Redeemer {
            tag: RedeemerTag::Spend,
            index: 0,
            data: PlutusData::Integer(num_bigint::BigInt::from(42i64)),
            ex_units: ExUnits {
                mem: 1000,
                steps: 1000,
            },
        });
        tx.body.script_data_hash = Some(Hash32::from_bytes([0xDE; 32]));
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::ScriptDataHashMismatch { .. })),
            "Expected ScriptDataHashMismatch error, got: {errors:?}"
        );
    }

    #[test]
    fn test_min_fee_includes_execution_unit_costs() {
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(100_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let col_input = TransactionInput {
            transaction_id: Hash32::from_bytes([2u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            col_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(50_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let params = ProtocolParameters::mainnet_defaults();
        let tx_size: u64 = 300;
        let base_fee = params.min_fee(tx_size).0;
        let mem_units: u64 = 14_000_000;
        let step_units: u64 = 10_000_000_000;
        let fee_without_ex = base_fee;
        let output_value = 100_000_000 - fee_without_ex;
        let mut tx = make_simple_tx(input, output_value, fee_without_ex);
        tx.body.collateral = vec![col_input];
        tx.witness_set.plutus_v2_scripts.push(vec![0x01]);
        tx.witness_set.redeemers.push(Redeemer {
            tag: RedeemerTag::Spend,
            index: 0,
            data: PlutusData::Integer(num_bigint::BigInt::from(42i64)),
            ex_units: ExUnits {
                mem: mem_units,
                steps: step_units,
            },
        });
        tx.body.script_data_hash = Some(Hash32::from_bytes([0xAB; 32]));
        let result = validate_transaction(&tx, &utxo_set, &params, 100, tx_size, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::FeeTooSmall { .. })),
            "Expected FeeTooSmall error when ex unit costs not covered, got: {errors:?}"
        );
    }

    #[test]
    fn test_min_fee_no_redeemers_no_ex_unit_cost() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let tx_size: u64 = 300;
        let base_fee = params.min_fee(tx_size).0;
        let output_value = 10_000_000 - base_fee;
        let tx = make_simple_tx(input, output_value, base_fee);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, tx_size, None);
        assert!(
            result.is_ok(),
            "Simple tx with exact base fee should pass: {result:?}"
        );
    }

    // ---------------------------------------------------------------------------
    // Pool re-registration
    // ---------------------------------------------------------------------------

    /// Standard pool-owner signing key seed used across pool registration tests.
    const POOL_OWNER_SEED: [u8; 32] = [42u8; 32];

    /// Create a VKey witness for the standard pool owner with a valid Ed25519
    /// signature over the given tx hash. Returns (witness, owner_key_hash).
    fn make_pool_owner_witness_for_tx(tx_hash: &Hash32) -> (VKeyWitness, Hash28) {
        let sk = dugite_crypto::keys::PaymentSigningKey::from_bytes(&POOL_OWNER_SEED).unwrap();
        let vk = sk.verification_key();
        let vk_bytes = vk.to_bytes();
        let sig = sk.sign(tx_hash.as_bytes());
        let hash = dugite_primitives::hash::blake2b_224(&vk_bytes);
        (
            VKeyWitness {
                vkey: vk_bytes.to_vec(),
                signature: sig,
            },
            hash,
        )
    }

    /// Standard pool OPERATOR (cold) signing key seed. A pool registration needs a
    /// valid witness for the operator key as well as for every owner
    /// (`poolCertKeyHashWitness`, cardano-ledger f649f975; #1204).
    const POOL_OPERATOR_SEED: [u8; 32] = [43u8; 32];

    /// VKey witness for the standard pool operator with a valid Ed25519
    /// signature over the given tx hash.
    fn make_pool_operator_witness_for_tx(tx_hash: &Hash32) -> VKeyWitness {
        let sk = dugite_crypto::keys::PaymentSigningKey::from_bytes(&POOL_OPERATOR_SEED).unwrap();
        VKeyWitness {
            vkey: sk.verification_key().to_bytes().to_vec(),
            signature: sk.sign(tx_hash.as_bytes()),
        }
    }

    /// The standard pool operator key hash (the pool id).
    fn pool_operator_hash() -> Hash28 {
        let sk = dugite_crypto::keys::PaymentSigningKey::from_bytes(&POOL_OPERATOR_SEED).unwrap();
        sk.verification_key().hash()
    }

    /// Return the pool owner key hash (blake2b-224 of the standard pool owner vkey).
    fn pool_owner_hash() -> Hash28 {
        let sk = dugite_crypto::keys::PaymentSigningKey::from_bytes(&POOL_OWNER_SEED).unwrap();
        sk.verification_key().hash()
    }

    fn make_pool_params(pool_id: Hash28) -> PoolParams {
        PoolParams {
            operator: pool_id,
            vrf_keyhash: Hash32::from_bytes([0u8; 32]),
            pledge: Lovelace(100_000_000),
            cost: Lovelace(340_000_000),
            margin: Rational {
                numerator: 1,
                denominator: 100,
            },
            reward_account: vec![0xe0; 29],
            pool_owners: vec![pool_owner_hash()],
            relays: vec![],
            pool_metadata: None,
            bls_key: None,
        }
    }

    #[test]
    fn test_pool_reregistration_no_duplicate_deposit() {
        let pool_id = pool_operator_hash();
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body
            .certificates
            .push(Certificate::PoolRegistration(make_pool_params(pool_id)));
        let (owner_witness, _) = make_pool_owner_witness_for_tx(&tx.hash);
        tx.witness_set.vkey_witnesses.push(owner_witness);
        tx.witness_set
            .vkey_witnesses
            .push(make_pool_operator_witness_for_tx(&tx.hash));
        let mut registered = HashSet::new();
        registered.insert(pool_id);
        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            Some(&registered),
            None,
            None,
            None,
            None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );
        assert!(
            result.is_ok(),
            "Pool re-registration should not charge deposit: {result:?}"
        );
    }

    #[test]
    fn test_new_pool_registration_charges_deposit() {
        let pool_id = pool_operator_hash();
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(1_000_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let params = ProtocolParameters::mainnet_defaults();
        let pool_deposit = params.pool_deposit.0;
        let fee = 200_000u64;
        let output = 1_000_000_000 - fee - pool_deposit;
        let mut tx = make_simple_tx(input, output, fee);
        tx.body
            .certificates
            .push(Certificate::PoolRegistration(make_pool_params(pool_id)));
        let (owner_witness, _) = make_pool_owner_witness_for_tx(&tx.hash);
        tx.witness_set.vkey_witnesses.push(owner_witness);
        tx.witness_set
            .vkey_witnesses
            .push(make_pool_operator_witness_for_tx(&tx.hash));
        let registered: HashSet<Hash28> = HashSet::new();
        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            Some(&registered),
            None,
            None,
            None,
            None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );
        assert!(
            result.is_ok(),
            "New pool registration should charge deposit: {result:?}"
        );
    }

    #[test]
    fn test_new_pool_registration_without_deposit_fails() {
        let pool_id = dugite_primitives::hash::Hash28::from_bytes([42u8; 28]);
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body
            .certificates
            .push(Certificate::PoolRegistration(make_pool_params(pool_id)));
        let registered: HashSet<Hash28> = HashSet::new();
        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            Some(&registered),
            None,
            None,
            None,
            None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );
        assert!(result.is_err(), "New pool reg without deposit should fail");
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::ValueNotConserved { .. })));
    }

    #[test]
    fn test_calculate_deposits_pool_rereg_no_deposit() {
        let params = ProtocolParameters::mainnet_defaults();
        let pool_id = dugite_primitives::hash::Hash28::from_bytes([42u8; 28]);
        let certs = vec![Certificate::PoolRegistration(make_pool_params(pool_id))];
        let (deposits_new, _) = calculate_deposits_and_refunds(&certs, &params, None, None);
        assert_eq!(deposits_new, params.pool_deposit.0);
        let mut registered = HashSet::new();
        registered.insert(pool_id);
        let (deposits_rereg, _) =
            calculate_deposits_and_refunds(&certs, &params, Some(&registered), None);
        assert_eq!(deposits_rereg, 0);
    }

    // ---------------------------------------------------------------------------
    // Plutus Phase-2 prerequisites
    // ---------------------------------------------------------------------------

    fn make_plutus_utxo_and_tx(raw_cbor: Option<Vec<u8>>) -> (UtxoSet, Transaction) {
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        let col_input = TransactionInput {
            transaction_id: Hash32::from_bytes([2u8; 32]),
            index: 0,
        };
        // Plutus V1 script: minimal valid CBOR-wrapped-flat program
        // `(program 1.0.0 (con integer 0))`. The `MalformedScriptWitnesses`
        // predicate (Babbage+ UTXOW) requires the mandatory CBOR-bytestring
        // wrapper for WITNESS scripts (issue #792) — real on-chain
        // `witness_set.plutus_vN_scripts` entries are themselves a CBOR
        // bytestring wrapping the flat program, so `Program::to_cbor()` (not
        // `to_flat()`) is the correct fixture format here. We construct a
        // real minimal program rather than hardcoding magic bytes so the
        // fixture survives any future flat/CBOR-encoding tweak.
        let plutus_script_bytes = {
            let p = dugite_uplc::program::Program {
                version: dugite_uplc::program::Program::version_triple(1, 0, 0),
                term: dugite_uplc::term::Term::Const(dugite_uplc::term::Constant::Integer(
                    0.into(),
                )),
            };
            p.to_cbor().expect("cbor-encode minimal Plutus program")
        };
        let script_hash = dugite_primitives::hash::blake2b_224_tagged(1, &plutus_script_bytes);
        let script_address = Address::Enterprise(dugite_primitives::address::EnterpriseAddress {
            network: dugite_primitives::network::NetworkId::Mainnet,
            payment: dugite_primitives::credentials::Credential::Script(script_hash),
        });
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: script_address,
                value: Value::lovelace(10_000_000),
                // Script-locked Plutus inputs must carry a datum; use inline so
                // no datum witness in the witness set is required.
                datum: OutputDatum::InlineDatum {
                    data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
                    raw_cbor: None,
                },
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        utxo_set.insert(
            col_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let redeemers = vec![Redeemer {
            tag: RedeemerTag::Spend,
            index: 0,
            data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
            ex_units: ExUnits {
                mem: 100,
                steps: 100,
            },
        }];
        let plutus_v1_scripts = vec![plutus_script_bytes.clone()];
        let params = ProtocolParameters::mainnet_defaults();
        let script_data_hash = dugite_serialization::compute_script_data_hash(
            &redeemers,
            &[],
            &params.cost_models,
            true,
            false,
            false,
            None,
            None,
            params.protocol_version_major >= 9,
        );
        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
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
                script_data_hash: Some(script_data_hash),
                collateral: vec![col_input],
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
                vkey_witnesses: vec![crate::byron_fixture::witness(&Hash32::ZERO)],
                native_scripts: vec![],
                bootstrap_witnesses: vec![],
                plutus_v1_scripts,
                plutus_v2_scripts: vec![],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                redeemers,
                raw_redeemers_cbor: None,
                raw_plutus_data_cbor: None,
                original_script_data_hash: None,
            },
            is_valid: true,
            auxiliary_data: None,
            raw_cbor,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        };
        (utxo_set, tx)
    }

    #[test]
    fn test_plutus_tx_no_raw_cbor_uses_re_encode_fallback() {
        // Locally-built Plutus tx (no raw_cbor) must NOT fail with
        // MissingRawCbor any more — the validator re-encodes the in-memory
        // `Transaction` deterministically and runs Phase-2 against the result.
        // The validation outcome for this specific fixture (V1 script + inline
        // datum) is a real Phase-2 rejection ("inline datum not allowed when
        // PlutusV1 scripts are present"), which proves the fallback ran end
        // to end and reached the evaluator.
        let (utxo_set, tx) = make_plutus_utxo_and_tx(None);
        assert!(tx.raw_cbor.is_none(), "precondition: locally-built tx");
        let params = ProtocolParameters::mainnet_defaults();
        let slot_config = crate::plutus::SlotConfig::default();
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, Some(&slot_config));
        // Whatever the outcome, MissingRawCbor must not appear.
        if let Err(errors) = &result {
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::MissingRawCbor)),
                "Re-encode fallback must replace MissingRawCbor; got: {errors:?}"
            );
        }
    }

    #[test]
    fn test_plutus_tx_missing_slot_config_returns_error() {
        let (utxo_set, tx) = make_plutus_utxo_and_tx(Some(vec![0x84, 0x00]));
        let params = ProtocolParameters::mainnet_defaults();
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(
            result.is_err(),
            "Should reject Plutus tx with missing slot_config"
        );
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingSlotConfig)),
            "Should contain MissingSlotConfig error, got: {errors:?}"
        );
    }

    #[test]
    fn test_plutus_tx_missing_slot_config_only() {
        // Without raw_cbor: the re-encode fallback fires, no MissingRawCbor.
        // Without slot_config: MissingSlotConfig still fires (Plutus needs it
        // to convert slots to POSIX time inside the script context).
        let (utxo_set, tx) = make_plutus_utxo_and_tx(None);
        let params = ProtocolParameters::mainnet_defaults();
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingRawCbor)),
            "Re-encode fallback must replace MissingRawCbor; got: {errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingSlotConfig)),
            "Should contain MissingSlotConfig, got: {errors:?}"
        );
    }

    #[test]
    fn test_non_plutus_tx_missing_raw_cbor_passes() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let tx = make_simple_tx(input, 9_800_000, 200_000);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(
            result.is_ok(),
            "Non-Plutus tx should pass without raw_cbor/slot_config"
        );
    }

    #[test]
    fn test_plutus_tx_with_raw_cbor_and_slot_config_reaches_evaluation() {
        let (utxo_set, tx) = make_plutus_utxo_and_tx(Some(vec![0x84, 0x00]));
        let params = ProtocolParameters::mainnet_defaults();
        let slot_config = crate::plutus::SlotConfig::default();
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, Some(&slot_config));
        if let Err(errors) = &result {
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::MissingRawCbor)),
                "Should NOT contain MissingRawCbor when raw_cbor is present"
            );
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::MissingSlotConfig)),
                "Should NOT contain MissingSlotConfig when slot_config is present"
            );
        }
    }

    // ---------------------------------------------------------------------------
    // Witness completeness
    // ---------------------------------------------------------------------------

    fn make_vkey_witness_from_bytes(vkey: [u8; 32]) -> VKeyWitness {
        VKeyWitness {
            vkey: vkey.to_vec(),
            signature: vec![0u8; 64],
        }
    }

    fn make_reward_account_vkey(keyhash: Hash28) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(29);
        bytes.push(0xe0);
        bytes.extend_from_slice(keyhash.as_bytes());
        bytes
    }

    fn make_reward_account_script(script_hash: Hash28) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(29);
        bytes.push(0xf0);
        bytes.extend_from_slice(script_hash.as_bytes());
        bytes
    }

    #[test]
    fn test_witness_completeness_vkey_input_with_matching_witness() {
        let vkey_bytes = [0xAA; 32];
        let keyhash = dugite_primitives::hash::blake2b_224(&vkey_bytes);
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: Address::Enterprise(dugite_primitives::address::EnterpriseAddress {
                    network: dugite_primitives::network::NetworkId::Testnet,
                    payment: dugite_primitives::credentials::Credential::VerificationKey(keyhash),
                }),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.witness_set
            .vkey_witnesses
            .push(make_vkey_witness_from_bytes(vkey_bytes));
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        match result {
            Ok(()) => {}
            Err(errors) => {
                assert!(
                    !errors
                        .iter()
                        .any(|e| matches!(e, ValidationError::MissingInputWitness(_))),
                    "Should not have MissingInputWitness, got: {errors:?}"
                );
            }
        }
    }

    #[test]
    fn test_witness_completeness_vkey_input_missing_witness() {
        let keyhash = Hash28::from_bytes([0x11; 28]);
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: Address::Enterprise(dugite_primitives::address::EnterpriseAddress {
                    network: dugite_primitives::network::NetworkId::Testnet,
                    payment: dugite_primitives::credentials::Credential::VerificationKey(keyhash),
                }),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let params = ProtocolParameters::mainnet_defaults();
        let tx = make_simple_tx(input, 9_800_000, 200_000);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingInputWitness(_))),
            "Expected MissingInputWitness, got: {errors:?}"
        );

        // An input that is not in the UTxO requires no witness and hides none
        // (`getShelleyWitsVKeyNeededNoGov`, `Nothing -> ans`).
        let mut tx = tx;
        tx.body.inputs.insert(0, txin_at(0x66, 0));
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        let unsigned: Vec<_> = errors
            .iter()
            .filter_map(|e| match e {
                ValidationError::MissingInputWitness(hash) => Some(hash.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(unsigned, [keyhash.to_hex()], "{errors:?}");
        assert_eq!(bad_inputs(&errors).len(), 1, "{errors:?}");
    }

    #[test]
    fn test_witness_completeness_withdrawal_vkey_missing_witness() {
        let keyhash = Hash28::from_bytes([0xCC; 28]);
        let reward_account = make_reward_account_vkey(keyhash);
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 10_100_000, 400_000);
        tx.body
            .withdrawals
            .insert(reward_account, Lovelace(500_000));
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingWithdrawalWitness(_))),
            "Expected MissingWithdrawalWitness, got: {errors:?}"
        );
    }

    #[test]
    fn test_witness_completeness_withdrawal_script_missing_witness() {
        let script_hash = Hash28::from_bytes([0xDD; 28]);
        let reward_account = make_reward_account_script(script_hash);
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 10_100_000, 400_000);
        tx.body
            .withdrawals
            .insert(reward_account, Lovelace(500_000));
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingWithdrawalScriptWitness(_))),
            "Expected MissingWithdrawalScriptWitness, got: {errors:?}"
        );
    }

    #[test]
    fn test_extract_reward_credential_vkey() {
        let keyhash = Hash28::from_bytes([0x42; 28]);
        let reward_account = make_reward_account_vkey(keyhash);
        let cred = extract_reward_credential(&reward_account);
        assert_eq!(
            cred,
            Some(dugite_primitives::credentials::Credential::VerificationKey(
                keyhash
            ))
        );
    }

    #[test]
    fn test_extract_reward_credential_script() {
        let script_hash = Hash28::from_bytes([0x43; 28]);
        let reward_account = make_reward_account_script(script_hash);
        let cred = extract_reward_credential(&reward_account);
        assert_eq!(
            cred,
            Some(dugite_primitives::credentials::Credential::Script(
                script_hash
            ))
        );
    }

    #[test]
    fn test_extract_reward_credential_too_short() {
        let cred = extract_reward_credential(&[0xe0, 0x01, 0x02]);
        assert_eq!(cred, None);
    }

    #[test]
    fn test_extract_reward_credential_invalid_type() {
        let mut bytes = vec![0x00];
        bytes.extend_from_slice(&[0x00; 28]);
        let cred = extract_reward_credential(&bytes);
        assert_eq!(cred, None);
    }

    // ---------------------------------------------------------------------------
    // Era gating
    // ---------------------------------------------------------------------------

    #[test]
    fn test_era_gating_conway_cert_in_pre_conway_tx_rejected() {
        let (utxo_set, input) = make_simple_utxo_set();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 8;
        params.key_deposit = Lovelace(0);
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.certificates.push(Certificate::RegDRep {
            credential: dugite_primitives::credentials::Credential::VerificationKey(
                Hash28::from_bytes([0xAAu8; 28]),
            ),
            deposit: Lovelace(0),
            anchor: None,
        });
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err(), "Should reject Conway cert in Babbage era");
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::EraGatingViolation { .. })),
            "Should contain EraGatingViolation error, got: {errors:?}"
        );
    }

    #[test]
    fn test_era_gating_conway_cert_in_conway_tx_accepted() {
        let (utxo_set, input) = make_simple_utxo_set();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;
        params.key_deposit = Lovelace(0);
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.certificates.push(Certificate::RegDRep {
            credential: dugite_primitives::credentials::Credential::VerificationKey(
                Hash28::from_bytes([0xAAu8; 28]),
            ),
            deposit: Lovelace(0),
            anchor: None,
        });
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        if let Err(errors) = &result {
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::EraGatingViolation { .. })),
                "Should NOT have EraGatingViolation in Conway era, got: {errors:?}"
            );
        }
    }

    #[test]
    fn test_conway_only_certificate_name_classification() {
        let conway_certs = vec![
            Certificate::RegDRep {
                credential: dugite_primitives::credentials::Credential::VerificationKey(
                    Hash28::from_bytes([0u8; 28]),
                ),
                deposit: Lovelace(0),
                anchor: None,
            },
            Certificate::UnregDRep {
                credential: dugite_primitives::credentials::Credential::VerificationKey(
                    Hash28::from_bytes([0u8; 28]),
                ),
                refund: Lovelace(0),
            },
            Certificate::CommitteeHotAuth {
                cold_credential: dugite_primitives::credentials::Credential::VerificationKey(
                    Hash28::from_bytes([0u8; 28]),
                ),
                hot_credential: dugite_primitives::credentials::Credential::VerificationKey(
                    Hash28::from_bytes([1u8; 28]),
                ),
            },
        ];
        for cert in &conway_certs {
            assert!(
                conway_only_certificate_name(cert).is_some(),
                "Should be classified as Conway-only: {cert:?}"
            );
        }
        let pre_conway_certs = vec![
            Certificate::StakeRegistration(
                dugite_primitives::credentials::Credential::VerificationKey(Hash28::from_bytes(
                    [0u8; 28],
                )),
            ),
            Certificate::PoolRetirement {
                pool_hash: Hash28::from_bytes([0u8; 28]),
                epoch: 100,
            },
        ];
        for cert in &pre_conway_certs {
            assert!(
                conway_only_certificate_name(cert).is_none(),
                "Should NOT be classified as Conway-only: {cert:?}"
            );
        }
    }

    // ---------------------------------------------------------------------------
    // Additional error-path tests
    // ---------------------------------------------------------------------------

    #[test]
    fn test_fee_too_small_with_zero_fee() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let tx = make_simple_tx(input, 10_000_000, 0);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::FeeTooSmall { .. })));
    }

    #[test]
    fn test_ttl_expired_with_ttl_less_than_current_slot() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.ttl = Some(SlotNo(10));
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::TtlExpired { .. })));
    }

    #[test]
    fn test_value_not_conserved_outputs_exceed_inputs() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let tx = make_simple_tx(input, 11_000_000, 200_000);
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::ValueNotConserved { .. })));
    }

    #[test]
    fn test_missing_required_signer() {
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body
            .required_signers
            .push(Hash32::from_bytes([0xEE; 32]));
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, ValidationError::MissingRequiredSigner(_))));
    }

    // ---------------------------------------------------------------------------
    // Issue #81 — FeeTooSmall false positive: is_valid byte excluded from fee size
    // ---------------------------------------------------------------------------

    /// Verify that `compute_min_fee` uses the Haskell-compatible fee size for Alonzo+
    /// transactions (4-element CBOR array `[body, wits, is_valid, aux_data]`).
    ///
    /// Haskell's `toCBORForSizeComputation` encodes as a 3-element array, omitting
    /// `is_valid` for backwards-compatibility with Mary-era fee formula. The on-chain
    /// raw CBOR is 4-element. We must subtract 1 byte when computing min fee.
    ///
    /// The first byte of the raw CBOR determines the era:
    /// - `0x84` = CBOR array(4) → Alonzo+ tx, subtract 1 byte for is_valid
    /// - `0x83` = CBOR array(3) → pre-Alonzo tx, no adjustment
    #[test]
    fn test_fee_size_excludes_is_valid_for_alonzo_plus_txs() {
        let params = ProtocolParameters::mainnet_defaults();
        let min_fee_a = params.min_fee_a; // 44 lovelace/byte on mainnet

        // Build a minimal UTxO + transaction for fee calculation.
        // The fee conservation check uses Rule 3; we set fees high enough to pass.
        let (utxo_set, input) = make_simple_utxo_set();

        // A fake raw_cbor that starts with 0x84 (CBOR array of 4 elements) — Alonzo+.
        // Content beyond the first byte doesn't matter for fee_tx_size detection.
        let raw_cbor_alonzo: Vec<u8> = std::iter::once(0x84u8)
            .chain(std::iter::repeat_n(0u8, 299))
            .collect();
        let tx_size: u64 = raw_cbor_alonzo.len() as u64; // 300 bytes

        // Haskell would compute fee using (tx_size - 1) = 299 bytes.
        let expected_fee_alonzo = min_fee_a * (tx_size - 1) + params.min_fee_b;

        // Build a tx with is_valid=true and the 0x84-prefixed raw_cbor.
        let fee_alonzo = expected_fee_alonzo;
        let output_value = 10_000_000 - fee_alonzo;
        let mut tx = make_simple_tx(input.clone(), output_value, fee_alonzo);
        tx.raw_cbor = Some(raw_cbor_alonzo);

        let computed = compute_min_fee(&tx, &utxo_set, &params, tx_size);
        assert_eq!(
            computed.0, expected_fee_alonzo,
            "Alonzo+ tx: compute_min_fee must subtract 1 byte (is_valid) from tx_size. \
             Expected {expected_fee_alonzo}, got {}",
            computed.0
        );

        // Also verify full validation passes at exactly the Haskell-compatible fee.
        let result = validate_transaction(&tx, &utxo_set, &params, 100, tx_size, None);
        assert!(
            result.is_ok(),
            "Alonzo+ tx with Haskell-compatible fee should pass validation: {result:?}"
        );
    }

    /// Verify that the fee size adjustment is NOT applied for pre-Alonzo transactions
    /// (3-element CBOR array `[body, wits, aux_data]`, first byte `0x83`).
    #[test]
    fn test_fee_size_unchanged_for_pre_alonzo_txs() {
        let params = ProtocolParameters::mainnet_defaults();
        let min_fee_a = params.min_fee_a;
        let (utxo_set, input) = make_simple_utxo_set();

        // A fake raw_cbor starting with 0x83 (CBOR array of 3 elements) — pre-Alonzo.
        let raw_cbor_shelley: Vec<u8> = std::iter::once(0x83u8)
            .chain(std::iter::repeat_n(0u8, 299))
            .collect();
        let tx_size: u64 = raw_cbor_shelley.len() as u64; // 300 bytes

        // Pre-Alonzo: no adjustment, fee uses the full tx_size.
        let expected_fee_shelley = min_fee_a * tx_size + params.min_fee_b;

        let fee_shelley = expected_fee_shelley;
        let output_value = 10_000_000 - fee_shelley;
        let mut tx = make_simple_tx(input, output_value, fee_shelley);
        tx.raw_cbor = Some(raw_cbor_shelley);

        let computed = compute_min_fee(&tx, &utxo_set, &params, tx_size);
        assert_eq!(
            computed.0, expected_fee_shelley,
            "pre-Alonzo tx: compute_min_fee must NOT subtract any byte from tx_size. \
             Expected {expected_fee_shelley}, got {}",
            computed.0
        );
    }

    /// Regression test for GitHub issue #81.
    ///
    /// TX `9816fcc8efdd80f350a2cca600a268a0e65c2df1b28022f07b99c382112c0fe2`
    /// (mainnet, slot 182,039,011) paid a fee of 168,537 lovelace. Haskell
    /// accepted it; Dugite incorrectly computed minimum = 168,581 (delta = 44 =
    /// 1 byte × min_fee_a(44)).  The root cause: Dugite included the `is_valid`
    /// boolean in tx_size, while Haskell's `toCBORForSizeComputation` omits it.
    ///
    /// With the fix, a 3,830-byte Alonzo+ tx at mainnet params yields:
    ///   min_fee = 44 × (3830 - 1) + 155381 = 44 × 3829 + 155381 = 168,276 + 155,381 = 323,657?
    ///
    /// Actually the concrete numbers depend on the exact tx_size and params.
    /// We test the invariant: for an Alonzo+ tx, the 1-byte deduction is applied.
    ///
    /// Concrete check: if raw_cbor is 3,830 bytes (0x84-prefixed), mainnet params
    /// (min_fee_a=44, min_fee_b=155381), then:
    ///   Dugite-OLD: 44 × 3830 + 155381 = 168,520 + 155,381 = (irrelevant - just verify delta)
    ///   Dugite-NEW: 44 × 3829 + 155381 = 168,476 + 155,381 = (irrelevant)
    ///   Delta = 44 lovelace (exactly as reported in #81)
    #[test]
    fn test_issue_81_is_valid_byte_excluded_from_fee_size() {
        // mainnet Conway protocol parameters (defaults match mainnet genesis)
        let params = ProtocolParameters::mainnet_defaults();
        let min_fee_a = params.min_fee_a;
        let min_fee_b = params.min_fee_b;

        // Simulate an Alonzo+ tx of N bytes where N is chosen so that
        // the uncorrected fee would be 168,581 (the wrong value from #81).
        // 168,581 = 44 * N + 155,381  →  N = (168,581 - 155,381) / 44 = 300 bytes.
        // (Simplified: we just verify the 44-lovelace delta is correct.)
        let tx_size: u64 = 300; // raw CBOR size (includes is_valid byte)
        let wrong_min_fee = min_fee_a * tx_size + min_fee_b;
        let correct_min_fee = min_fee_a * (tx_size - 1) + min_fee_b;
        assert_eq!(
            wrong_min_fee - correct_min_fee,
            44,
            "Delta must be exactly 1 × min_fee_a = 44 lovelace"
        );

        // A tx that pays `correct_min_fee` must pass validation when
        // raw_cbor starts with 0x84 (Alonzo+ 4-element array).
        let (utxo_set, input) = make_simple_utxo_set();
        let output_value = 10_000_000 - correct_min_fee;
        let mut tx = make_simple_tx(input, output_value, correct_min_fee);
        // 0x84-prefixed raw_cbor of the correct total size
        tx.raw_cbor = Some(
            std::iter::once(0x84u8)
                .chain(std::iter::repeat_n(0u8, (tx_size - 1) as usize))
                .collect(),
        );

        let result = validate_transaction(&tx, &utxo_set, &params, 100, tx_size, None);
        assert!(
            result.is_ok(),
            "Issue #81: tx paying correct Haskell-compatible fee must not be rejected: {result:?}"
        );
    }

    /// Issue #790: a declared `script_data_hash` with NO redeemers and NO
    /// witness datums must ALWAYS be `UnexpectedScriptDataHash`, even when
    /// a reference input carries an (unused) `script_ref`. Per Haskell
    /// `mkScriptIntegrity`, a reference script only enters `langViews` when
    /// actually INVOKED via a redeemer — merely referencing a script_ref
    /// UTxO contributes nothing to the script-integrity hash. This
    /// supersedes the removed "has_ref_scripts" carve-out, which let this
    /// exact adversarial shape (vkey-only tx + junk script_data_hash + an
    /// unrelated ref input) slip through.
    #[test]
    fn test_script_data_hash_rejected_with_unused_reference_script() {
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let ref_input = TransactionInput {
            transaction_id: Hash32::from_bytes([3u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            ref_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(2_000_000),
                datum: OutputDatum::None,
                script_ref: Some(ScriptRef::PlutusV2(vec![0x01, 0x02, 0x03])),
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.reference_inputs = vec![ref_input];
        tx.body.script_data_hash = Some(Hash32::from_bytes([0xAB; 32]));
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(
            result.is_err(),
            "vkey-only tx with junk script_data_hash + unused ref script must be rejected"
        );
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::UnexpectedScriptDataHash { .. })),
            "Expected UnexpectedScriptDataHash for an unused reference script; got: {errors:?}"
        );
    }

    // ===================================================================
    //  Coverage Sprint: Reference script fee ceiling division tests
    // ===================================================================

    /// Verify that ceiling division is used for ref script fees, producing
    /// values that differ from floor division for fractional accumulations.
    #[test]
    fn test_ref_script_fee_ceiling_vs_floor() {
        // base_fee=1, size=25601: tier 1 = 25600*1 = 25600, tier 2 = 1 * 6/5 = 1.2
        // total = 25601.2 -> Haskell uses floor = 25601
        let fee = calculate_ref_script_tiered_fee(1, 25_601);
        assert_eq!(
            fee, 25_601,
            "Floor: 25600 + 6/5 = 25601.2 -> floor = 25601 (matching Haskell tierRefScriptFee)"
        );
    }

    /// Exact division should produce the same result for ceiling and floor.
    #[test]
    fn test_ref_script_fee_exact_no_rounding() {
        // Single tier, exact: 15 * 1 = 15 (no fraction)
        assert_eq!(calculate_ref_script_tiered_fee(15, 1), 15);
        // Full first tier: 15 * 25600 = 384000 (exact)
        assert_eq!(calculate_ref_script_tiered_fee(15, 25_600), 384_000);
    }

    /// Verify floor on multiple partial tiers (matching Haskell tierRefScriptFee).
    #[test]
    fn test_ref_script_fee_floor_multiple_partial_tiers() {
        // base_fee=1, size=51201 (two full tiers + 1 byte in third tier)
        // tier 1: 25600*1 = 25600
        // tier 2: 25600*6/5 = 30720
        // tier 3: 1*36/25 = 1.44
        // total = 56321.44 -> Haskell floor = 56321
        let fee = calculate_ref_script_tiered_fee(1, 51_201);
        assert_eq!(
            fee, 56_321,
            "Floor: 25600 + 30720 + 1.44 = 56321.44 -> floor = 56321 (matching Haskell)"
        );
    }

    /// Verify that base_fee=0 always returns 0 regardless of size.
    #[test]
    fn test_ref_script_fee_zero_base_fee() {
        assert_eq!(calculate_ref_script_tiered_fee(0, 100_000), 0);
        assert_eq!(calculate_ref_script_tiered_fee(0, 0), 0);
        assert_eq!(calculate_ref_script_tiered_fee(0, 1), 0);
    }

    /// Large script size spanning many tiers should not overflow.
    #[test]
    fn test_ref_script_fee_large_size_no_overflow() {
        // 200 KiB = 204800 bytes = 8 full tiers
        // Should not panic from u128 overflow
        let fee = calculate_ref_script_tiered_fee(15, 204_800);
        assert!(fee > 0, "Large script fee must be positive");
        // Verify monotonicity: larger scripts cost more
        let fee_smaller = calculate_ref_script_tiered_fee(15, 204_799);
        assert!(
            fee > fee_smaller,
            "Fee must increase with size: {} vs {}",
            fee,
            fee_smaller
        );
    }

    /// At exactly the block-body tier cap (1 MiB), the fee must be a finite positive
    /// integer with no f64 arithmetic involved.
    #[test]
    fn test_ref_script_fee_at_tier_cap_exact() {
        // 1 MiB = 1,048,576 bytes = 40 full 25 KiB tiers + one partial tier of 24,576 bytes.
        // base_fee_per_byte = 15 (mainnet default for minFeeRefScriptCostPerByte).
        let total = MAX_REF_SCRIPT_SIZE_TIER_CAP;
        let fee = calculate_ref_script_tiered_fee(15, total);
        assert!(fee > 0, "Fee at tier cap must be positive (got 0)");
        assert_ne!(
            fee,
            u64::MAX,
            "Fee at tier cap must not saturate to u64::MAX"
        );
        // Monotonicity: 1 MiB costs more than 1 MiB - 1 byte.
        let fee_minus1 = calculate_ref_script_tiered_fee(15, total - 1);
        assert!(
            fee >= fee_minus1,
            "Fee at cap ({fee}) must be >= fee at cap-1 ({fee_minus1})"
        );
    }

    /// One byte over the tier cap must saturate to u64::MAX (no f64, no panic).
    #[test]
    fn test_ref_script_fee_over_tier_cap_saturates() {
        let over_cap = MAX_REF_SCRIPT_SIZE_TIER_CAP + 1;
        assert_eq!(
            calculate_ref_script_tiered_fee(15, over_cap),
            u64::MAX,
            "Size one byte over cap must saturate to u64::MAX"
        );
    }

    /// A script size of 1.25 MiB (the original overflow-triggering size from issue #115)
    /// must return u64::MAX without panicking, not an f64-derived value.
    #[test]
    fn test_ref_script_fee_issue115_overflow_size() {
        // 1.25 MiB = 1,310,720 bytes — the first size that triggered u128 overflow
        // in the old code (tier 51/52 causes 6^51 to overflow u128).
        let size_125_mib: u64 = 1_310_720;
        assert!(
            size_125_mib > MAX_REF_SCRIPT_SIZE_TIER_CAP,
            "Test prerequisite: 1.25 MiB must exceed the tier cap"
        );
        let fee = calculate_ref_script_tiered_fee(15, size_125_mib);
        assert_eq!(
            fee,
            u64::MAX,
            "1.25 MiB script must saturate to u64::MAX, got {fee}"
        );
    }

    /// Very large size (u64::MAX bytes) must saturate cleanly to u64::MAX.
    #[test]
    fn test_ref_script_fee_max_u64_size_saturates() {
        let fee = calculate_ref_script_tiered_fee(15, u64::MAX);
        assert_eq!(
            fee,
            u64::MAX,
            "u64::MAX byte size must saturate fee to u64::MAX, got {fee}"
        );
    }

    /// Verify the tier cap constant matches the hardcoded block-body rule value.
    ///
    /// This test exists to catch accidental changes to either the constant in
    /// scripts.rs or the constant in apply.rs that would cause them to diverge.
    #[test]
    fn test_tier_cap_equals_block_body_limit() {
        const EXPECTED_BLOCK_BODY_LIMIT: u64 = 1024 * 1024; // 1 MiB (from apply.rs)
        assert_eq!(
            MAX_REF_SCRIPT_SIZE_TIER_CAP, EXPECTED_BLOCK_BODY_LIMIT,
            "MAX_REF_SCRIPT_SIZE_TIER_CAP must match the Conway block-body limit"
        );
    }

    /// Verify that fee calculation at exactly each tier boundary is exact and consistent
    /// with the geometric series formula.
    ///
    /// At N full tiers of TIER_SIZE bytes each:
    ///   fee = base * TIER_SIZE * sum_{i=0}^{N-1} (6/5)^i
    ///       = base * TIER_SIZE * 5 * ((6/5)^N - 1)
    ///
    /// For N=1, base=15: 15 * 25600 = 384,000 (exact, no fraction).
    /// For N=2, base=15: 384,000 + 15*25600*(6/5) = 384,000 + 460,800 = 844,800.
    /// For N=3, base=15: 844,800 + 15*25600*(6/5)^2 = 844,800 + 552,960 = 1,397,760.
    #[test]
    fn test_ref_script_fee_tier_boundaries_exact() {
        // N=1: one full tier
        assert_eq!(calculate_ref_script_tiered_fee(15, 25_600), 384_000);
        // N=2: two full tiers
        assert_eq!(calculate_ref_script_tiered_fee(15, 51_200), 844_800);
        // N=3: three full tiers (also tested in test_ref_script_tiered_fee_calculation)
        assert_eq!(calculate_ref_script_tiered_fee(15, 76_800), 1_397_760);
    }

    /// base_fee_per_byte = 1 (not divisible by 5): exercises worst-case GCD path
    /// where the rational denominator grows more than for base=15.
    ///
    /// Verified values computed against Haskell tierRefScriptFee with base=1:
    ///   tier 0: 25600 * 1 = 25600
    ///   tier 1: 25600 * 6/5 = 30720  → total = 56320
    ///   tier 2: 25600 * 36/25 = 36864 → total = 93184
    #[test]
    fn test_ref_script_fee_base1_worst_case_gcd() {
        assert_eq!(calculate_ref_script_tiered_fee(1, 25_600), 25_600);
        assert_eq!(calculate_ref_script_tiered_fee(1, 51_200), 56_320);
        assert_eq!(calculate_ref_script_tiered_fee(1, 76_800), 93_184);
        // At the tier cap, must not panic and must be a positive finite value.
        let fee_at_cap = calculate_ref_script_tiered_fee(1, MAX_REF_SCRIPT_SIZE_TIER_CAP);
        assert!(fee_at_cap > 0 && fee_at_cap < u64::MAX);
    }

    /// #766: minFeeRefScriptCostPerByte is a `NonNegativeInterval` (rational),
    /// not an integer.  Haskell `tierRefScriptFee` carries the full rational
    /// `baseFeePerByte` through an exact rational accumulator and applies a
    /// single `floor` at the end.  These cases are hand-derived from that
    /// formula and pin the rational variant byte-exact.
    #[test]
    fn test_ref_script_fee_rational_base_byte_exact() {
        // den == 1 must reproduce the integer path *exactly* for every size.
        for &size in &[0u64, 1, 1000, 25_600, 26_600, 51_200, 76_800, 204_800] {
            assert_eq!(
                calculate_ref_script_tiered_fee_rational(15, 1, size),
                calculate_ref_script_tiered_fee(15, size),
                "den=1 must equal integer path at size {size}"
            );
        }

        // Single tier, exact: base 3/2, size 1000 → floor(1000 * 1.5) = 1500.
        assert_eq!(calculate_ref_script_tiered_fee_rational(3, 2, 1000), 1500);

        // Single tier, floor: base 1/3, size 1000 → floor(1000/3) = 333.
        assert_eq!(calculate_ref_script_tiered_fee_rational(1, 3, 1000), 333);

        // Two full tiers, exact: base 3/2, size 51200.
        //   tier0 = 25600 * 1.5            = 38400
        //   tier1 = 25600 * 1.5 * 6/5      = 46080
        //   total = 84480  (= 844_800 / 10, matching the base-15 fixture)
        assert_eq!(
            calculate_ref_script_tiered_fee_rational(3, 2, 51_200),
            84_480
        );
        assert_eq!(
            calculate_ref_script_tiered_fee_rational(3, 2, 51_200),
            calculate_ref_script_tiered_fee(15, 51_200) / 10
        );

        // Two tiers with a fractional accumulator AND a fractional base.
        // base 1/7, size 30001 = tier0(25600) + tier1(4401):
        //   numerator-only sum S = 25600 + floor-free(4401*6/5)
        //     = 25600 + 26406/5 = 30881 + 1/5  (acc_whole=30881, frac=1/5)
        //   fee = floor(S / 7) = floor(154406 / 35) = floor(4411.6…) = 4411
        assert_eq!(calculate_ref_script_tiered_fee_rational(1, 7, 30_001), 4411);

        // Degenerate guards: zero numerator or zero denominator → 0 fee.
        assert_eq!(calculate_ref_script_tiered_fee_rational(0, 1, 100_000), 0);
        assert_eq!(calculate_ref_script_tiered_fee_rational(15, 0, 100_000), 0);
    }

    // ===================================================================
    //  Coverage Sprint: Auxiliary data hash tests
    // ===================================================================

    /// Auxiliary data hash present without auxiliary data → error type check.
    #[test]
    fn test_aux_data_hash_without_data_error_variant() {
        let utxo_set = UtxoSet::new();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([1u8; 32]));
        tx.body.auxiliary_data_hash = Some(Hash32::from_bytes([0xAB; 32]));
        tx.auxiliary_data = None;
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 200, None);
        assert!(result.is_err(), "Hash without data must be rejected");
        if let Err(errors) = result {
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::AuxiliaryDataHashWithoutData)),
                "Expected AuxiliaryDataHashWithoutData error"
            );
        }
    }

    /// Auxiliary data present without hash → error variant check.
    #[test]
    fn test_aux_data_without_hash_error_variant() {
        let utxo_set = UtxoSet::new();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([2u8; 32]));
        tx.body.auxiliary_data_hash = None;
        tx.auxiliary_data = Some(AuxiliaryData {
            metadata: std::collections::BTreeMap::new(),
            native_scripts: vec![],
            plutus_v1_scripts: vec![],
            plutus_v2_scripts: vec![],
            plutus_v3_scripts: vec![],
            plutus_v4_scripts: Vec::new(),
            raw_cbor: None,
        });
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 200, None);
        assert!(result.is_err(), "Data without hash must be rejected");
        if let Err(errors) = result {
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::AuxiliaryDataWithoutHash)),
                "Expected AuxiliaryDataWithoutHash error"
            );
        }
    }

    /// Both auxiliary data and hash absent → valid (no error from this rule).
    #[test]
    fn test_auxiliary_data_both_absent_ok() {
        let utxo_set = UtxoSet::new();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([3u8; 32]));
        tx.body.auxiliary_data_hash = None;
        tx.auxiliary_data = None;
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 200, None);
        // May fail for other reasons (no inputs), but should NOT have aux data errors
        if let Err(errors) = result {
            assert!(
                !errors.iter().any(|e| matches!(
                    e,
                    ValidationError::AuxiliaryDataHashWithoutData
                        | ValidationError::AuxiliaryDataWithoutHash
                )),
                "No auxiliary data errors expected when both absent"
            );
        }
    }

    /// Empty PostAlonzo aux data (empty metadata map + no scripts) with hash → valid.
    #[test]
    fn test_auxiliary_data_empty_post_alonzo() {
        let utxo_set = UtxoSet::new();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([4u8; 32]));
        // Empty aux data (like tag(259){})
        let empty_aux = AuxiliaryData {
            metadata: std::collections::BTreeMap::new(),
            native_scripts: vec![],
            plutus_v1_scripts: vec![],
            plutus_v2_scripts: vec![],
            plutus_v3_scripts: vec![],
            plutus_v4_scripts: Vec::new(),
            raw_cbor: None,
        };
        tx.auxiliary_data = Some(empty_aux);
        tx.body.auxiliary_data_hash = Some(Hash32::from_bytes([0xCD; 32]));
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 200, None);
        // Should NOT have AuxiliaryDataHashWithoutData or AuxiliaryDataWithoutHash
        if let Err(errors) = result {
            assert!(
                !errors.iter().any(|e| matches!(
                    e,
                    ValidationError::AuxiliaryDataHashWithoutData
                        | ValidationError::AuxiliaryDataWithoutHash
                )),
                "Empty PostAlonzo aux data with hash should pass consistency check"
            );
        }
    }

    /// Script-only aux data (no metadata, only scripts) with hash → valid consistency.
    #[test]
    fn test_auxiliary_data_script_only() {
        let utxo_set = UtxoSet::new();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([5u8; 32]));
        let script_only_aux = AuxiliaryData {
            metadata: std::collections::BTreeMap::new(),
            native_scripts: vec![],
            plutus_v1_scripts: vec![vec![0x01, 0x02, 0x03]],
            plutus_v2_scripts: vec![],
            plutus_v3_scripts: vec![],
            plutus_v4_scripts: Vec::new(),
            raw_cbor: None,
        };
        tx.auxiliary_data = Some(script_only_aux);
        tx.body.auxiliary_data_hash = Some(Hash32::from_bytes([0xEF; 32]));
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 200, None);
        if let Err(errors) = result {
            assert!(
                !errors.iter().any(|e| matches!(
                    e,
                    ValidationError::AuxiliaryDataHashWithoutData
                        | ValidationError::AuxiliaryDataWithoutHash
                )),
                "Script-only aux data with hash should pass consistency check"
            );
        }
    }

    /// Mixed metadata + script aux data with hash → valid consistency.
    #[test]
    fn test_auxiliary_data_mixed_metadata_and_scripts() {
        use dugite_primitives::transaction::TransactionMetadatum;

        let utxo_set = UtxoSet::new();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([6u8; 32]));
        let mut metadata = std::collections::BTreeMap::new();
        metadata.insert(674, TransactionMetadatum::Text("test".to_string()));
        let mixed_aux = AuxiliaryData {
            metadata,
            native_scripts: vec![],
            plutus_v1_scripts: vec![],
            plutus_v2_scripts: vec![vec![0xAA, 0xBB]],
            plutus_v3_scripts: vec![],
            plutus_v4_scripts: Vec::new(),
            raw_cbor: None,
        };
        tx.auxiliary_data = Some(mixed_aux);
        tx.body.auxiliary_data_hash = Some(Hash32::from_bytes([0xAB; 32]));
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 200, None);
        if let Err(errors) = result {
            assert!(
                !errors.iter().any(|e| matches!(
                    e,
                    ValidationError::AuxiliaryDataHashWithoutData
                        | ValidationError::AuxiliaryDataWithoutHash
                )),
                "Mixed metadata+script aux data with hash should pass consistency check"
            );
        }
    }

    // ===================================================================
    //  Issue #98: Within-block reference script resolution and fee counting
    //  (spending inputs with script_ref contribute to txNonDistinctRefScriptsSize)
    // ===================================================================

    /// Verify that `calculate_ref_script_size` counts scripts from BOTH spending
    /// inputs and reference inputs, matching Haskell's `txNonDistinctRefScriptsSize`.
    ///
    /// Before the fix, the function only iterated `reference_inputs` so any
    /// `script_ref` carried on a spending-input UTxO was silently ignored.
    #[test]
    fn test_ref_script_size_counts_spending_inputs() {
        use super::super::scripts::calculate_ref_script_size;

        let mut utxo_set = UtxoSet::new();
        let script_bytes: Vec<u8> = vec![0xDE, 0xAD, 0xBE, 0xEF]; // 4-byte mock Plutus script

        // Create a spending input whose UTxO carries a PlutusV2 script_ref (4 bytes).
        let spending_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x11u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            spending_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: Some(ScriptRef::PlutusV2(script_bytes.clone())),
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Spending input only — should count the script_ref from the spending UTxO.
        let size_spend_only =
            calculate_ref_script_size(std::slice::from_ref(&spending_input), &[], &utxo_set);
        assert_eq!(
            size_spend_only,
            script_bytes.len() as u64,
            "calculate_ref_script_size must count script_ref from spending inputs"
        );

        // Add a separate reference input with a different script (4 bytes).
        let ref_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x22u8; 32]),
            index: 0,
        };
        let ref_script_bytes: Vec<u8> = vec![0x01, 0x02, 0x03, 0x04]; // 4-byte V1 script
        utxo_set.insert(
            ref_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(2_000_000),
                datum: OutputDatum::None,
                script_ref: Some(ScriptRef::PlutusV1(ref_script_bytes.clone())),
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Both spending input AND reference input — total must be the sum of both script sizes.
        let size_both = calculate_ref_script_size(
            std::slice::from_ref(&spending_input),
            std::slice::from_ref(&ref_input),
            &utxo_set,
        );
        assert_eq!(
            size_both,
            script_bytes.len() as u64 + ref_script_bytes.len() as u64,
            "calculate_ref_script_size must sum scripts from both inputs and reference_inputs"
        );

        // Neither input — should be zero.
        let size_empty = calculate_ref_script_size(&[], &[], &utxo_set);
        assert_eq!(size_empty, 0, "Empty inputs must yield size 0");
    }

    /// Verify that `compute_min_fee` includes script_ref bytes from SPENDING inputs
    /// in the tiered reference-script fee component.
    ///
    /// A transaction that SPENDS a UTxO carrying a PlutusV2 script_ref must pay a
    /// tiered fee for those script bytes, even though the script is not in
    /// `reference_inputs`.  The fix adds `tx.body.inputs` to the size scan.
    #[test]
    fn test_min_fee_includes_spending_input_script_ref() {
        let mut utxo_set = UtxoSet::new();

        // 500-byte PlutusV2 script embedded in the spending-input UTxO.
        let script_bytes: Vec<u8> = vec![0xABu8; 500];

        let spending_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x33u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            spending_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: Some(ScriptRef::PlutusV2(script_bytes)),
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Build a minimal transaction spending that input (no reference inputs).
        let tx = make_simple_tx(spending_input, 9_500_000, 200_000);
        // No reference_inputs — the script_ref lives on the spending UTxO.
        assert!(tx.body.reference_inputs.is_empty());

        let params = ProtocolParameters::mainnet_defaults();
        let fee_with_ref = compute_min_fee(&tx, &utxo_set, &params, 300).0;

        // For comparison, compute the fee as if the spending input had no script_ref.
        let mut utxo_set_no_script = UtxoSet::new();
        let plain_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x44u8; 32]),
            index: 0,
        };
        utxo_set_no_script.insert(
            plain_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let tx_plain = make_simple_tx(plain_input, 9_500_000, 200_000);
        let fee_without_ref = compute_min_fee(&tx_plain, &utxo_set_no_script, &params, 300).0;

        assert!(
            fee_with_ref > fee_without_ref,
            "Min fee must be higher when the spending input carries a script_ref: \
             fee_with_ref={fee_with_ref}, fee_without_ref={fee_without_ref}"
        );
    }

    /// Verify that a minting transaction can succeed when the minting policy script
    /// lives in a UTxO that was produced by a PRIOR transaction in the same block.
    ///
    /// This is the within-block reference-script scenario: tx[0] produces a UTxO
    /// with a `script_ref`; tx[1] uses that UTxO as a `reference_input` to satisfy
    /// the minting policy check in Rule 3c.  The sequential `apply_block` loop
    /// ensures `self.utxo_set` contains tx[0]'s outputs when tx[1] is validated.
    ///
    /// We test the underlying mechanism directly: insert the script-bearing UTxO into
    /// the UTxO set before running validation, confirming the lookup succeeds.
    #[test]
    fn test_within_block_ref_script_for_minting_resolution() {
        let mut utxo_set = UtxoSet::new();

        // The minting policy native script. It is EVALUATED even though it is
        // supplied by reference (Haskell `validateFailedBabbageScripts` filters
        // `scriptsProvided`, which includes reference scripts), so its key must
        // really sign. An arbitrary `[0x7F; 32]` key hash used to stand here and
        // pinned a false accept: the policy was unsatisfiable and the tx passed.
        let signer = dugite_crypto::keys::PaymentSigningKey::from_bytes(&[0x7Fu8; 32]).unwrap();
        let native_script =
            NativeScript::ScriptPubkey(signer.verification_key().hash().to_hash32_padded());
        let script_hash = compute_script_ref_hash(&ScriptRef::native(native_script.clone()));

        // Spending input — the UTxO that the minting transaction actually spends.
        let spending_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xAAu8; 32]),
            index: 0,
        };
        utxo_set.insert(
            spending_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // The script-bearing UTxO — this simulates a UTxO created by a prior tx in
        // the same block and subsequently visible via `self.utxo_set`.
        let script_utxo_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xBBu8; 32]),
            index: 0,
        };
        utxo_set.insert(
            script_utxo_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(2_000_000),
                datum: OutputDatum::None,
                script_ref: Some(ScriptRef::native(native_script.clone())),
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Build the minting transaction: mint 10 tokens under the policy,
        // use the script UTxO as a reference input.
        let asset = AssetName(b"MINTED".to_vec());
        let mut mint_map: BTreeMap<dugite_primitives::hash::PolicyId, BTreeMap<AssetName, i64>> =
            BTreeMap::new();
        mint_map
            .entry(script_hash)
            .or_default()
            .insert(asset.clone(), 10);

        let mut tx = make_simple_tx(spending_input, 9_800_000, 200_000);
        tx.body.mint = mint_map;
        tx.body.reference_inputs = vec![script_utxo_input];
        // Add the minted tokens to the output so multi-asset conservation holds.
        tx.body.outputs[0]
            .value
            .multi_asset
            .entry(script_hash)
            .or_default()
            .insert(asset, 10);

        let params = ProtocolParameters::mainnet_defaults();
        // Control: unsigned, the reference policy is found AND evaluated, and fails.
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None).unwrap_err();
        assert!(
            errors.iter().any(
                |e| matches!(e, ValidationError::NativeScriptFailed { hashes }
                if *hashes == vec![script_hash.to_hex()])
            ),
            "an unsigned reference policy must fail evaluation: {errors:?}"
        );
        tx.witness_set.vkey_witnesses.push(VKeyWitness {
            vkey: signer.verification_key().to_bytes().to_vec(),
            signature: signer.sign(tx.hash.as_bytes()),
        });
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);

        assert!(
            result.is_ok(),
            "Minting with a reference-input script_ref from a within-block UTxO must succeed; \
             errors: {:?}",
            result.err()
        );
    }

    /// Mirror of `test_within_block_ref_script_for_minting_resolution` but for
    /// the failure case: the minting policy is NOT available (script_ref not found
    /// in any witness or reference input) → the policy is named as a missing script.
    #[test]
    fn test_minting_without_available_script_names_the_policy() {
        let mut utxo_set = UtxoSet::new();

        // Spending input — no script_ref.
        let spending_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xCCu8; 32]),
            index: 0,
        };
        utxo_set.insert(
            spending_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Use an arbitrary policy ID that has no backing script anywhere.
        let phantom_policy = Hash28::from_bytes([0xFFu8; 28]);
        let asset = AssetName(b"GHOST".to_vec());
        let mut mint_map: BTreeMap<dugite_primitives::hash::PolicyId, BTreeMap<AssetName, i64>> =
            BTreeMap::new();
        mint_map
            .entry(phantom_policy)
            .or_default()
            .insert(asset.clone(), 5);

        let mut tx = make_simple_tx(spending_input, 9_800_000, 200_000);
        tx.body.mint = mint_map;
        // Add the minted tokens to the output so multi-asset conservation holds.
        tx.body.outputs[0]
            .value
            .multi_asset
            .entry(phantom_policy)
            .or_default()
            .insert(asset, 5);

        let params = ProtocolParameters::mainnet_defaults();
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);

        let errors = result.expect_err("no script for the policy");
        assert_eq!(missing_scripts(&errors), [phantom_policy], "{errors:?}");
    }

    /// The script hashes reported as missing, in report order.
    fn missing_scripts(errors: &[ValidationError]) -> Vec<Hash28> {
        errors
            .iter()
            .filter_map(|e| match e {
                ValidationError::MissingScriptWitness(h) => Some(Hash28::from_hex(h).unwrap()),
                _ => None,
            })
            .collect()
    }

    /// Every minting policy without a script is reported, not only the first, next to a
    /// script-locked input's; a policy whose script the transaction provides (from Babbage on by
    /// a reference input, before that in the witness set) is not. The same in each era with
    /// minting: `getMaryScriptsNeeded`, `getMintingScriptsNeeded`.
    #[test]
    fn every_minting_policy_without_a_script_is_named() {
        use dugite_primitives::address::EnterpriseAddress;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::era::Era;
        let script = NativeScript::ScriptAll(vec![]);
        let provided = compute_script_ref_hash(&ScriptRef::native(script.clone()));
        let (first, second, lock) = (
            Hash28::from_bytes([0x01; 28]),
            Hash28::from_bytes([0xFE; 28]),
            Hash28::from_bytes([0x7A; 28]),
        );
        for era in [
            Era::Mary,
            Era::Alonzo,
            Era::Babbage,
            Era::Conway,
            Era::Dijkstra,
        ] {
            let (mut utxo_set, input) = make_simple_utxo_set();
            let mut tx = make_simple_tx(input, 9_800_000, 200_000);
            tx.era = era;
            for policy in [first, provided, second] {
                tx.body
                    .mint
                    .entry(policy)
                    .or_default()
                    .insert(AssetName(b"T".to_vec()), 1);
            }
            let locked = TransactionInput {
                transaction_id: Hash32::from_bytes([0x02; 32]),
                index: 0,
            };
            let mut output = tx.body.outputs[0].clone();
            output.address = Address::Enterprise(EnterpriseAddress {
                network: dugite_primitives::network::NetworkId::Mainnet,
                payment: Credential::Script(lock),
            });
            utxo_set.insert(locked.clone(), output);
            tx.body.inputs.push(locked);
            if era >= Era::Babbage {
                let holder = TransactionInput {
                    transaction_id: Hash32::from_bytes([0x03; 32]),
                    index: 0,
                };
                let mut output = tx.body.outputs[0].clone();
                output.script_ref = Some(ScriptRef::native(script.clone()));
                utxo_set.insert(holder.clone(), output);
                tx.body.reference_inputs.push(holder);
            } else {
                tx.witness_set.native_scripts.push(script.clone());
            }

            let params = ProtocolParameters::mainnet_defaults();
            let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
                .expect_err("three scripts are missing");
            let mut missing = missing_scripts(&errors);
            missing.sort();
            assert_eq!(missing, [first, lock, second], "{era:?}: {errors:?}");
        }
    }

    /// Verify that `calculate_ref_script_size` correctly handles the non-distinct
    /// (no deduplication) counting when the same script_ref appears in multiple UTxOs.
    ///
    /// Haskell: `txNonDistinctRefScriptsSize` — "non-distinct" means each UTxO
    /// contributes its script size independently even if two UTxOs carry identical
    /// script bytes.
    #[test]
    fn test_ref_script_size_non_distinct_no_dedup() {
        use super::super::scripts::calculate_ref_script_size;

        let script_bytes: Vec<u8> = vec![0x01u8; 100]; // 100-byte script

        let mut utxo_set = UtxoSet::new();

        // Two inputs that carry the SAME 100-byte Plutus V2 script.
        let input_a = TransactionInput {
            transaction_id: Hash32::from_bytes([0x10u8; 32]),
            index: 0,
        };
        let input_b = TransactionInput {
            transaction_id: Hash32::from_bytes([0x20u8; 32]),
            index: 0,
        };
        for inp in [input_a.clone(), input_b.clone()] {
            utxo_set.insert(
                inp,
                TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(1_000_000),
                    datum: OutputDatum::None,
                    script_ref: Some(ScriptRef::PlutusV2(script_bytes.clone())),
                    is_legacy: false,
                    raw_cbor: None,
                },
            );
        }

        // Both inputs carry the same 100-byte script → total must be 200 (not 100).
        let size = calculate_ref_script_size(&[input_a], &[input_b], &utxo_set);
        assert_eq!(
            size, 200,
            "Non-distinct counting: identical scripts in two UTxOs must each contribute \
             their full byte size (2 × 100 = 200)"
        );
    }

    // =========================================================================
    // Bug C5: Collateral percentage ceiling division
    // =========================================================================

    /// Bug C5: Haskell uses ceiling(fee * pct / 100), not truncating division.
    ///
    /// fee=101, pct=150: exact = 151.5 → required = 152 (ceiling), not 151 (truncating).
    /// A collateral of exactly 151 lovelace should be rejected; 152 should pass.
    #[test]
    fn test_collateral_minimum_exact_ceiling() {
        use super::super::collateral::check_collateral;

        let mut utxo_set = UtxoSet::new();

        // A collateral UTxO that provides exactly the truncated value (151), which
        // is one less than the correct ceiling (152).  Must be rejected.
        let col_input_low = TransactionInput {
            transaction_id: Hash32::from_bytes([0xC1; 32]),
            index: 0,
        };
        utxo_set.insert(
            col_input_low.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                // Exactly 151 — truncating division would (wrongly) accept this.
                value: Value::lovelace(151),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // A collateral UTxO that provides exactly the ceiling (152).  Must pass.
        let col_input_ok = TransactionInput {
            transaction_id: Hash32::from_bytes([0xC2; 32]),
            index: 0,
        };
        utxo_set.insert(
            col_input_ok.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(152),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Build a minimal protocol parameters struct with the test values.
        let mut params = ProtocolParameters::mainnet_defaults();
        params.collateral_percentage = 150;

        // Build a minimal transaction body with fee = 101.
        // We only need the fields read by check_collateral; the rest are ignored.
        let spend_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xA0; 32]),
            index: 0,
        };
        let make_tx = |col: TransactionInput| -> Transaction {
            let mut tx = make_simple_tx(spend_input.clone(), 0, 101);
            tx.body.collateral = vec![col];
            tx
        };

        // --- collateral = 151 (truncating would accept; ceiling must reject) ---
        let tx_low = make_tx(col_input_low);
        let mut errors_low: Vec<ValidationError> = Vec::new();
        check_collateral(&tx_low, &utxo_set, &params, &mut errors_low);
        assert!(
            errors_low.iter().any(|e| matches!(
                e,
                ValidationError::InsufficientCollateral {
                    balance: 151,
                    required: 152,
                }
            )),
            "Collateral of 151 should fail with ceiling(101*150/100)=152: {errors_low:?}"
        );

        // --- collateral = 152 (exactly the ceiling; must pass) ---
        let tx_ok = make_tx(col_input_ok);
        let mut errors_ok: Vec<ValidationError> = Vec::new();
        check_collateral(&tx_ok, &utxo_set, &params, &mut errors_ok);
        let collateral_errors: Vec<_> = errors_ok
            .iter()
            .filter(|e| matches!(e, ValidationError::InsufficientCollateral { .. }))
            .collect();
        assert!(
            collateral_errors.is_empty(),
            "Collateral of 152 should satisfy ceiling(101*150/100)=152: {errors_ok:?}"
        );
    }

    /// Verify the formula handles exact multiples (no rounding required).
    /// fee=100, pct=150: exact = 150.0 → ceiling = 150.
    #[test]
    fn test_collateral_minimum_no_rounding_needed() {
        use super::super::collateral::check_collateral;

        let mut utxo_set = UtxoSet::new();
        let col_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xD1; 32]),
            index: 0,
        };
        utxo_set.insert(
            col_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(150),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let mut params = ProtocolParameters::mainnet_defaults();
        params.collateral_percentage = 150;
        let spend_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xA1; 32]),
            index: 0,
        };
        let mut tx = make_simple_tx(spend_input, 0, 100);
        tx.body.collateral = vec![col_input];
        let mut errors: Vec<ValidationError> = Vec::new();
        check_collateral(&tx, &utxo_set, &params, &mut errors);
        let insuff: Vec<_> = errors
            .iter()
            .filter(|e| matches!(e, ValidationError::InsufficientCollateral { .. }))
            .collect();
        assert!(
            insuff.is_empty(),
            "fee=100, pct=150, collateral=150: ceiling(150.0)=150 should pass: {errors:?}"
        );
    }

    // =========================================================================
    // Bug C5 extra: collateral_return interacts correctly with ceiling arithmetic
    // =========================================================================

    /// Verifies that collateral_return is subtracted before the ceiling check.
    ///
    /// col_input provides 300 lovelace, collateral_return takes 148 back,
    /// effective = 152.  With fee=101 and pct=150, ceiling(151.5)=152 must pass.
    /// If effective were 151 (e.g., return=149) the check must reject.
    #[test]
    fn test_collateral_return_reduces_effective_collateral_ceiling() {
        use super::super::collateral::check_collateral;

        let mut utxo_set = UtxoSet::new();
        let col_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xE0; 32]),
            index: 0,
        };
        utxo_set.insert(
            col_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(300),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let mut params = ProtocolParameters::mainnet_defaults();
        params.collateral_percentage = 150;

        let spend_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xA2; 32]),
            index: 0,
        };

        // effective = 300 - 148 = 152 → ceiling(101*150/100) = 152 → must pass
        let mut tx_pass = make_simple_tx(spend_input.clone(), 0, 101);
        tx_pass.body.collateral = vec![col_input.clone()];
        tx_pass.body.collateral_return = Some(TransactionOutput {
            address: crate::byron_fixture::address(),
            value: Value::lovelace(148),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        });
        let mut errors_pass: Vec<ValidationError> = Vec::new();
        check_collateral(&tx_pass, &utxo_set, &params, &mut errors_pass);
        assert!(
            !errors_pass
                .iter()
                .any(|e| matches!(e, ValidationError::InsufficientCollateral { .. })),
            "effective=152 should pass ceiling check: {errors_pass:?}"
        );

        // effective = 300 - 149 = 151 → ceiling(101*150/100) = 152 → must fail
        let mut tx_fail = make_simple_tx(spend_input, 0, 101);
        tx_fail.body.collateral = vec![col_input];
        tx_fail.body.collateral_return = Some(TransactionOutput {
            address: crate::byron_fixture::address(),
            value: Value::lovelace(149),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        });
        let mut errors_fail: Vec<ValidationError> = Vec::new();
        check_collateral(&tx_fail, &utxo_set, &params, &mut errors_fail);
        assert!(
            errors_fail.iter().any(|e| matches!(
                e,
                ValidationError::InsufficientCollateral {
                    balance: 151,
                    required: 152,
                }
            )),
            "effective=151 should fail ceiling check: {errors_fail:?}"
        );
    }

    // =========================================================================
    // Bug C1: Missing Reward redeemer for script-locked withdrawals
    // =========================================================================

    /// Constructs a transaction that has a script-locked withdrawal but no
    /// matching Reward redeemer.  Must be rejected with MissingRedeemer { tag:
    /// "Reward", .. }.
    ///
    /// Reward address format: [0xF0, script_hash_bytes[0..28]]
    #[test]
    fn test_script_withdrawal_missing_reward_redeemer() {
        use super::super::collateral::check_script_redeemers;

        // Derive hash from actual Plutus V2 script so script_versions contains it.
        let plutus_script = vec![0xABu8];
        let script_hash = dugite_primitives::hash::blake2b_224_tagged(2, &plutus_script);

        // Reward address: header 0xF0 = script stake credential (no network bit),
        // followed by the 28-byte script hash.
        let mut reward_addr = vec![0xF0u8];
        reward_addr.extend_from_slice(script_hash.as_bytes());

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x10; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Transaction with a script-locked withdrawal but NO Reward redeemer.
        let mut withdrawals = BTreeMap::new();
        withdrawals.insert(reward_addr, Lovelace(1_000_000));

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(9_000_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                }],
                fee: Lovelace(0),
                ttl: None,
                certificates: vec![],
                withdrawals,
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
                plutus_v2_scripts: vec![plutus_script],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                // No Reward redeemer — this is the bug we are testing.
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

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingRedeemer { tag, index: 0, .. } if tag == "Reward")),
            "Expected MissingRedeemer {{ tag: Reward, index: 0 }}, got: {errors:?}"
        );
    }

    /// A script-locked withdrawal WITH a matching Reward redeemer must not
    /// produce a MissingRedeemer error.
    #[test]
    fn test_script_withdrawal_with_reward_redeemer_ok() {
        use super::super::collateral::check_script_redeemers;

        let script_hash = Hash28::from_bytes([0xCC; 28]);
        let mut reward_addr = vec![0xF0u8];
        reward_addr.extend_from_slice(script_hash.as_bytes());

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x11; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let mut withdrawals = BTreeMap::new();
        withdrawals.insert(reward_addr, Lovelace(1_000_000));

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(9_000_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                }],
                fee: Lovelace(0),
                ttl: None,
                certificates: vec![],
                withdrawals,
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
                plutus_v2_scripts: vec![vec![0xAB]],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                // Reward redeemer at index 0 — matches the single withdrawal.
                redeemers: vec![Redeemer {
                    tag: RedeemerTag::Reward,
                    index: 0,
                    data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
                    ex_units: ExUnits {
                        mem: 100,
                        steps: 100,
                    },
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
        };

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        assert!(
            !errors.iter().any(
                |e| matches!(e, ValidationError::MissingRedeemer { tag, .. } if tag == "Reward")
            ),
            "Reward redeemer present; must not produce MissingRedeemer: {errors:?}"
        );
    }

    // =========================================================================
    // Bug C1: Missing Mint redeemer for Plutus minting policies
    // =========================================================================

    /// A Plutus minting policy (V2 script in witness set) without a Mint redeemer
    /// must be rejected with MissingRedeemer { tag: "Mint", index: 0 }.
    #[test]
    fn test_minting_policy_missing_mint_redeemer() {
        use super::super::collateral::check_script_redeemers;

        // Create a fake Plutus V2 script and compute its policy hash.
        let script_bytes: Vec<u8> = vec![0x11, 0x22, 0x33];
        let policy_id = dugite_primitives::hash::blake2b_224_tagged(2, &script_bytes);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x20; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let asset = AssetName::new(b"MyToken".to_vec()).unwrap();
        let mut mint: BTreeMap<dugite_primitives::hash::PolicyId, BTreeMap<AssetName, i64>> =
            BTreeMap::new();
        mint.entry(policy_id).or_default().insert(asset, 100);

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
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
                mint,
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
                // The Plutus V2 script is present in the witness set.
                plutus_v2_scripts: vec![script_bytes],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                // No Mint redeemer — this is the bug we are testing.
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

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        assert!(
            errors.iter().any(
                |e| matches!(e, ValidationError::MissingRedeemer { tag, index: 0, .. } if tag == "Mint")
            ),
            "Expected MissingRedeemer {{ tag: Mint, index: 0 }}, got: {errors:?}"
        );
    }

    /// A Plutus minting policy WITH a matching Mint redeemer must not produce
    /// a MissingRedeemer error.
    #[test]
    fn test_minting_policy_with_mint_redeemer_ok() {
        use super::super::collateral::check_script_redeemers;

        let script_bytes: Vec<u8> = vec![0x11, 0x22, 0x33];
        let policy_id = dugite_primitives::hash::blake2b_224_tagged(2, &script_bytes);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x21; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let asset = AssetName::new(b"MyToken".to_vec()).unwrap();
        let mut mint: BTreeMap<dugite_primitives::hash::PolicyId, BTreeMap<AssetName, i64>> =
            BTreeMap::new();
        mint.entry(policy_id).or_default().insert(asset, 100);

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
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
                mint,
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
                plutus_v2_scripts: vec![script_bytes],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                // Mint redeemer at index 0 — matches the single minting policy.
                redeemers: vec![Redeemer {
                    tag: RedeemerTag::Mint,
                    index: 0,
                    data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
                    ex_units: ExUnits {
                        mem: 100,
                        steps: 100,
                    },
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
        };

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        assert!(
            !errors.iter().any(
                |e| matches!(e, ValidationError::MissingRedeemer { tag, .. } if tag == "Mint")
            ),
            "Mint redeemer present; must not produce MissingRedeemer: {errors:?}"
        );
    }

    /// Two Plutus V2 minting policies in sorted order.  The Mint redeemer at
    /// index 0 must map to the lexicographically-first policy ID, and index 1
    /// to the second.  Missing either redeemer must produce the correct index.
    #[test]
    fn test_mint_redeemer_sorted_index_order() {
        use super::super::collateral::check_script_redeemers;

        // Two different Plutus V2 scripts.  Their policy IDs will be sorted by
        // BTreeMap, so we must ensure the test acknowledges that order.
        let script_a: Vec<u8> = vec![0x01];
        let script_b: Vec<u8> = vec![0xFF];
        let policy_a = dugite_primitives::hash::blake2b_224_tagged(2, &script_a);
        let policy_b = dugite_primitives::hash::blake2b_224_tagged(2, &script_b);

        // Determine which policy comes first in BTreeMap order.
        let (policy_first, policy_second) = if policy_a < policy_b {
            (policy_a, policy_b)
        } else {
            (policy_b, policy_a)
        };

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x30; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let asset = AssetName::new(b"T".to_vec()).unwrap();
        let mut mint: BTreeMap<dugite_primitives::hash::PolicyId, BTreeMap<AssetName, i64>> =
            BTreeMap::new();
        mint.entry(policy_first)
            .or_default()
            .insert(asset.clone(), 1);
        mint.entry(policy_second).or_default().insert(asset, 1);

        // Only a redeemer for index 0 — the second policy (index 1) is missing.
        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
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
                mint,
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
                plutus_v2_scripts: vec![script_a, script_b],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                // Only the first policy has a redeemer.
                redeemers: vec![Redeemer {
                    tag: RedeemerTag::Mint,
                    index: 0,
                    data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
                    ex_units: ExUnits {
                        mem: 100,
                        steps: 100,
                    },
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
        };

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        // The second policy (index 1) is missing a Mint redeemer.
        assert!(
            errors.iter().any(
                |e| matches!(e, ValidationError::MissingRedeemer { tag, index: 1, .. } if tag == "Mint")
            ),
            "Expected MissingRedeemer {{ tag: Mint, index: 1 }}, got: {errors:?}"
        );
        // The first policy (index 0) has a redeemer and must not trigger an error.
        assert!(
            !errors.iter().any(
                |e| matches!(e, ValidationError::MissingRedeemer { tag, index: 0, .. } if tag == "Mint")
            ),
            "Index 0 redeemer present; must not trigger MissingRedeemer: {errors:?}"
        );
    }

    // =========================================================================
    // Bug C1: Two spending inputs — two different Plutus V2 scripts, both with
    // correct Spend redeemers at sorted indices (integration smoke test).
    // =========================================================================

    /// Two script-locked inputs, each locked by a different Plutus V2 script,
    /// both with Spend redeemers at the correct sorted indices.  check_script_redeemers
    /// must not produce any MissingSpendRedeemer or MissingRedeemer error.
    #[test]
    fn test_multi_script_two_spending_inputs() {
        use super::super::collateral::check_script_redeemers;
        use dugite_primitives::address::EnterpriseAddress;
        use dugite_primitives::credentials::Credential;

        // Two fake Plutus V2 scripts with distinct hashes.
        let script_a: Vec<u8> = vec![0xA1, 0xA2];
        let script_b: Vec<u8> = vec![0xB1, 0xB2];
        let hash_a = dugite_primitives::hash::blake2b_224_tagged(2, &script_a);
        let hash_b = dugite_primitives::hash::blake2b_224_tagged(2, &script_b);

        // Two inputs locked by the respective scripts.
        // After sorting by tx_id the order is input_a (0x01…) < input_b (0x02…).
        let input_a = TransactionInput {
            transaction_id: Hash32::from_bytes([0x01; 32]),
            index: 0,
        };
        let input_b = TransactionInput {
            transaction_id: Hash32::from_bytes([0x02; 32]),
            index: 0,
        };

        let mut utxo_set = UtxoSet::new();
        utxo_set.insert(
            input_a.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: dugite_primitives::network::NetworkId::Testnet,
                    payment: Credential::Script(hash_a),
                }),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        utxo_set.insert(
            input_b.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: dugite_primitives::network::NetworkId::Testnet,
                    payment: Credential::Script(hash_b),
                }),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input_a, input_b],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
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
                plutus_v2_scripts: vec![script_a, script_b],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                // Spend redeemers for sorted index 0 (input_a) and index 1 (input_b).
                redeemers: vec![
                    Redeemer {
                        tag: RedeemerTag::Spend,
                        index: 0,
                        data: PlutusData::Integer(num_bigint::BigInt::from(1i64)),
                        ex_units: ExUnits {
                            mem: 100,
                            steps: 100,
                        },
                    },
                    Redeemer {
                        tag: RedeemerTag::Spend,
                        index: 1,
                        data: PlutusData::Integer(num_bigint::BigInt::from(2i64)),
                        ex_units: ExUnits {
                            mem: 100,
                            steps: 100,
                        },
                    },
                ],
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

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        let redeemer_errors: Vec<_> = errors
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    ValidationError::MissingSpendRedeemer { .. }
                        | ValidationError::MissingRedeemer { .. }
                )
            })
            .collect();
        assert!(
            redeemer_errors.is_empty(),
            "Both Spend redeemers present; expected no errors, got: {errors:?}"
        );
    }

    // =========================================================================
    // Bug C3: PlutusV3 non-Unit return value validation (plutus.rs tests)
    // =========================================================================

    // Note: These tests exercise the PlutusV3 Unit-return check indirectly by
    // verifying the `plutus_script_version_map` and `has_any_v3` detection logic
    // in isolation, since constructing a fully-evaluated Plutus V3 transaction
    // requires a valid on-chain CBOR encoding that is not practical to fabricate
    // in a unit test.
    //
    // The full end-to-end V3 behavior is covered by integration tests against
    // the preview testnet (see tests/reward_cross_validation.rs for the pattern).

    /// Verifies that `plutus_script_version_map` correctly identifies V3 scripts
    /// and returns version tag 3 for each.
    #[test]
    fn test_plutus_script_version_map_v3_detection() {
        use super::super::collateral::plutus_script_version_map;

        let script_v1: Vec<u8> = vec![0x11];
        let script_v2: Vec<u8> = vec![0x22];
        let script_v3: Vec<u8> = vec![0x33];

        let hash_v1 = dugite_primitives::hash::blake2b_224_tagged(1, &script_v1);
        let hash_v2 = dugite_primitives::hash::blake2b_224_tagged(2, &script_v2);
        let hash_v3 = dugite_primitives::hash::blake2b_224_tagged(3, &script_v3);

        let mut utxo_set = UtxoSet::new();
        // Minimal tx: one key-locked input, no reference inputs.
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x50; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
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
                plutus_v1_scripts: vec![script_v1],
                plutus_v2_scripts: vec![script_v2],
                plutus_v3_scripts: vec![script_v3],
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

        let map = plutus_script_version_map(&tx, &utxo_set);

        assert_eq!(
            map.get(&hash_v1),
            Some(&1u8),
            "V1 script should map to version 1"
        );
        assert_eq!(
            map.get(&hash_v2),
            Some(&2u8),
            "V2 script should map to version 2"
        );
        assert_eq!(
            map.get(&hash_v3),
            Some(&3u8),
            "V3 script should map to version 3"
        );

        // Verify the has_any_v3 condition used by evaluate_plutus_scripts.
        let has_any_v3 = map.values().any(|v| *v == 3);
        assert!(
            has_any_v3,
            "has_any_v3 must be true when V3 scripts are present"
        );

        // Without V3 scripts, the flag must be false.
        let mut tx_no_v3 = tx.clone();
        tx_no_v3.witness_set.plutus_v3_scripts.clear();
        let map_no_v3 = plutus_script_version_map(&tx_no_v3, &utxo_set);
        let has_v3 = map_no_v3.values().any(|v| *v == 3);
        assert!(
            !has_v3,
            "has_any_v3 must be false when no V3 scripts are present"
        );
    }

    /// When only V1/V2 scripts are present, `plutus_script_version_map` must
    /// return no version-3 entries — the strict Unit check must not fire.
    #[test]
    fn test_plutus_script_version_map_no_v3_no_strict_check() {
        use super::super::collateral::plutus_script_version_map;

        let script_v2: Vec<u8> = vec![0xBB];
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x60; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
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
                plutus_v2_scripts: vec![script_v2],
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

        let map = plutus_script_version_map(&tx, &utxo_set);
        let has_any_v3 = map.values().any(|v| *v == 3);
        assert!(
            !has_any_v3,
            "No V3 scripts present; strict Unit check must not fire: {map:?}"
        );
    }

    // =========================================================================
    // Issue #131 Item 1: Reference script Phase-2 path
    //
    // Verify that check_script_redeemers and collect_plutus_script_hashes
    // correctly handle the case where the Plutus script body lives in a
    // reference input UTxO (script_ref) rather than the witness set.  A
    // Spend redeemer for a script-locked input must be required, and when the
    // Spend redeemer IS present (with the Plutus hash reachable via the
    // reference input), no MissingSpendRedeemer error should fire.
    // =========================================================================

    /// When a Plutus V2 script body lives in a reference input UTxO (as
    /// `script_ref = PlutusV2(bytes)`) and a spending input is locked by the
    /// corresponding script hash, `check_script_redeemers` must require a Spend
    /// redeemer for that input.
    ///
    /// This confirms the Phase-2 reference-script path is wired in correctly:
    /// `collect_plutus_script_hashes` scans reference input UTxOs and registers
    /// the script hash, so the missing-redeemer check applies to it.
    #[test]
    fn test_ref_script_phase2_missing_spend_redeemer() {
        use super::super::collateral::check_script_redeemers;
        use dugite_primitives::address::EnterpriseAddress;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::transaction::ScriptRef;

        // A fake Plutus V2 script stored in a reference input UTxO.
        let plutus_script_bytes: Vec<u8> = vec![0xDE, 0xAD, 0xBE, 0xEF];
        let script_hash = dugite_primitives::hash::blake2b_224_tagged(2, &plutus_script_bytes);

        let mut utxo_set = UtxoSet::new();

        // Spending input locked by the script hash.
        let spend_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x70; 32]),
            index: 0,
        };
        utxo_set.insert(
            spend_input.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: dugite_primitives::network::NetworkId::Testnet,
                    payment: Credential::Script(script_hash),
                }),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Reference input UTxO carrying the Plutus V2 script body.
        let ref_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x71; 32]),
            index: 0,
        };
        utxo_set.insert(
            ref_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(2_000_000),
                datum: OutputDatum::None,
                // The Plutus script body lives here — not in the witness set.
                script_ref: Some(ScriptRef::PlutusV2(plutus_script_bytes)),
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Transaction: spending input locked by script hash, reference input
        // provides the script body.  NO redeemers — this is what we are testing.
        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![spend_input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(4_800_000),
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
                reference_inputs: vec![ref_input],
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
                // Script body NOT in witness set — it's in the reference input.
                plutus_v2_scripts: vec![],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                // No redeemers — must trigger MissingSpendRedeemer.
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

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        // The spending input is locked by a Plutus script whose body is provided
        // via a reference input.  A Spend redeemer is still required — the check
        // must fire even when the script is not in the witness set.
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingSpendRedeemer { index: 0, .. })),
            "Expected MissingSpendRedeemer {{ index: 0 }} for ref-script-locked input, got: {errors:?}"
        );
    }

    /// When a Plutus V2 script body lives in a reference input UTxO and the
    /// transaction includes a matching Spend redeemer, `check_script_redeemers`
    /// must NOT produce a MissingSpendRedeemer error.
    ///
    /// This is the "happy path" for reference-script Phase-2 execution: the
    /// script is provided via a reference input, the Spend redeemer is present,
    /// and the redeemer-check logic correctly accepts the transaction.
    #[test]
    fn test_ref_script_phase2_with_spend_redeemer_ok() {
        use super::super::collateral::check_script_redeemers;
        use dugite_primitives::address::EnterpriseAddress;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::transaction::ScriptRef;

        let plutus_script_bytes: Vec<u8> = vec![0xDE, 0xAD, 0xBE, 0xEF];
        let script_hash = dugite_primitives::hash::blake2b_224_tagged(2, &plutus_script_bytes);

        let mut utxo_set = UtxoSet::new();

        let spend_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x72; 32]),
            index: 0,
        };
        utxo_set.insert(
            spend_input.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: dugite_primitives::network::NetworkId::Testnet,
                    payment: Credential::Script(script_hash),
                }),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let ref_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x73; 32]),
            index: 0,
        };
        utxo_set.insert(
            ref_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(2_000_000),
                datum: OutputDatum::None,
                script_ref: Some(ScriptRef::PlutusV2(plutus_script_bytes)),
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![spend_input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(4_800_000),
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
                reference_inputs: vec![ref_input],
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
                // Spend redeemer at index 0 — matches the single script-locked input.
                redeemers: vec![Redeemer {
                    tag: RedeemerTag::Spend,
                    index: 0,
                    data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
                    ex_units: ExUnits {
                        mem: 100,
                        steps: 100,
                    },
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
        };

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        let spend_errors: Vec<_> = errors
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    ValidationError::MissingSpendRedeemer { .. }
                        | ValidationError::MissingRedeemer { .. }
                )
            })
            .collect();
        assert!(
            spend_errors.is_empty(),
            "Spend redeemer present for ref-script path; expected no redeemer errors, got: {errors:?}"
        );
    }

    // =========================================================================
    // Issue #131 Item 2: Certificate redeemers (Cert tag)
    //
    // Per Haskell's `conwayCertsNeeded`, every certificate whose relevant
    // credential is a script hash requires a Cert redeemer at the certificate's
    // 0-based positional index in the body's certificate list.
    // =========================================================================

    /// A `ConwayStakeDeregistration` certificate with a Script credential and
    /// no Cert redeemer must be rejected with MissingRedeemer { tag: "Cert",
    /// index: 0 }.
    #[test]
    fn test_cert_redeemer_conway_deregistration_missing() {
        use super::super::collateral::check_script_redeemers;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::transaction::Certificate;
        use dugite_primitives::value::Lovelace;

        // Derive hash from actual Plutus V2 script so script_versions contains it.
        let plutus_script = vec![0xAAu8];
        let script_hash = dugite_primitives::hash::blake2b_224_tagged(2, &plutus_script);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x80; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(4_800_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                }],
                fee: Lovelace(200_000),
                ttl: None,
                // Conway deregistration with a Script credential — Cert redeemer required.
                certificates: vec![Certificate::ConwayStakeDeregistration {
                    credential: Credential::Script(script_hash),
                    refund: Lovelace(2_000_000),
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
                plutus_v2_scripts: vec![plutus_script],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                // No Cert redeemer — this is what we are testing.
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

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingRedeemer { tag, index: 0, .. } if tag == "Cert")),
            "Expected MissingRedeemer {{ tag: Cert, index: 0 }} for ConwayStakeDeregistration with Script credential, got: {errors:?}"
        );
    }

    /// A `ConwayStakeDeregistration` with a Script credential and a matching
    /// Cert redeemer at index 0 must NOT produce a MissingRedeemer error.
    #[test]
    fn test_cert_redeemer_conway_deregistration_present_ok() {
        use super::super::collateral::check_script_redeemers;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::transaction::Certificate;
        use dugite_primitives::value::Lovelace;

        let script_hash = Hash28::from_bytes([0xD1; 28]);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x81; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(4_800_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                }],
                fee: Lovelace(200_000),
                ttl: None,
                certificates: vec![Certificate::ConwayStakeDeregistration {
                    credential: Credential::Script(script_hash),
                    refund: Lovelace(2_000_000),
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
                plutus_v2_scripts: vec![vec![0xAA]],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                // Cert redeemer at index 0 — matches the certificate.
                redeemers: vec![Redeemer {
                    tag: RedeemerTag::Cert,
                    index: 0,
                    data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
                    ex_units: ExUnits {
                        mem: 100,
                        steps: 100,
                    },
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
        };

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        assert!(
            !errors.iter().any(
                |e| matches!(e, ValidationError::MissingRedeemer { tag, .. } if tag == "Cert")
            ),
            "Cert redeemer present; must not produce MissingRedeemer: {errors:?}"
        );
    }

    /// A `StakeDeregistration` (pre-Conway) with a Script credential and no
    /// Cert redeemer must be rejected.  Pre-Conway deregistration also requires
    /// a Cert redeemer when the credential is a script hash.
    #[test]
    fn test_cert_redeemer_pre_conway_deregistration_missing() {
        use super::super::collateral::check_script_redeemers;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::transaction::Certificate;

        // Derive hash from actual Plutus V2 script so script_versions contains it.
        let plutus_script = vec![0xBBu8];
        let script_hash = dugite_primitives::hash::blake2b_224_tagged(2, &plutus_script);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x82; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(4_800_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                }],
                fee: Lovelace(200_000),
                ttl: None,
                certificates: vec![Certificate::StakeDeregistration(Credential::Script(
                    script_hash,
                ))],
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
                plutus_v2_scripts: vec![plutus_script],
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

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingRedeemer { tag, index: 0, .. } if tag == "Cert")),
            "Expected MissingRedeemer {{ tag: Cert, index: 0 }} for StakeDeregistration with Script credential, got: {errors:?}"
        );
    }

    /// A `StakeRegistration` with a Script credential must NOT require a Cert
    /// redeemer — registrations are always permitted without a script witness.
    #[test]
    fn test_cert_redeemer_registration_no_redeemer_required() {
        use super::super::collateral::check_script_redeemers;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::transaction::Certificate;

        let script_hash = Hash28::from_bytes([0xD3; 28]);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x83; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(4_800_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                }],
                fee: Lovelace(200_000),
                ttl: None,
                // Registration does not need a redeemer even with a Script credential.
                certificates: vec![Certificate::StakeRegistration(Credential::Script(
                    script_hash,
                ))],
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
                plutus_v2_scripts: vec![vec![0xCC]],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                // No Cert redeemer — registration must not require one.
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

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        assert!(
            !errors.iter().any(
                |e| matches!(e, ValidationError::MissingRedeemer { tag, .. } if tag == "Cert")
            ),
            "StakeRegistration must not require a Cert redeemer, got: {errors:?}"
        );
    }

    /// A Conway `ConwayStakeRegistration` (deposit-bearing `RegDepositTxCert`,
    /// CBOR tag 7) with a SCRIPT credential REQUIRES a Cert redeemer — unlike the
    /// legacy no-deposit `StakeRegistration`, the deposit form carries a script
    /// witness. Haskell `getScriptWitnessConwayTxCert`:
    ///   `ConwayRegCert cred (SJust _) -> credScriptHash cred`.
    ///
    /// Without the matching Cert redeemer the tx must be rejected with
    /// `MissingRedeemer { tag: "Cert", index: 0 }`; with one present (covered by
    /// the converse check below) it must NOT appear as an `ExtraRedeemer`.
    ///
    /// Regression for the Conway ValidateAll `ExtraRedeemer(Cert)` divergence
    /// observed on mainnet tx
    /// fe8da9ad24251e3a5eba8efb6f7294e72a9820b5bd45c779365877f51a003118
    /// (deposit-bearing registration of a script-credential stake key).
    #[test]
    fn test_cert_redeemer_conway_deposit_registration_script_requires_redeemer() {
        use super::super::collateral::{check_extra_redeemers, check_script_redeemers};
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::transaction::Certificate;
        use dugite_primitives::value::Lovelace;

        // Derive the credential hash from the actual Plutus V2 script so the
        // version map recognises it as a Plutus (version > 0) credential.
        let plutus_script = vec![0xC7u8];
        let script_hash = dugite_primitives::hash::blake2b_224_tagged(2, &plutus_script);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x84; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let make_tx = |redeemers: Vec<Redeemer>| Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input.clone()],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(4_800_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                }],
                fee: Lovelace(200_000),
                ttl: None,
                certificates: vec![Certificate::ConwayStakeRegistration {
                    credential: Credential::Script(script_hash),
                    deposit: Lovelace(2_000_000),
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
                plutus_v2_scripts: vec![plutus_script.clone()],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                redeemers,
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

        // Case 1 — missing redeemer: must be rejected with MissingRedeemer.
        let tx_missing = make_tx(vec![]);
        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx_missing,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx_missing, &utxo_set),
            9,
            &mut errors,
        );
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::MissingRedeemer { tag, index: 0, .. } if tag == "Cert"
            )),
            "deposit-bearing ConwayStakeRegistration with Script credential must \
             require a Cert redeemer, got: {errors:?}"
        );

        // Case 2 — redeemer present: must NOT be flagged as an ExtraRedeemer.
        let tx_present = make_tx(vec![Redeemer {
            tag: RedeemerTag::Cert,
            index: 0,
            data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
            ex_units: ExUnits {
                mem: 100,
                steps: 100,
            },
        }]);
        let mut extra_errors: Vec<ValidationError> = Vec::new();
        check_extra_redeemers(
            &tx_present,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx_present, &utxo_set),
            9,
            &mut extra_errors,
        );
        assert!(
            !extra_errors.iter().any(|e| matches!(
                e,
                ValidationError::ExtraRedeemer { tag, .. } if tag == "Cert"
            )),
            "Cert redeemer matching a deposit-bearing ConwayStakeRegistration must \
             not be reported as extra, got: {extra_errors:?}"
        );
    }

    /// A `StakeDeregistration` with a VerificationKey credential must NOT
    /// require a Cert redeemer — only Script credentials need redeemers.
    #[test]
    fn test_cert_redeemer_key_credential_no_redeemer_required() {
        use super::super::collateral::check_script_redeemers;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::transaction::Certificate;

        let key_hash = Hash28::from_bytes([0xD4; 28]);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x84; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(4_800_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                }],
                fee: Lovelace(200_000),
                ttl: None,
                // Deregistration with VKey credential — redeemer not needed.
                certificates: vec![Certificate::StakeDeregistration(
                    Credential::VerificationKey(key_hash),
                )],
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
                // No Cert redeemer — VKey credential must not require one.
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

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        assert!(
            !errors.iter().any(
                |e| matches!(e, ValidationError::MissingRedeemer { tag, .. } if tag == "Cert")
            ),
            "VerificationKey credential must not require a Cert redeemer, got: {errors:?}"
        );
    }

    /// Three certificates in order:
    ///   0: StakeRegistration(Script)  — no redeemer required
    ///   1: ConwayStakeDeregistration(Script)  — Cert redeemer at index 1 required
    ///   2: StakeDelegation(Script)  — Cert redeemer at index 2 required
    ///
    /// Only the redeemer for index 1 is provided.  The check must fire for
    /// index 2 only, and must NOT fire for index 0 or index 1.
    #[test]
    fn test_cert_redeemer_positional_index_mixed_certs() {
        use super::super::collateral::check_script_redeemers;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::transaction::Certificate;
        use dugite_primitives::value::Lovelace;

        // Derive hashes from actual Plutus scripts so script_versions contains both.
        let script_a = vec![0xDDu8];
        let script_b = vec![0xDEu8];
        let hash_a = dugite_primitives::hash::blake2b_224_tagged(2, &script_a);
        let hash_b = dugite_primitives::hash::blake2b_224_tagged(2, &script_b);
        let pool_hash = Hash28::from_bytes([0xD7; 28]);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x85; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(9_800_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                }],
                fee: Lovelace(200_000),
                ttl: None,
                certificates: vec![
                    // Index 0: registration — no redeemer required even for Script.
                    Certificate::StakeRegistration(Credential::Script(hash_a)),
                    // Index 1: deregistration with Script — Cert redeemer at index 1 needed.
                    Certificate::ConwayStakeDeregistration {
                        credential: Credential::Script(hash_a),
                        refund: Lovelace(2_000_000),
                    },
                    // Index 2: delegation with Script — Cert redeemer at index 2 needed.
                    Certificate::StakeDelegation {
                        credential: Credential::Script(hash_b),
                        pool_hash,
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
                plutus_v2_scripts: vec![script_a, script_b],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                // Only cert index 1 has a redeemer.  Index 2 is missing.
                redeemers: vec![Redeemer {
                    tag: RedeemerTag::Cert,
                    index: 1,
                    data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
                    ex_units: ExUnits {
                        mem: 100,
                        steps: 100,
                    },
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
        };

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        // Index 2 (StakeDelegation with Script) must fire.
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingRedeemer { tag, index: 2, .. } if tag == "Cert")),
            "Expected MissingRedeemer {{ tag: Cert, index: 2 }} for StakeDelegation, got: {errors:?}"
        );

        // Index 0 (StakeRegistration) must NOT fire.
        assert!(
            !errors.iter().any(
                |e| matches!(e, ValidationError::MissingRedeemer { tag, index: 0, .. } if tag == "Cert")
            ),
            "StakeRegistration at index 0 must not require a Cert redeemer, got: {errors:?}"
        );

        // Index 1 (ConwayStakeDeregistration) has a redeemer — must NOT fire.
        assert!(
            !errors.iter().any(
                |e| matches!(e, ValidationError::MissingRedeemer { tag, index: 1, .. } if tag == "Cert")
            ),
            "Index 1 has a Cert redeemer; must not trigger MissingRedeemer, got: {errors:?}"
        );
    }

    /// Both `RegDRep` and `UnregDRep` with a Script credential and no Cert
    /// redeemer must be rejected. Haskell `getScriptWitnessConwayTxCert.govWitness`
    /// treats all three DRep gov-certs identically — `ConwayRegDRep cred _ _`,
    /// `ConwayUnRegDRep cred _`, and `ConwayUpdateDRep cred _` each return
    /// `credScriptHash cred` (cardano-ledger-conway-1.23.0.0,
    /// eras/conway/impl/src/Cardano/Ledger/Conway/TxCert.hs), so a Plutus-script
    /// credential on any of them needs a Certifying redeemer.
    #[test]
    fn test_cert_redeemer_drep_reg_and_unreg_both_require() {
        use super::super::collateral::check_script_redeemers;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::transaction::Certificate;
        use dugite_primitives::value::Lovelace;

        // Derive hash from actual Plutus V2 script so script_versions contains it.
        let plutus_script = vec![0xEEu8];
        let drep_script_hash = dugite_primitives::hash::blake2b_224_tagged(2, &plutus_script);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x86; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // --- Part A: RegDRep with Script credential — redeemer REQUIRED ---

        let tx_reg = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input.clone()],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(4_800_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                }],
                fee: Lovelace(200_000),
                ttl: None,
                // DRep registration with a script credential — redeemer required.
                certificates: vec![Certificate::RegDRep {
                    credential: Credential::Script(drep_script_hash),
                    deposit: Lovelace(500_000_000),
                    anchor: None,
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
                plutus_v2_scripts: vec![plutus_script.clone()],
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

        let mut reg_errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx_reg,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx_reg, &utxo_set),
            9,
            &mut reg_errors,
        );

        assert!(
            reg_errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingRedeemer { tag, index: 0, .. } if tag == "Cert")),
            "Expected MissingRedeemer {{ tag: Cert, index: 0 }} for RegDRep with Script credential, got: {reg_errors:?}"
        );

        // --- Part B: UnregDRep with Script credential — redeemer required ---

        let tx_unreg = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(4_800_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                }],
                fee: Lovelace(200_000),
                ttl: None,
                // DRep unregistration — redeemer required.
                certificates: vec![Certificate::UnregDRep {
                    credential: Credential::Script(drep_script_hash),
                    refund: Lovelace(500_000_000),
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
                plutus_v2_scripts: vec![plutus_script],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                // No Cert redeemer — must trigger MissingRedeemer.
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

        let mut unreg_errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx_unreg,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx_unreg, &utxo_set),
            9,
            &mut unreg_errors,
        );

        assert!(
            unreg_errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingRedeemer { tag, index: 0, .. } if tag == "Cert")),
            "Expected MissingRedeemer {{ tag: Cert, index: 0 }} for UnregDRep with Script credential, got: {unreg_errors:?}"
        );
    }

    /// A `CommitteeColdResign` certificate with a Script cold credential and
    /// no Cert redeemer must be rejected.
    #[test]
    fn test_cert_redeemer_committee_cold_resign_missing() {
        use super::super::collateral::check_script_redeemers;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::transaction::Certificate;

        // Derive hash from actual Plutus V2 script so script_versions contains it.
        let plutus_script = vec![0xFFu8];
        let cold_script_hash = dugite_primitives::hash::blake2b_224_tagged(2, &plutus_script);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x87; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(4_800_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                }],
                fee: Lovelace(200_000),
                ttl: None,
                certificates: vec![Certificate::CommitteeColdResign {
                    cold_credential: Credential::Script(cold_script_hash),
                    anchor: None,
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
                plutus_v2_scripts: vec![plutus_script],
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

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingRedeemer { tag, index: 0, .. } if tag == "Cert")),
            "Expected MissingRedeemer {{ tag: Cert, index: 0 }} for CommitteeColdResign with Script cold credential, got: {errors:?}"
        );
    }

    // =========================================================================
    // Vote redeemer tests (Issue #179)
    // =========================================================================

    /// A DRep voter with a Script credential and NO matching Vote redeemer must
    /// produce a `MissingRedeemer { tag: "Vote", index: 0 }` error.
    #[test]
    fn test_vote_redeemer_script_drep_missing() {
        use super::super::collateral::check_script_redeemers;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::transaction::{GovActionId, Vote, Voter, VotingProcedure};

        // Derive hash from actual Plutus V2 script so script_versions contains it.
        let plutus_script = vec![0xE1u8];
        let script_hash = dugite_primitives::hash::blake2b_224_tagged(2, &plutus_script);

        // Build a UTxO with a key-locked input (so Spend redeemer is not needed).
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xA0; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // One DRep voter with a Script credential. No Vote redeemer provided.
        let mut voting_procedures: BTreeMap<Voter, BTreeMap<GovActionId, VotingProcedure>> =
            BTreeMap::new();
        let gov_action_id = GovActionId {
            transaction_id: Hash32::from_bytes([0xB0; 32]),
            action_index: 0,
        };
        let mut votes: BTreeMap<GovActionId, VotingProcedure> = BTreeMap::new();
        votes.insert(
            gov_action_id,
            VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
        voting_procedures.insert(Voter::DRep(Credential::Script(script_hash)), votes);

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(4_800_000),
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
                voting_procedures,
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
                // Include a V2 script — the DRep voter's script credential.
                plutus_v2_scripts: vec![plutus_script],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                // No Vote redeemer — this is what we are testing.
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

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingRedeemer { tag, index: 0, .. } if tag == "Vote")),
            "Expected MissingRedeemer {{ tag: Vote, index: 0 }} for Script DRep voter, got: {errors:?}"
        );
    }

    /// A DRep voter with a Script credential and a matching Vote redeemer at
    /// index 0 must NOT produce a MissingRedeemer error.
    #[test]
    fn test_vote_redeemer_script_drep_present_ok() {
        use super::super::collateral::check_script_redeemers;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::transaction::{GovActionId, Vote, Voter, VotingProcedure};

        let script_hash = Hash28::from_bytes([0xE2; 28]);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xA1; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let mut voting_procedures: BTreeMap<Voter, BTreeMap<GovActionId, VotingProcedure>> =
            BTreeMap::new();
        let gov_action_id = GovActionId {
            transaction_id: Hash32::from_bytes([0xB1; 32]),
            action_index: 0,
        };
        let mut votes: BTreeMap<GovActionId, VotingProcedure> = BTreeMap::new();
        votes.insert(
            gov_action_id,
            VotingProcedure {
                vote: Vote::No,
                anchor: None,
            },
        );
        voting_procedures.insert(Voter::DRep(Credential::Script(script_hash)), votes);

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(4_800_000),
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
                voting_procedures,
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
                plutus_v2_scripts: vec![vec![0xE2]],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                // Vote redeemer at index 0 — matches the script DRep voter.
                redeemers: vec![Redeemer {
                    tag: RedeemerTag::Vote,
                    index: 0,
                    data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
                    ex_units: ExUnits {
                        mem: 100,
                        steps: 100,
                    },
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
        };

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        assert!(
            !errors.iter().any(
                |e| matches!(e, ValidationError::MissingRedeemer { tag, .. } if tag == "Vote")
            ),
            "Vote redeemer present at index 0; must not produce MissingRedeemer: {errors:?}"
        );
    }

    /// A Vote redeemer at the wrong index must produce a MissingRedeemer error
    /// at the correct index (0) even though index 1 has a redeemer.
    #[test]
    fn test_vote_redeemer_wrong_index_rejected() {
        use super::super::collateral::check_script_redeemers;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::transaction::{GovActionId, Vote, Voter, VotingProcedure};

        // Derive hash from actual Plutus V2 script so script_versions contains it.
        let plutus_script = vec![0xE3u8];
        let script_hash = dugite_primitives::hash::blake2b_224_tagged(2, &plutus_script);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xA2; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Script DRep voter is at BTreeMap position 0.
        let mut voting_procedures: BTreeMap<Voter, BTreeMap<GovActionId, VotingProcedure>> =
            BTreeMap::new();
        let gov_action_id = GovActionId {
            transaction_id: Hash32::from_bytes([0xB2; 32]),
            action_index: 0,
        };
        let mut votes: BTreeMap<GovActionId, VotingProcedure> = BTreeMap::new();
        votes.insert(
            gov_action_id,
            VotingProcedure {
                vote: Vote::Abstain,
                anchor: None,
            },
        );
        voting_procedures.insert(Voter::DRep(Credential::Script(script_hash)), votes);

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(4_800_000),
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
                voting_procedures,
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
                plutus_v2_scripts: vec![plutus_script],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                // Redeemer at index 1, but the script voter is at position 0.
                redeemers: vec![Redeemer {
                    tag: RedeemerTag::Vote,
                    index: 1,
                    data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
                    ex_units: ExUnits {
                        mem: 100,
                        steps: 100,
                    },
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
        };

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        // The script voter at index 0 has no redeemer — expect MissingRedeemer.
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingRedeemer { tag, index: 0, .. } if tag == "Vote")),
            "Expected MissingRedeemer {{ tag: Vote, index: 0 }} when only index 1 has a redeemer, got: {errors:?}"
        );
    }

    /// A key-credential DRep voter does NOT require a Vote redeemer — no error
    /// should be produced even without a redeemer.
    #[test]
    fn test_vote_redeemer_key_drep_no_redeemer_required() {
        use super::super::collateral::check_script_redeemers;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::transaction::{GovActionId, Vote, Voter, VotingProcedure};

        // VerificationKey credential — not a script.
        let drep_key_hash = Hash28::from_bytes([0xE4; 28]);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xA3; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let mut voting_procedures: BTreeMap<Voter, BTreeMap<GovActionId, VotingProcedure>> =
            BTreeMap::new();
        let gov_action_id = GovActionId {
            transaction_id: Hash32::from_bytes([0xB3; 32]),
            action_index: 0,
        };
        let mut votes: BTreeMap<GovActionId, VotingProcedure> = BTreeMap::new();
        votes.insert(
            gov_action_id,
            VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
        // VerificationKey credential DRep — redeemer not required.
        voting_procedures.insert(
            Voter::DRep(Credential::VerificationKey(drep_key_hash)),
            votes,
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(4_800_000),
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
                voting_procedures,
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
                plutus_v2_scripts: vec![vec![0xE4]],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                // No Vote redeemer — but none is required for a key-credential voter.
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

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        assert!(
            !errors.iter().any(
                |e| matches!(e, ValidationError::MissingRedeemer { tag, .. } if tag == "Vote")
            ),
            "Key-credential DRep voter must not require a Vote redeemer, got: {errors:?}"
        );
    }

    /// An SPO voter (`StakePool`) never requires a Vote redeemer regardless of
    /// the pool ID hash value — SPOs are always key-based.
    #[test]
    fn test_vote_redeemer_spo_voter_no_redeemer_required() {
        use super::super::collateral::check_script_redeemers;
        use dugite_primitives::transaction::{GovActionId, Vote, Voter, VotingProcedure};

        let pool_id = Hash32::from_bytes([0xE5; 32]);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xA4; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let mut voting_procedures: BTreeMap<Voter, BTreeMap<GovActionId, VotingProcedure>> =
            BTreeMap::new();
        let gov_action_id = GovActionId {
            transaction_id: Hash32::from_bytes([0xB4; 32]),
            action_index: 0,
        };
        let mut votes: BTreeMap<GovActionId, VotingProcedure> = BTreeMap::new();
        votes.insert(
            gov_action_id,
            VotingProcedure {
                vote: Vote::No,
                anchor: None,
            },
        );
        voting_procedures.insert(Voter::StakePool(pool_id), votes);

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(4_800_000),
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
                voting_procedures,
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
                plutus_v2_scripts: vec![vec![0xE5]],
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

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        assert!(
            !errors.iter().any(
                |e| matches!(e, ValidationError::MissingRedeemer { tag, .. } if tag == "Vote")
            ),
            "SPO voter must not require a Vote redeemer, got: {errors:?}"
        );
    }

    // =========================================================================
    // Propose redeemer tests (Issue #179)
    // =========================================================================

    /// A `ParameterChange` proposal with a non-None `policy_hash` and no
    /// matching Propose redeemer must produce `MissingRedeemer { tag: "Propose", index: 0 }`.
    #[test]
    fn test_propose_redeemer_parameter_change_with_policy_hash_missing() {
        use super::super::collateral::check_script_redeemers;
        use dugite_primitives::hash::ScriptHash;
        use dugite_primitives::transaction::{GovAction, ProposalProcedure, ProtocolParamUpdate};

        // The guardrail script must actually be PROVIDED (it is the witness-set
        // script below): `hasExactSetOfRedeemers` only demands a redeemer for a
        // needed purpose whose script is provided and not native (#1288).
        let policy_script_hash: ScriptHash =
            dugite_primitives::hash::blake2b_224_tagged(3, &[0xF1]);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xC0; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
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
                proposal_procedures: vec![ProposalProcedure {
                    deposit: Lovelace(100_000_000),
                    return_addr: vec![0xE0, 0x01, 0x02],
                    gov_action: GovAction::ParameterChange {
                        prev_action_id: None,
                        protocol_param_update: Box::new(ProtocolParamUpdate::default()),
                        policy_hash: Some(policy_script_hash),
                    },
                    anchor: dugite_primitives::transaction::Anchor {
                        url: "https://example.com".to_string(),
                        data_hash: Hash32::from_bytes([0xD0; 32]),
                    },
                }],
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
                // Include the constitutionality script so check_script_redeemers
                // treats this as a Plutus transaction.
                plutus_v3_scripts: vec![vec![0xF1]],
                plutus_v4_scripts: Vec::new(),
                plutus_v2_scripts: vec![],
                plutus_data: vec![],
                // No Propose redeemer — this is what we are testing.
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

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingRedeemer { tag, index: 0, .. } if tag == "Propose")),
            "Expected MissingRedeemer {{ tag: Propose, index: 0 }} for ParameterChange with policy_hash, got: {errors:?}"
        );
    }

    /// A `TreasuryWithdrawals` proposal with a non-None `policy_hash` and no
    /// matching Propose redeemer must produce `MissingRedeemer { tag: "Propose", index: 0 }`.
    #[test]
    fn test_propose_redeemer_treasury_withdrawals_with_policy_hash_missing() {
        use super::super::collateral::check_script_redeemers;
        use dugite_primitives::hash::ScriptHash;
        use dugite_primitives::transaction::{GovAction, ProposalProcedure};

        // The guardrail script must actually be PROVIDED (it is the witness-set
        // script below): `hasExactSetOfRedeemers` only demands a redeemer for a
        // needed purpose whose script is provided and not native (#1288).
        let policy_script_hash: ScriptHash =
            dugite_primitives::hash::blake2b_224_tagged(3, &[0xF3]);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xC1; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // TreasuryWithdrawals with policy_hash set.
        let mut treasury_withdrawals: BTreeMap<Vec<u8>, Lovelace> = BTreeMap::new();
        treasury_withdrawals.insert(vec![0xE1, 0x02, 0x03], Lovelace(500_000_000));

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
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
                proposal_procedures: vec![ProposalProcedure {
                    deposit: Lovelace(100_000_000),
                    return_addr: vec![0xE1, 0x02, 0x03],
                    gov_action: GovAction::TreasuryWithdrawals {
                        withdrawals: treasury_withdrawals,
                        policy_hash: Some(policy_script_hash),
                    },
                    anchor: dugite_primitives::transaction::Anchor {
                        url: "https://example.com/treasury".to_string(),
                        data_hash: Hash32::from_bytes([0xD1; 32]),
                    },
                }],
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
                plutus_v3_scripts: vec![vec![0xF3]],
                plutus_v4_scripts: Vec::new(),
                plutus_v2_scripts: vec![],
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

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingRedeemer { tag, index: 0, .. } if tag == "Propose")),
            "Expected MissingRedeemer {{ tag: Propose, index: 0 }} for TreasuryWithdrawals with policy_hash, got: {errors:?}"
        );
    }

    /// A `ParameterChange` proposal WITHOUT a `policy_hash` does NOT require a
    /// Propose redeemer.
    #[test]
    fn test_propose_redeemer_no_policy_hash_not_required() {
        use super::super::collateral::check_script_redeemers;
        use dugite_primitives::transaction::{GovAction, ProposalProcedure, ProtocolParamUpdate};

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xC2; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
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
                // ParameterChange with policy_hash = None — no redeemer needed.
                proposal_procedures: vec![ProposalProcedure {
                    deposit: Lovelace(100_000_000),
                    return_addr: vec![0xE2, 0x02, 0x03],
                    gov_action: GovAction::ParameterChange {
                        prev_action_id: None,
                        protocol_param_update: Box::new(ProtocolParamUpdate::default()),
                        policy_hash: None,
                    },
                    anchor: dugite_primitives::transaction::Anchor {
                        url: "https://example.com/pchange".to_string(),
                        data_hash: Hash32::from_bytes([0xD2; 32]),
                    },
                }],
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
                plutus_v2_scripts: vec![vec![0xF4]],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                // No Propose redeemer — must not be required when policy_hash is None.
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

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingRedeemer { tag, .. } if tag == "Propose")),
            "ParameterChange without policy_hash must not require a Propose redeemer, got: {errors:?}"
        );
    }

    /// A `HardForkInitiation` proposal never requires a Propose redeemer
    /// regardless of content.
    #[test]
    fn test_propose_redeemer_hard_fork_not_required() {
        use super::super::collateral::check_script_redeemers;
        use dugite_primitives::transaction::{GovAction, ProposalProcedure};

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xC3; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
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
                // HardForkInitiation — no policy_hash, never requires a Propose redeemer.
                proposal_procedures: vec![ProposalProcedure {
                    deposit: Lovelace(100_000_000),
                    return_addr: vec![0xE3, 0x02, 0x03],
                    gov_action: GovAction::HardForkInitiation {
                        prev_action_id: None,
                        protocol_version: (10, 0),
                    },
                    anchor: dugite_primitives::transaction::Anchor {
                        url: "https://example.com/hf".to_string(),
                        data_hash: Hash32::from_bytes([0xD3; 32]),
                    },
                }],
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
                plutus_v2_scripts: vec![vec![0xF5]],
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

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        assert!(
            !errors.iter().any(
                |e| matches!(e, ValidationError::MissingRedeemer { tag, .. } if tag == "Propose")
            ),
            "HardForkInitiation must not require a Propose redeemer, got: {errors:?}"
        );
    }

    /// A `ParameterChange` with `policy_hash` provided WITH a matching Propose
    /// redeemer at index 0 must NOT produce a MissingRedeemer error.
    #[test]
    fn test_propose_redeemer_parameter_change_present_ok() {
        use super::super::collateral::check_script_redeemers;
        use dugite_primitives::hash::ScriptHash;
        use dugite_primitives::transaction::{GovAction, ProposalProcedure, ProtocolParamUpdate};

        let policy_script_hash: ScriptHash = Hash28::from_bytes([0xF6; 28]);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xC4; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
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
                proposal_procedures: vec![ProposalProcedure {
                    deposit: Lovelace(100_000_000),
                    return_addr: vec![0xE4, 0x02, 0x03],
                    gov_action: GovAction::ParameterChange {
                        prev_action_id: None,
                        protocol_param_update: Box::new(ProtocolParamUpdate::default()),
                        policy_hash: Some(policy_script_hash),
                    },
                    anchor: dugite_primitives::transaction::Anchor {
                        url: "https://example.com/ppresent".to_string(),
                        data_hash: Hash32::from_bytes([0xD4; 32]),
                    },
                }],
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
                plutus_v3_scripts: vec![vec![0xF6]],
                plutus_v4_scripts: Vec::new(),
                plutus_v2_scripts: vec![],
                plutus_data: vec![],
                // Propose redeemer at index 0 — matches the ParameterChange proposal.
                redeemers: vec![Redeemer {
                    tag: RedeemerTag::Propose,
                    index: 0,
                    data: PlutusData::Integer(num_bigint::BigInt::from(1i64)),
                    ex_units: ExUnits {
                        mem: 200,
                        steps: 200,
                    },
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
        };

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(
            &tx,
            &utxo_set,
            &super::super::collateral::plutus_script_version_map(&tx, &utxo_set),
            9,
            &mut errors,
        );

        assert!(
            !errors.iter().any(
                |e| matches!(e, ValidationError::MissingRedeemer { tag, .. } if tag == "Propose")
            ),
            "Propose redeemer present at index 0; must not produce MissingRedeemer: {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Issue #758: Native-script-locked input must NOT require a Spend redeemer
    //
    // Haskell's `hasExactSetOfRedeemers` (eras/alonzo/impl/src/Cardano/Ledger/
    // Alonzo/Rules/Utxow.hs) filters `scriptsNeeded` through `scriptsProvided`
    // and only retains entries where `Map.lookup sh provided == Just (PlutusScript _)`.
    // Native-script-locked spending inputs are in `scriptsNeeded` but their hash
    // resolves to `NativeScript _` in `scriptsProvided`, so they are silently
    // excluded from the redeemer requirement.
    //
    // The fixture tx is mainnet epoch 473 slot 119,065,392
    // tx 9d4f2989696024c74bf79fab6a0d5d7c5b7ba75e28de969e41dde6cc482777b2:
    //   - 3 spending inputs; sorted order:
    //     - index 0: 207f1d2f...#0  locked by Plutus V2 script → Spend redeemer at 0
    //     - index 1: 207f1d2f...#2  locked by native multisig (5-of-7) → NO redeemer required
    //     - index 2: d0ada11b...#2  locked by VKey → no redeemer
    //   - Witness set: 1 native script + Plutus V2 scripts (keys 3/4/6) + 1 Spend redeemer at 0
    //   - Dugite's old check_script_redeemers emitted MissingSpendRedeemer{index:1} (false positive)
    // -----------------------------------------------------------------------

    /// A native-script-locked spending input must NOT produce `MissingSpendRedeemer`
    /// even when the transaction also contains Plutus scripts (triggering the
    /// collateral/redeemer path).
    ///
    /// This is a unit test that mirrors the structural bug without the full tx
    /// decode path: we build a UTxO set with two script-locked inputs — one
    /// Plutus V2 and one native (no entry in `plutus_script_version_map`) — and
    /// confirm that only the Plutus one requires a Spend redeemer.
    #[test]
    fn test_native_script_input_no_spend_redeemer_required() {
        use super::super::collateral::{check_script_redeemers, plutus_script_version_map};
        use dugite_primitives::address::EnterpriseAddress;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::network::NetworkId;

        // A fake Plutus V2 script in the witness set.
        let plutus_script_bytes: Vec<u8> = vec![0xDE, 0xAD, 0xBE, 0xEF];
        let plutus_hash = dugite_primitives::hash::blake2b_224_tagged(2, &plutus_script_bytes);

        // A native script hash (NOT in any Plutus map entry).
        let native_hash = Hash28::from_bytes([0xAB; 28]);

        let mut utxo_set = UtxoSet::new();

        // Sorted index 0: Plutus V2 locked — earlier TxId
        let plutus_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x10; 32]),
            index: 0,
        };
        utxo_set.insert(
            plutus_input.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: NetworkId::Testnet,
                    payment: Credential::Script(plutus_hash),
                }),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Sorted index 1: native script locked — later TxId
        let native_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x20; 32]),
            index: 0,
        };
        utxo_set.insert(
            native_input.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: NetworkId::Testnet,
                    payment: Credential::Script(native_hash),
                }),
                value: Value::lovelace(3_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Transaction: Spend redeemer at index 0 (for the Plutus input), but
        // NO Spend redeemer at index 1 (native input does not need one).
        let tx = Transaction {
            era: dugite_primitives::era::Era::Babbage,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![native_input, plutus_input], // order doesn't matter — sorted internally
                outputs: vec![],
                fee: Lovelace(500_000),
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
                direct_deposits: BTreeMap::new(),
                guards: Vec::new(),
            },
            witness_set: TransactionWitnessSet {
                vkey_witnesses: vec![],
                native_scripts: vec![NativeScript::ScriptAll(vec![])], // native script witness (placeholder)
                bootstrap_witnesses: vec![],
                plutus_v1_scripts: vec![],
                plutus_v2_scripts: vec![plutus_script_bytes],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                redeemers: vec![Redeemer {
                    tag: RedeemerTag::Spend,
                    index: 0, // sorted index 0 = Plutus input
                    data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
                    ex_units: ExUnits {
                        mem: 100,
                        steps: 100,
                    },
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
        };

        let versions = plutus_script_version_map(&tx, &utxo_set);
        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(&tx, &utxo_set, &versions, 9, &mut errors);

        // Must produce NO MissingSpendRedeemer at index 1 (native script).
        let missing_at_1 = errors
            .iter()
            .any(|e| matches!(e, ValidationError::MissingSpendRedeemer { index: 1, .. }));
        assert!(
            !missing_at_1,
            "Native-script-locked input at sorted index 1 must NOT require a Spend redeemer, \
             got: {errors:?}"
        );

        // Also must produce NO MissingSpendRedeemer at index 0 (Plutus input has
        // the redeemer at index 0 — redeemer is present, so no error).
        let missing_at_0 = errors
            .iter()
            .any(|e| matches!(e, ValidationError::MissingSpendRedeemer { index: 0, .. }));
        assert!(
            !missing_at_0,
            "Plutus-script-locked input at sorted index 0 has a Spend redeemer; must not error: \
             {errors:?}"
        );
    }

    /// Negative control: a Plutus-script-locked input WITHOUT a Spend redeemer
    /// MUST still produce `MissingSpendRedeemer`.  The fix must not over-narrow.
    #[test]
    fn test_plutus_script_input_missing_spend_redeemer_still_errors() {
        use super::super::collateral::{check_script_redeemers, plutus_script_version_map};
        use dugite_primitives::address::EnterpriseAddress;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::network::NetworkId;

        let plutus_script_bytes: Vec<u8> = vec![0xDE, 0xAD, 0xBE, 0xEF];
        let plutus_hash = dugite_primitives::hash::blake2b_224_tagged(2, &plutus_script_bytes);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x55; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: NetworkId::Testnet,
                    payment: Credential::Script(plutus_hash),
                }),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Transaction with a Plutus V2 script but NO Spend redeemer.
        let tx = Transaction {
            era: dugite_primitives::era::Era::Babbage,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![],
                fee: Lovelace(500_000),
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
                direct_deposits: BTreeMap::new(),
                guards: Vec::new(),
            },
            witness_set: TransactionWitnessSet {
                vkey_witnesses: vec![],
                native_scripts: vec![],
                bootstrap_witnesses: vec![],
                plutus_v1_scripts: vec![],
                plutus_v2_scripts: vec![plutus_script_bytes], // Plutus V2 script present
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                redeemers: vec![], // NO Spend redeemer — this is the bug scenario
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

        let versions = plutus_script_version_map(&tx, &utxo_set);
        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(&tx, &utxo_set, &versions, 9, &mut errors);

        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingSpendRedeemer { index: 0, .. })),
            "Plutus-script-locked input without a Spend redeemer must produce \
             MissingSpendRedeemer{{index:0}}, got: {errors:?}"
        );
    }

    /// Regression test for issue #758: mainnet epoch 473 slot 119,065,392
    /// tx 9d4f2989696024c74bf79fab6a0d5d7c5b7ba75e28de969e41dde6cc482777b2.
    ///
    /// This transaction has three spending inputs where sorted index 1 is locked
    /// by a native multisig script (5-of-7).  The transaction has only one Spend
    /// redeemer at index 0 (for the Plutus V2 input).  Dugite's old
    /// `check_script_redeemers` incorrectly required a Spend redeemer for index 1
    /// (the native-script-locked input), producing a false-positive
    /// `MissingSpendRedeemer{index:1}` that caused the confirmed mainnet block to
    /// fail Phase-1 validation.
    ///
    /// This test constructs a UTxO set that mirrors the on-chain state:
    ///   sorted index 0: 207f1d2f...#0 → Plutus V2 (has Spend redeemer at 0)
    ///   sorted index 1: 207f1d2f...#2 → native multisig 5-of-7 (no redeemer needed)
    ///   sorted index 2: d0ada11b...#2 → VKey (never needs redeemer)
    #[test]
    fn test_issue_758_native_multisig_no_spend_redeemer_required() {
        use super::super::collateral::{check_script_redeemers, plutus_script_version_map};
        use dugite_primitives::address::EnterpriseAddress;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::network::NetworkId;

        // ----------------------------------------------------------------
        // The native multisig script from the witness set:
        // allOf([5 of 7 keys]) = CBOR: 830305878200581c...
        // Hash (blake2b_224 of 0x00 || native_script_cbor):
        //   = 6d0cff12c3d9ef694fd3b17c324ead678fff388fddd6c37db30c5c4e
        // This matches the payment credential of addr1w9kselcjc...
        // (the UTxO at 207f1d2f...#2, confirmed on-chain at epoch 473).
        // ----------------------------------------------------------------
        let native_script_hash = Hash28::from_bytes([
            0x6d, 0x0c, 0xff, 0x12, 0xc3, 0xd9, 0xef, 0x69, 0x4f, 0xd3, 0xb1, 0x7c, 0x32, 0x4e,
            0xad, 0x67, 0x8f, 0xff, 0x38, 0x8f, 0xdd, 0xd6, 0xc3, 0x7d, 0xb3, 0x0c, 0x5c, 0x4e,
        ]);

        // The Plutus V2 script hash for the input at sorted index 0 is not
        // easily derived without the full script bytes, so we use a synthetic
        // Plutus V2 script whose hash we control.  What matters for this test
        // is the presence/absence of a Spend redeemer, not the actual script body.
        let plutus_v2_bytes: Vec<u8> = vec![0xCA, 0xFE, 0xBA, 0xBE];
        let plutus_v2_hash = dugite_primitives::hash::blake2b_224_tagged(2, &plutus_v2_bytes);

        let mut utxo_set = UtxoSet::new();

        // Sorted index 0: 207f1d2f...#0 — Plutus V2 locked (has Spend redeemer at 0).
        // TxId bytes: 207f1d2f3fac9e7d0438176fd898e2c30e7010bb2e4b352c080b71b3250f07ff
        let plutus_txid = Hash32::from_bytes([
            0x20, 0x7f, 0x1d, 0x2f, 0x3f, 0xac, 0x9e, 0x7d, 0x04, 0x38, 0x17, 0x6f, 0xd8, 0x98,
            0xe2, 0xc3, 0x0e, 0x70, 0x10, 0xbb, 0x2e, 0x4b, 0x35, 0x2c, 0x08, 0x0b, 0x71, 0xb3,
            0x25, 0x0f, 0x07, 0xff,
        ]);
        let plutus_input = TransactionInput {
            transaction_id: plutus_txid,
            index: 0,
        };
        utxo_set.insert(
            plutus_input.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: NetworkId::Mainnet,
                    payment: Credential::Script(plutus_v2_hash),
                }),
                value: Value::lovelace(1_197_924),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Sorted index 1: 207f1d2f...#2 — native multisig locked (no redeemer).
        // Same TxId as above, output index 2.
        let native_input = TransactionInput {
            transaction_id: plutus_txid,
            index: 2,
        };
        utxo_set.insert(
            native_input.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: NetworkId::Mainnet,
                    payment: Credential::Script(native_script_hash),
                }),
                value: Value::lovelace(1_181_068),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Sorted index 2: d0ada11b...#2 — VKey locked (never needs a redeemer).
        // TxId: d0ada11b0870a2dfe7d5f3d9651548136172cc7001fd165de638581bdc71601c
        let vkey_input = TransactionInput {
            transaction_id: Hash32::from_bytes([
                0xd0, 0xad, 0xa1, 0x1b, 0x08, 0x70, 0xa2, 0xdf, 0xe7, 0xd5, 0xf3, 0xd9, 0x65, 0x15,
                0x48, 0x13, 0x61, 0x72, 0xcc, 0x70, 0x01, 0xfd, 0x16, 0x5d, 0xe6, 0x38, 0x58, 0x1b,
                0xdc, 0x71, 0x60, 0x1c,
            ]),
            index: 2,
        };
        utxo_set.insert(
            vkey_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(15_618_531),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Transaction mirroring the on-chain structure:
        //   - Spend redeemer at index 0 for the Plutus V2 input
        //   - No Spend redeemer at index 1 (native multisig — correct on-chain)
        let tx = Transaction {
            era: dugite_primitives::era::Era::Babbage,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![vkey_input, plutus_input, native_input], // decoded order; sorted internally
                outputs: vec![],
                fee: Lovelace(542_713),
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
                direct_deposits: BTreeMap::new(),
                guards: Vec::new(),
            },
            witness_set: TransactionWitnessSet {
                vkey_witnesses: vec![],
                // The native multisig script is in the witness set (but NOT Plutus)
                native_scripts: vec![NativeScript::ScriptAll(vec![])], // placeholder — hash not checked here
                bootstrap_witnesses: vec![],
                plutus_v1_scripts: vec![],
                plutus_v2_scripts: vec![plutus_v2_bytes],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                redeemers: vec![Redeemer {
                    tag: RedeemerTag::Spend,
                    index: 0, // sorted index 0 = Plutus V2 input
                    data: PlutusData::Integer(num_bigint::BigInt::from(1i64)),
                    ex_units: ExUnits {
                        mem: 822_303,
                        steps: 339_430_417,
                    },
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
        };

        let versions = plutus_script_version_map(&tx, &utxo_set);

        // The Plutus V2 hash should appear in versions with value 2.
        assert_eq!(
            versions.get(&plutus_v2_hash).copied(),
            Some(2),
            "Plutus V2 hash must be present in script_versions"
        );
        // The native script hash must NOT appear in versions.
        assert!(
            !versions.contains_key(&native_script_hash),
            "Native script hash must NOT appear in script_versions"
        );

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(&tx, &utxo_set, &versions, 9, &mut errors);

        // Primary assertion: no false-positive MissingSpendRedeemer at index 1.
        let false_positive = errors
            .iter()
            .any(|e| matches!(e, ValidationError::MissingSpendRedeemer { index: 1, .. }));
        assert!(
            !false_positive,
            "Issue #758 regression: native-script-locked input at sorted index 1 must NOT \
             require a Spend redeemer; got: {errors:?}"
        );

        // Secondary: the Plutus input at index 0 has its redeemer — no error there.
        let plutus_missing = errors
            .iter()
            .any(|e| matches!(e, ValidationError::MissingSpendRedeemer { index: 0, .. }));
        assert!(
            !plutus_missing,
            "Plutus-script-locked input at sorted index 0 has Spend redeemer; must not error: \
             {errors:?}"
        );

        // Overall: no validation errors expected.
        let spend_errors: Vec<_> = errors
            .iter()
            .filter(|e| matches!(e, ValidationError::MissingSpendRedeemer { .. }))
            .collect();
        assert!(
            spend_errors.is_empty(),
            "Expected no MissingSpendRedeemer errors for this tx, got: {spend_errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Rule 9c: Datum witness completeness tests
    //
    // These tests exercise `datum::check_datum_witnesses` directly (the
    // function that implements Rule 9c), plus edge cases covering all six
    // scenarios mandated by the spec.
    // -----------------------------------------------------------------------

    // Helper: build a script-locked enterprise address from an arbitrary Hash28.
    fn script_enterprise_address(script_hash: Hash28) -> Address {
        use dugite_primitives::address::EnterpriseAddress;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::network::NetworkId;
        Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Testnet,
            payment: Credential::Script(script_hash),
        })
    }

    // Helper: build a VKey-locked enterprise address (for datum tests).
    fn vk_enterprise_address_datum(key_hash: Hash28) -> Address {
        use dugite_primitives::address::EnterpriseAddress;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::network::NetworkId;
        Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Testnet,
            payment: Credential::VerificationKey(key_hash),
        })
    }

    // Helper: compute datum hash = blake2b_256(canonical Plutus CBOR(datum)).
    // MUST use the canonical (indefinite-length-list, chunked-bytes) Plutus
    // `Data` encoding that production `hash_plutus_datum` uses — not the
    // definite-length `encode_plutus_data`, whose hash diverges for any datum
    // with a non-empty list or long byte string.
    fn datum_hash_of(datum: &PlutusData) -> Hash32 {
        let data = dugite_uplc::tx_info_populate::plutus_data_to_data(datum);
        let cbor = data
            .to_cbor()
            .expect("Data::to_cbor is infallible for in-memory data");
        dugite_primitives::hash::blake2b_256(&cbor)
    }

    /// Script-locked input with DatumHash but no matching datum in the witness
    /// set must produce `MissingDatumWitness`.
    #[test]
    fn test_datum_witness_missing_for_script_locked_input() {
        use super::super::datum::check_datum_witnesses;

        let datum = PlutusData::Integer(num_bigint::BigInt::from(42i64));
        let hash = datum_hash_of(&datum);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xA1u8; 32]),
            index: 0,
        };
        // UTxO is script-locked and carries a DatumHash.
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: script_enterprise_address(Hash28::from_bytes([0xAA; 28])),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::DatumHash(hash),
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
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
                // No datum witness supplied — must trigger MissingDatumWitness.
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

        // Script hash [0xAA; 28] is PlutusV1 → datum witness is required.
        let mut script_versions = std::collections::HashMap::new();
        script_versions.insert(Hash28::from_bytes([0xAAu8; 28]), 1u8);

        let mut errors = Vec::new();
        check_datum_witnesses(&tx, &utxo_set, &script_versions, &mut errors);
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingDatumWitness(_))),
            "Expected MissingDatumWitness, got: {errors:?}"
        );
    }

    /// Script-locked input with DatumHash and the matching datum in the witness
    /// set must pass without errors.
    #[test]
    fn test_datum_witness_present_for_script_locked_input_ok() {
        use super::super::datum::check_datum_witnesses;

        let datum = PlutusData::Integer(num_bigint::BigInt::from(42i64));
        let hash = datum_hash_of(&datum);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xA2u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: script_enterprise_address(Hash28::from_bytes([0xBB; 28])),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::DatumHash(hash),
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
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
                // Matching datum supplied — no error expected.
                plutus_data: vec![datum],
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

        // Script hash [0xBB; 28] is PlutusV1 → datum witness is required.
        let mut script_versions = std::collections::HashMap::new();
        script_versions.insert(Hash28::from_bytes([0xBBu8; 28]), 1u8);

        let mut errors = Vec::new();
        check_datum_witnesses(&tx, &utxo_set, &script_versions, &mut errors);
        assert!(errors.is_empty(), "Expected no errors, got: {errors:?}");
    }

    /// Script-locked input with `OutputDatum::InlineDatum` does NOT require a
    /// datum witness — the datum is already embedded in the UTxO itself.
    #[test]
    fn test_datum_witness_inline_datum_no_witness_needed() {
        use super::super::datum::check_datum_witnesses;

        let datum = PlutusData::Integer(num_bigint::BigInt::from(99i64));

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xA3u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: script_enterprise_address(Hash28::from_bytes([0xCC; 28])),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::InlineDatum {
                    data: datum,
                    raw_cbor: None,
                },
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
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
                // No witness datum — inline UTxO datum is sufficient.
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

        let mut errors = Vec::new();
        check_datum_witnesses(
            &tx,
            &utxo_set,
            &std::collections::HashMap::new(),
            &mut errors,
        );
        assert!(
            errors.is_empty(),
            "Expected no errors for inline datum UTxO, got: {errors:?}"
        );
    }

    /// A VKey-locked input with a DatumHash on its UTxO does NOT require a
    /// datum witness — only script-locked inputs need one.
    #[test]
    fn test_datum_witness_non_script_input_datum_hash_no_witness_needed() {
        use super::super::datum::check_datum_witnesses;

        let datum = PlutusData::Bytes(vec![0xDE, 0xAD]);
        let hash = datum_hash_of(&datum);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xA4u8; 32]),
            index: 0,
        };
        // VKey-locked input carrying a DatumHash — unusual but not forbidden.
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: vk_enterprise_address_datum(Hash28::from_bytes([0xDD; 28])),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::DatumHash(hash),
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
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
                // No datum witness — VKey input, none required.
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

        let mut errors = Vec::new();
        check_datum_witnesses(
            &tx,
            &utxo_set,
            &std::collections::HashMap::new(),
            &mut errors,
        );
        assert!(
            errors.is_empty(),
            "Expected no errors for VKey input with DatumHash, got: {errors:?}"
        );
    }

    /// A datum in the witness set whose hash is not referenced by any spending
    /// input UTxO or any transaction output must produce `ExtraDatumWitness`.
    #[test]
    fn test_datum_witness_extra_unreferenced_datum_rejected() {
        use super::super::datum::check_datum_witnesses;

        // Spurious datum — no input or output needs this.
        let spurious = PlutusData::Integer(num_bigint::BigInt::from(12345i64));

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xA5u8; 32]),
            index: 0,
        };
        // Plain VKey-locked input with no datum.
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: vk_enterprise_address_datum(Hash28::from_bytes([0xEE; 28])),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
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
                // Spurious datum not needed by any input or output.
                plutus_data: vec![spurious],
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

        let mut errors = Vec::new();
        check_datum_witnesses(
            &tx,
            &utxo_set,
            &std::collections::HashMap::new(),
            &mut errors,
        );
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::ExtraDatumWitness(_))),
            "Expected ExtraDatumWitness for unreferenced datum, got: {errors:?}"
        );
    }

    /// Both needed datums present and no extras — must pass cleanly.
    #[test]
    fn test_datum_witness_all_needed_present_no_extras_ok() {
        use super::super::datum::check_datum_witnesses;

        let datum_a = PlutusData::Integer(num_bigint::BigInt::from(1i64));
        let datum_b = PlutusData::Bytes(vec![0x01, 0x02, 0x03]);
        let hash_a = datum_hash_of(&datum_a);
        let hash_b = datum_hash_of(&datum_b);

        let mut utxo_set = UtxoSet::new();

        let input_a = TransactionInput {
            transaction_id: Hash32::from_bytes([0xA6u8; 32]),
            index: 0,
        };
        let input_b = TransactionInput {
            transaction_id: Hash32::from_bytes([0xA7u8; 32]),
            index: 0,
        };

        utxo_set.insert(
            input_a.clone(),
            TransactionOutput {
                address: script_enterprise_address(Hash28::from_bytes([0x11; 28])),
                value: Value::lovelace(3_000_000),
                datum: OutputDatum::DatumHash(hash_a),
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        utxo_set.insert(
            input_b.clone(),
            TransactionOutput {
                address: script_enterprise_address(Hash28::from_bytes([0x22; 28])),
                value: Value::lovelace(3_000_000),
                datum: OutputDatum::DatumHash(hash_b),
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input_a, input_b],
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
                // Exactly the two needed datums — no extras.
                plutus_data: vec![datum_a, datum_b],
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

        // Both script hashes [0x11; 28] and [0x22; 28] are PlutusV1 → datum
        // witnesses are required for both inputs.
        let mut script_versions = std::collections::HashMap::new();
        script_versions.insert(Hash28::from_bytes([0x11u8; 28]), 1u8);
        script_versions.insert(Hash28::from_bytes([0x22u8; 28]), 1u8);

        let mut errors = Vec::new();
        check_datum_witnesses(&tx, &utxo_set, &script_versions, &mut errors);
        assert!(
            errors.is_empty(),
            "Expected no errors when all needed datums present, got: {errors:?}"
        );
    }

    /// A transaction output that declares a `DatumHash` makes the corresponding
    /// datum bytes an "allowed supplemental" datum.  Supplying those bytes as a
    /// witness must NOT produce `ExtraDatumWitness`.
    #[test]
    fn test_datum_witness_output_datum_hash_allows_supplemental_witness() {
        use super::super::datum::check_datum_witnesses;

        let datum = PlutusData::List(vec![PlutusData::Integer(num_bigint::BigInt::from(7i64))]);
        let hash = datum_hash_of(&datum);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xA8u8; 32]),
            index: 0,
        };
        // Plain VKey-locked input — no datum witness required for the input.
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: vk_enterprise_address_datum(Hash28::from_bytes([0x33; 28])),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                // Output declares a DatumHash — witness datum is supplemental.
                outputs: vec![TransactionOutput {
                    address: script_enterprise_address(Hash28::from_bytes([0x44; 28])),
                    value: Value::lovelace(4_000_000),
                    datum: OutputDatum::DatumHash(hash),
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                }],
                fee: Lovelace(1_000_000),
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
                // Supplemental datum matching the output's DatumHash.
                plutus_data: vec![datum],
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

        let mut errors = Vec::new();
        check_datum_witnesses(
            &tx,
            &utxo_set,
            &std::collections::HashMap::new(),
            &mut errors,
        );
        assert!(
            errors.is_empty(),
            "Expected no errors for supplemental output datum witness, got: {errors:?}"
        );
    }

    /// A transaction with no datums anywhere (no script inputs, no output datum
    /// hashes, no witness datums) must pass cleanly — nothing to check.
    #[test]
    fn test_datum_witness_no_datums_anywhere_ok() {
        use super::super::datum::check_datum_witnesses;

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xA9u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: vk_enterprise_address_datum(Hash28::from_bytes([0x55; 28])),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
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
            is_valid: true,
            auxiliary_data: None,
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        };

        let mut errors = Vec::new();
        check_datum_witnesses(
            &tx,
            &utxo_set,
            &std::collections::HashMap::new(),
            &mut errors,
        );
        assert!(errors.is_empty(), "Expected no errors, got: {errors:?}");
    }

    // ---------------------------------------------------------------------------
    // Issue #182 — script_data_hash: spending-input script_refs must not be
    // mistakenly flagged as UnexpectedScriptDataHash.
    // ---------------------------------------------------------------------------

    /// Issue #790 (supersedes the #182 fix): a transaction that merely
    /// SPENDS a UTxO carrying a `script_ref` (PlutusV2), without ever
    /// invoking it via a redeemer, does NOT get a pass on an otherwise
    /// junk/unmatched `script_data_hash`. The #182 fix's premise — "the
    /// ref-script byte size contributes to the cost model, so a
    /// script_data_hash is legitimate" — conflated the tiered *fee*
    /// (`txNonDistinctRefScriptsSize`) with the script *integrity hash*
    /// (`mkScriptIntegrity`): a reference script only enters `langViews`
    /// when actually invoked via a redeemer. With no redeemers and no
    /// datums, Haskell's `mkScriptIntegrity` is `SNothing` regardless of
    /// script_refs, so any declared `script_data_hash` is
    /// `PPViewHashesDontMatch` / `UnexpectedScriptDataHash`.
    ///
    /// Also note: prior to the #790(b) fix, `check_script_data_hash` was
    /// gated behind `has_plutus_scripts(tx)` in `validate_transaction`,
    /// which is FALSE for this tx (no witness Plutus scripts, no
    /// redeemers) — so this check never even ran via the full pipeline.
    /// The gate is now unconditional (mirroring `check_malformed_reference_scripts`),
    /// so `UnexpectedScriptDataHash` is reachable end-to-end.
    #[test]
    fn test_issue_182_spending_input_script_ref_still_rejects_unexpected_script_data_hash() {
        let mut utxo_set = UtxoSet::new();

        // Spending input: a UTxO that carries a PlutusV2 script_ref.
        let spending_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xA1u8; 32]),
            index: 0,
        };
        let script_bytes = vec![0xCAu8; 64]; // dummy 64-byte Plutus script
        utxo_set.insert(
            spending_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: Some(ScriptRef::PlutusV2(script_bytes)),
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let params = ProtocolParameters::mainnet_defaults();

        // Build a simple transaction: spend the script-ref-bearing UTxO
        // (never invoked via a redeemer), no inline Plutus scripts in the
        // witness set, but a script_data_hash present in the body.
        let mut tx = make_simple_tx(spending_input, 9_800_000, 200_000);
        tx.body.script_data_hash = Some(Hash32::ZERO);

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);

        assert!(
            result.is_err(),
            "tx with an unused script_ref and a declared script_data_hash must be rejected"
        );
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::UnexpectedScriptDataHash { .. })),
            "Expected UnexpectedScriptDataHash even though the spending input carries an \
             unused script_ref; got: {errors:?}"
        );
    }

    /// Counterpart: verify that `check_script_data_hash` still emits
    /// `UnexpectedScriptDataHash` when a `script_data_hash` is present in the
    /// transaction body but NEITHER spending inputs NOR reference inputs carry
    /// any `script_ref`.
    ///
    /// This test calls `check_script_data_hash` directly (bypassing the
    /// `has_plutus_scripts` gate in `validate_transaction`) because the
    /// `UnexpectedScriptDataHash` branch is only reachable for transactions with
    /// no redeemers, no datums, and no inline Plutus scripts — a configuration
    /// that never satisfies `has_plutus_scripts()` via `validate_transaction`.
    ///
    /// By calling the function directly we confirm that the unit-level logic is
    /// correct: inputs without ref-scripts must not suppress the error.
    #[test]
    fn test_issue_182_no_script_ref_still_rejects_unexpected_script_data_hash() {
        let mut utxo_set = UtxoSet::new();

        // Spending input: plain UTxO with NO script_ref.
        let spending_input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xB2u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            spending_input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None, // no script ref — must still be rejected
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let params = ProtocolParameters::mainnet_defaults();

        // Transaction: spending input present, no redeemers, no datums,
        // no inline Plutus scripts, but script_data_hash is set.
        let mut tx = make_simple_tx(spending_input, 9_800_000, 200_000);
        tx.body.script_data_hash = Some(Hash32::ZERO);
        // Leave witness_set.plutus_v* empty and redeemers empty so the
        // else-if branch inside check_script_data_hash is exercised.

        let mut errors = Vec::new();
        check_script_data_hash(&tx, &utxo_set, &params, None, &mut errors);

        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::UnexpectedScriptDataHash { .. })),
            "Expected UnexpectedScriptDataHash when no ref-scripts exist; got: {errors:?}"
        );
    }

    // ---------------------------------------------------------------------------
    // Issue #186 — Treasury value Phase-1 check
    //
    // Conway LEDGERS rule: when a transaction body declares `currentTreasuryValue`
    // (body field 19), `validate_transaction_with_pools` must reject the transaction
    // if the declared value does not match the `current_treasury` argument.
    //
    // Three sub-cases:
    //   1. Mismatch            → TreasuryValueMismatch
    //   2. Exact match         → no error
    //   3. current_treasury=None → check is skipped entirely (pre-Conway mempool)
    //
    // Reference: Cardano Blueprint LEDGERS flowchart, "submittedTreasuryValue ==
    // currentTreasuryValue" predicate; Haskell `conwayLedgerFn` in
    // `Cardano.Ledger.Conway.Rules.Ledger`.
    // ---------------------------------------------------------------------------

    // ── #1061: treasury-value is gated on Phase2Valid ─────────────────────
    //
    // Haskell `conwayLedgerTransition` runs `validateTreasuryValue` ONLY inside
    // the `isPhase2ValidTxL == Phase2Valid` branch, alongside
    // `validateRefScriptSize`:
    //
    //     if tx ^. isPhase2ValidTxL == Phase2Valid
    //       then do
    //         runTest $ validateTreasuryValue txBody (chainAccountState ^. casTreasuryL)
    //         runTest $ validateRefScriptSize pp (utxoState ^. utxoL) tx
    //
    // dugite ran both unconditionally, so a tx declaring `is_valid: false` was
    // REJECTED where cardano-node ACCEPTS it. False reject — and at block level,
    // refusing a block cardano-node accepts is the #985 symptom class.
    //
    // BOTH directions are asserted. Asserting only the skip would pass trivially
    // if the check had simply been deleted.

    /// The #1061 regression: identical tx to
    /// `test_issue_186_treasury_value_mismatch_rejects` except `is_valid: false`
    /// ⇒ `TreasuryValueMismatch` must NOT fire.
    #[test]
    fn treasury_value_mismatch_skipped_when_phase2_invalid() {
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xD1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;

        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.treasury_value = Some(Lovelace(999));
        // The ONLY difference from the sibling test above.
        tx.is_valid = false;

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            Some(500), // current_treasury — mismatches declared 999
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        if let Err(errors) = result {
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::TreasuryValueMismatch { .. })),
                "TreasuryValueMismatch must be SKIPPED when is_valid=false — Haskell runs \
                 validateTreasuryValue only inside the Phase2Valid branch (#1061); \
                 got: {errors:?}"
            );
        }
    }

    #[test]
    fn test_issue_186_treasury_value_mismatch_rejects() {
        // A tx that declares treasury_value = 999 when the ledger holds 500 must
        // be rejected with TreasuryValueMismatch.
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xD0u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let mut params = ProtocolParameters::mainnet_defaults();
        // mainnet_defaults already sets protocol_version_major = 9 (Conway),
        // confirming the treasury check is enabled.
        params.protocol_version_major = 9;

        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        // Declare a treasury value that does NOT match current_treasury.
        tx.body.treasury_value = Some(Lovelace(999));

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,       // current_slot
            300,       // tx_size
            None,      // slot_config
            None,      // registered_pools
            Some(500), // current_treasury — mismatches declared 999
            None,      // reward_accounts
            None,      // current_epoch
            None,      // registered_dreps
            None,      // registered_vrf_keys
            None,      // node_network
            None,      // committee_members
            None,      // committee_resigned
            None,      // stake_key_deposits
            None,      // constitution_script_hash
            None,      // vote_delegations
        );

        assert!(
            result.is_err(),
            "Expected TreasuryValueMismatch when declared treasury != actual; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::TreasuryValueMismatch {
                    declared: 999,
                    actual: 500,
                }
            )),
            "Expected TreasuryValueMismatch(declared=999, actual=500); got: {errors:?}"
        );
    }

    #[test]
    fn test_issue_186_treasury_value_match_passes() {
        // A tx that declares treasury_value matching current_treasury must not
        // produce a TreasuryValueMismatch error.
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xD1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;

        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        // Declared value matches actual.
        tx.body.treasury_value = Some(Lovelace(500));

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            Some(500), // current_treasury matches declared
            None,      // reward_accounts
            None,      // current_epoch
            None,      // registered_dreps
            None,      // registered_vrf_keys
            None,      // node_network
            None,      // committee_members
            None,      // committee_resigned
            None,      // stake_key_deposits
            None,      // constitution_script_hash
            None,      // vote_delegations
        );

        // The tx may still fail other rules, but it must NOT fail with
        // TreasuryValueMismatch.
        let has_mismatch = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::TreasuryValueMismatch { .. })
        }));
        assert!(
            !has_mismatch,
            "Expected no TreasuryValueMismatch when declared treasury matches actual; got: {result:?}"
        );
    }

    #[test]
    fn test_issue_186_treasury_value_none_skips_check() {
        // When current_treasury is None (e.g. pre-Conway mempool), the check must
        // be skipped entirely even if treasury_value is present in the tx body.
        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xD2u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;

        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        // Set a non-zero treasury_value in the body.
        tx.body.treasury_value = Some(Lovelace(12345));

        let result = validate_transaction_with_pools(
            &tx, &utxo_set, &params, 100, 300, None, None,
            None, // current_treasury = None → check must be skipped
            None, // reward_accounts
            None, // current_epoch
            None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        // Must not produce TreasuryValueMismatch regardless of the declared value.
        let has_mismatch = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::TreasuryValueMismatch { .. })
        }));
        assert!(
            !has_mismatch,
            "Expected no TreasuryValueMismatch when current_treasury is None; got: {result:?}"
        );
    }

    // ---------------------------------------------------------------------------
    // Stake deregistration: non-zero reward account balance check
    //
    // Haskell `StakeKeyHasNonZeroAccountBalanceDELEG` — both pre-Conway
    // `StakeDeregistration` and Conway `ConwayStakeDeregistration` must be
    // rejected when the reward account has a non-zero balance.
    //
    // Four sub-cases:
    //   1. StakeDeregistration  + zero balance   → accepted
    //   2. StakeDeregistration  + non-zero balance → StakeKeyHasNonZeroBalance
    //   3. ConwayStakeDeregistration + zero balance + correct refund → accepted
    //   4. ConwayStakeDeregistration + non-zero balance + correct refund → rejected
    //
    // Conway-only refund mismatch:
    //   5. ConwayStakeDeregistration + wrong refund → StakeDeregistrationRefundMismatch
    //   6. ConwayStakeDeregistration + correct refund → accepted
    //
    // Reference: Haskell predicate `StakeKeyHasNonZeroAccountBalanceDELEG` in
    // `cardano-ledger-shelley:Cardano.Ledger.Shelley.Rules.Deleg`; Conway
    // `conwayStakeDeregDeposit` check in
    // `cardano-ledger-conway:Cardano.Ledger.Conway.Rules.Deleg`.
    // ---------------------------------------------------------------------------

    /// Helper: build a reward_accounts map with a single entry for the given
    /// credential bytes (28-byte Hash28 zero-padded to Hash32) and balance.
    fn make_reward_accounts(
        cred_bytes: [u8; 28],
        balance: u64,
    ) -> imbl::HashMap<Hash32, dugite_primitives::value::Lovelace> {
        use dugite_primitives::hash::Hash28;
        let h28 = Hash28::from_bytes(cred_bytes);
        let key = h28.to_hash32_padded();
        let mut map = imbl::HashMap::new();
        map.insert(key, dugite_primitives::value::Lovelace(balance));
        map
    }

    /// Helper: build a transaction with a single certificate and a value-balanced body.
    ///
    /// The input UTxO is inserted into `utxo_set` and the output + fee = 10_000_000.
    /// The `refund_delta` is added to the output to balance the deregistration refund.
    fn make_dereg_tx(utxo_set: &mut UtxoSet, cert: Certificate, refund_delta: u64) -> Transaction {
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xDEu8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        // Output = inputs + refund - fee = 10_000_000 + refund_delta - 200_000
        let output_value = 10_000_000 + refund_delta - 200_000;
        let mut tx = make_simple_tx(input, output_value, 200_000);
        tx.body.certificates.push(cert);
        tx
    }

    #[test]
    fn test_stake_dereg_zero_balance_accepted() {
        // StakeDeregistration with zero reward account balance must succeed.
        let cred_bytes = [0x01u8; 28];
        let credential = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(cred_bytes),
        );
        let params = ProtocolParameters::mainnet_defaults();
        let key_deposit = params.key_deposit.0;

        let mut utxo_set = UtxoSet::new();
        let tx = make_dereg_tx(
            &mut utxo_set,
            Certificate::StakeDeregistration(credential),
            key_deposit,
        );
        let reward_accounts = make_reward_accounts(cred_bytes, 0);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        // There should be no StakeKeyHasNonZeroBalance error.
        let has_balance_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::StakeKeyHasNonZeroBalance { .. })
        }));
        assert!(
            !has_balance_err,
            "Expected no StakeKeyHasNonZeroBalance for zero balance; got: {result:?}"
        );
    }

    #[test]
    fn test_stake_dereg_nonzero_balance_rejected() {
        // StakeDeregistration with a non-zero reward balance must produce
        // StakeKeyHasNonZeroBalance.
        let cred_bytes = [0x02u8; 28];
        let credential = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(cred_bytes),
        );
        let params = ProtocolParameters::mainnet_defaults();
        let key_deposit = params.key_deposit.0;

        let mut utxo_set = UtxoSet::new();
        let tx = make_dereg_tx(
            &mut utxo_set,
            Certificate::StakeDeregistration(credential),
            key_deposit,
        );
        // Reward account has 500_000 lovelace — must be withdrawn first.
        let reward_accounts = make_reward_accounts(cred_bytes, 500_000);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        assert!(
            result.is_err(),
            "Expected validation failure for deregistration with non-zero balance; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::StakeKeyHasNonZeroBalance { balance, .. } if *balance == 500_000)),
            "Expected StakeKeyHasNonZeroBalance {{balance: 500_000}}; got: {errors:?}"
        );
    }

    /// A stake credential whose reward account is fully withdrawn in the SAME
    /// tx must NOT trigger `StakeKeyHasNonZeroBalance` — the LEDGER rule drains
    /// the account before the dereg predicate runs, in ALL eras (mainnet Alonzo
    /// tx ca2f5ba3… class). Covers legacy tag-1 dereg at Alonzo (PV6) and Conway
    /// (PV9), plus Conway `ConwayStakeDeregistration` (tag 8).
    #[test]
    fn test_stake_dereg_with_same_tx_withdrawal_accepted() {
        let cred_bytes = [0x02u8; 28];
        // Mainnet VKey-staking reward account: header 0xe1 + 28-byte hash.
        let mut reward_account = vec![0xe1u8];
        reward_account.extend_from_slice(&cred_bytes);

        let scenarios: Vec<(u64, Certificate)> = vec![
            (
                6, // Alonzo
                Certificate::StakeDeregistration(
                    dugite_primitives::credentials::Credential::VerificationKey(
                        Hash28::from_bytes(cred_bytes),
                    ),
                ),
            ),
            (
                9, // Conway — legacy tag-1 dereg still decodes in Conway
                Certificate::StakeDeregistration(
                    dugite_primitives::credentials::Credential::VerificationKey(
                        Hash28::from_bytes(cred_bytes),
                    ),
                ),
            ),
            (
                9, // Conway — tag-8 ConwayStakeDeregistration
                Certificate::ConwayStakeDeregistration {
                    credential: dugite_primitives::credentials::Credential::VerificationKey(
                        Hash28::from_bytes(cred_bytes),
                    ),
                    refund: Lovelace(2_000_000),
                },
            ),
        ];

        for (pv, cert) in scenarios {
            let mut params = ProtocolParameters::mainnet_defaults();
            params.protocol_version_major = pv;
            let key_deposit = params.key_deposit.0;

            let mut utxo_set = UtxoSet::new();
            let mut tx = make_dereg_tx(&mut utxo_set, cert, key_deposit);
            // Withdraw the full reward balance of the same credential in this tx.
            tx.body
                .withdrawals
                .insert(reward_account.clone(), Lovelace(500_000));
            let reward_accounts = make_reward_accounts(cred_bytes, 500_000);

            let result = validate_transaction_with_pools(
                &tx,
                &utxo_set,
                &params,
                100,
                300,
                None,
                None,
                None,
                Some(&reward_accounts),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            );
            let errors = result.err().unwrap_or_default();
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::StakeKeyHasNonZeroBalance { .. })),
                "PV{pv}: same-tx withdraw+deregister must NOT produce StakeKeyHasNonZeroBalance; got: {errors:?}"
            );
        }
    }

    #[test]
    fn test_stake_dereg_no_reward_accounts_skips_balance_check() {
        // When reward_accounts is None (e.g. simple mempool structural check),
        // the balance guard must be skipped — only structural rules apply.
        let cred_bytes = [0x03u8; 28];
        let credential = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(cred_bytes),
        );
        let params = ProtocolParameters::mainnet_defaults();
        let key_deposit = params.key_deposit.0;

        let mut utxo_set = UtxoSet::new();
        let tx = make_dereg_tx(
            &mut utxo_set,
            Certificate::StakeDeregistration(credential),
            key_deposit,
        );

        let result = validate_transaction_with_pools(
            &tx, &utxo_set, &params, 100, 300, None, None, None,
            None, // reward_accounts = None → balance check skipped
            None, None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        let has_balance_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::StakeKeyHasNonZeroBalance { .. })
        }));
        assert!(
            !has_balance_err,
            "Expected no StakeKeyHasNonZeroBalance when reward_accounts is None; got: {result:?}"
        );
    }

    #[test]
    fn test_conway_stake_dereg_zero_balance_correct_refund_accepted() {
        // Conway ConwayStakeDeregistration with zero balance and correct refund
        // must not produce StakeKeyHasNonZeroBalance or StakeDeregistrationRefundMismatch.
        let cred_bytes = [0x04u8; 28];
        let credential = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(cred_bytes),
        );
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway
        let key_deposit = params.key_deposit.0;

        let mut utxo_set = UtxoSet::new();
        let tx = make_dereg_tx(
            &mut utxo_set,
            Certificate::ConwayStakeDeregistration {
                credential,
                refund: dugite_primitives::value::Lovelace(key_deposit),
            },
            key_deposit,
        );
        let reward_accounts = make_reward_accounts(cred_bytes, 0);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        let has_target_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(
                e,
                ValidationError::StakeKeyHasNonZeroBalance { .. }
                    | ValidationError::StakeDeregistrationRefundMismatch { .. }
            )
        }));
        assert!(
            !has_target_err,
            "Expected no balance/refund errors for Conway dereg with zero balance + correct refund; got: {result:?}"
        );
    }

    #[test]
    fn test_conway_stake_dereg_nonzero_balance_rejected() {
        // Conway ConwayStakeDeregistration with a non-zero reward balance must
        // produce StakeKeyHasNonZeroBalance even in Conway era.
        let cred_bytes = [0x05u8; 28];
        let credential = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(cred_bytes),
        );
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway
        let key_deposit = params.key_deposit.0;

        let mut utxo_set = UtxoSet::new();
        let tx = make_dereg_tx(
            &mut utxo_set,
            Certificate::ConwayStakeDeregistration {
                credential,
                refund: dugite_primitives::value::Lovelace(key_deposit),
            },
            key_deposit,
        );
        // Non-zero balance: delegator must withdraw rewards first.
        let reward_accounts = make_reward_accounts(cred_bytes, 1_500_000);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        assert!(
            result.is_err(),
            "Expected validation failure for Conway deregistration with non-zero balance; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::StakeKeyHasNonZeroBalance { balance, .. } if *balance == 1_500_000
            )),
            "Expected StakeKeyHasNonZeroBalance {{balance: 1_500_000}}; got: {errors:?}"
        );
    }

    #[test]
    fn test_conway_stake_dereg_wrong_refund_rejected() {
        // Conway ConwayStakeDeregistration with a refund that differs from
        // the REGISTERED deposit must produce StakeDeregistrationRefundMismatch.
        //
        // Issue #811: the refund-mismatch check only fires when the
        // credential is actually present in `stake_key_deposits` (Haskell's
        // `ConwayUnRegCert` binds `Nothing` and skips the check entirely for
        // an unregistered credential). This test must therefore supply an
        // explicit `stake_key_deposits` map with the credential registered
        // at `key_deposit` so the mismatch has a real registered amount to
        // compare against — passing `None` (as before #811) now
        // unconditionally skips the check and would make this test vacuous.
        let cred_bytes = [0x06u8; 28];
        let credential = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(cred_bytes),
        );
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway
        let key_deposit = params.key_deposit.0;
        let wrong_refund = key_deposit + 1; // deliberately wrong

        let mut utxo_set = UtxoSet::new();
        let tx = make_dereg_tx(
            &mut utxo_set,
            Certificate::ConwayStakeDeregistration {
                credential,
                refund: dugite_primitives::value::Lovelace(wrong_refund),
            },
            wrong_refund,
        );
        let reward_accounts = make_reward_accounts(cred_bytes, 0);
        let mut stake_key_deposits = imbl::HashMap::new();
        stake_key_deposits.insert(
            Hash28::from_bytes(cred_bytes).to_hash32_padded(),
            key_deposit,
        );

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            Some(&stake_key_deposits),
            None, // constitution_script_hash
            None, // vote_delegations
        );

        assert!(
            result.is_err(),
            "Expected validation failure for wrong Conway deregistration refund; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::StakeDeregistrationRefundMismatch { declared, expected }
                    if *declared == wrong_refund && *expected == key_deposit
            )),
            "Expected StakeDeregistrationRefundMismatch {{declared: {wrong_refund}, expected: {key_deposit}}}; got: {errors:?}"
        );
    }

    #[test]
    fn test_conway_stake_dereg_unregistered_credential_no_refund_mismatch() {
        // Issue #811: an UNREGISTERED credential (absent from
        // `stake_key_deposits`) must NOT produce StakeDeregistrationRefundMismatch,
        // even when the declared refund differs from the current key_deposit.
        // Haskell's `ConwayUnRegCert` branch binds `Nothing` for an
        // unregistered credential and skips the refund-mismatch predicate
        // entirely — only the not-registered predicate (raised elsewhere)
        // applies. The predicate-set divergence (not the accept/reject
        // outcome) is what #811 fixes.
        let cred_bytes = [0x08u8; 28];
        let credential = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(cred_bytes),
        );
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway
        let key_deposit = params.key_deposit.0;
        let arbitrary_refund = key_deposit + 12_345; // differs from key_deposit

        let mut utxo_set = UtxoSet::new();
        let tx = make_dereg_tx(
            &mut utxo_set,
            Certificate::ConwayStakeDeregistration {
                credential,
                refund: dugite_primitives::value::Lovelace(arbitrary_refund),
            },
            arbitrary_refund,
        );
        // stake_key_deposits is present but does NOT contain this credential —
        // simulating an unregistered stake credential.
        let stake_key_deposits: imbl::HashMap<Hash32, u64> = imbl::HashMap::new();

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None, // reward_accounts = None → balance check skipped
            None,
            None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            Some(&stake_key_deposits),
            None, // constitution_script_hash
            None, // vote_delegations
        );

        let has_refund_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::StakeDeregistrationRefundMismatch { .. })
        }));
        assert!(
            !has_refund_err,
            "Unregistered credential must not produce StakeDeregistrationRefundMismatch \
             (Haskell skips the check when mAccountState = Nothing); got: {result:?}"
        );
    }

    #[test]
    fn test_conway_stake_dereg_correct_refund_no_refund_error() {
        // Exact-match refund must not produce StakeDeregistrationRefundMismatch.
        let cred_bytes = [0x07u8; 28];
        let credential = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(cred_bytes),
        );
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway
        let key_deposit = params.key_deposit.0;

        let mut utxo_set = UtxoSet::new();
        let tx = make_dereg_tx(
            &mut utxo_set,
            Certificate::ConwayStakeDeregistration {
                credential,
                refund: dugite_primitives::value::Lovelace(key_deposit),
            },
            key_deposit,
        );
        let reward_accounts = make_reward_accounts(cred_bytes, 0);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        let has_refund_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::StakeDeregistrationRefundMismatch { .. })
        }));
        assert!(
            !has_refund_err,
            "Expected no StakeDeregistrationRefundMismatch for correct refund; got: {result:?}"
        );
    }

    // ---------------------------------------------------------------------------
    // Duplicate stake registration: StakeKeyAlreadyRegistered
    //
    // Haskell `StakeKeyRegisteredDELEG` — both pre-Conway `StakeRegistration`
    // (tag 0) and Conway `ConwayStakeRegistration` (tag 7) must be rejected when
    // the credential is already present in the reward_accounts map.
    //
    // Reference: Haskell `StakeKeyRegisteredDELEG` in
    // `cardano-ledger-shelley:Cardano.Ledger.Shelley.Rules.Deleg`.
    // ---------------------------------------------------------------------------

    /// Helper: build a stake-registration transaction balanced with a deposit.
    fn make_reg_tx(utxo_set: &mut UtxoSet, cert: Certificate, deposit: u64) -> Transaction {
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xAAu8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        // Output + fee + deposit = 10_000_000
        let output_value = 10_000_000 - 200_000 - deposit;
        let mut tx = make_simple_tx(input, output_value, 200_000);
        tx.body.certificates.push(cert);
        tx
    }

    #[test]
    fn test_stake_reg_already_registered_rejected() {
        // Pre-Conway StakeRegistration for an already-registered credential
        // must produce StakeKeyAlreadyRegistered.
        let cred_bytes = [0x10u8; 28];
        let credential = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(cred_bytes),
        );
        let params = ProtocolParameters::mainnet_defaults();
        let key_deposit = params.key_deposit.0;

        let mut utxo_set = UtxoSet::new();
        let tx = make_reg_tx(
            &mut utxo_set,
            Certificate::StakeRegistration(credential),
            key_deposit,
        );

        // Simulate an already-registered credential in reward_accounts.
        let reward_accounts = make_reward_accounts(cred_bytes, 0);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None, // slot_config
            None, // registered_pools
            None, // current_treasury
            Some(&reward_accounts),
            None, // current_epoch
            None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        assert!(
            result.is_err(),
            "Expected StakeKeyAlreadyRegistered for duplicate registration; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::StakeKeyAlreadyRegistered { .. })),
            "Expected StakeKeyAlreadyRegistered; got: {errors:?}"
        );
    }

    #[test]
    fn test_stake_reg_not_registered_accepted() {
        // StakeRegistration for a fresh (unregistered) credential must not
        // produce StakeKeyAlreadyRegistered.
        let cred_bytes = [0x11u8; 28];
        let credential = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(cred_bytes),
        );
        let params = ProtocolParameters::mainnet_defaults();
        let key_deposit = params.key_deposit.0;

        let mut utxo_set = UtxoSet::new();
        let tx = make_reg_tx(
            &mut utxo_set,
            Certificate::StakeRegistration(credential),
            key_deposit,
        );

        // reward_accounts has a DIFFERENT credential — ours is not present.
        let reward_accounts = make_reward_accounts([0xFFu8; 28], 0);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        let has_dup_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::StakeKeyAlreadyRegistered { .. })
        }));
        assert!(
            !has_dup_err,
            "Expected no StakeKeyAlreadyRegistered for fresh credential; got: {result:?}"
        );
    }

    #[test]
    fn test_stake_reg_no_reward_accounts_skips_dup_check() {
        // When reward_accounts is None, the duplicate registration check must be
        // skipped — structural validation only.
        let cred_bytes = [0x12u8; 28];
        let credential = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(cred_bytes),
        );
        let params = ProtocolParameters::mainnet_defaults();
        let key_deposit = params.key_deposit.0;

        let mut utxo_set = UtxoSet::new();
        let tx = make_reg_tx(
            &mut utxo_set,
            Certificate::StakeRegistration(credential),
            key_deposit,
        );

        // reward_accounts = None → check must be skipped entirely
        let result = validate_transaction_with_pools(
            &tx, &utxo_set, &params, 100, 300, None, None, None,
            None, // reward_accounts = None
            None, None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        let has_dup_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::StakeKeyAlreadyRegistered { .. })
        }));
        assert!(
            !has_dup_err,
            "Expected no StakeKeyAlreadyRegistered when reward_accounts is None; got: {result:?}"
        );
    }

    #[test]
    fn test_conway_stake_reg_already_registered_rejected() {
        // Conway ConwayStakeRegistration for an already-registered credential
        // must also produce StakeKeyAlreadyRegistered.
        let cred_bytes = [0x13u8; 28];
        let credential = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(cred_bytes),
        );
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway
        let key_deposit = params.key_deposit.0;

        let mut utxo_set = UtxoSet::new();
        let tx = make_reg_tx(
            &mut utxo_set,
            Certificate::ConwayStakeRegistration {
                credential,
                deposit: dugite_primitives::value::Lovelace(key_deposit),
            },
            key_deposit,
        );

        let reward_accounts = make_reward_accounts(cred_bytes, 0);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        assert!(
            result.is_err(),
            "Expected StakeKeyAlreadyRegistered for duplicate Conway registration; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::StakeKeyAlreadyRegistered { .. })),
            "Expected StakeKeyAlreadyRegistered for Conway dup reg; got: {errors:?}"
        );
    }

    // ---------------------------------------------------------------------------
    // Delegation to unregistered pool: DelegateePoolNotRegistered
    //
    // Haskell `DelegateeStakePoolNotRegisteredDELEG` — StakeDelegation and
    // combined delegation certs must be rejected when the target pool is not
    // in registered_pools.
    // ---------------------------------------------------------------------------

    /// Helper: build a delegation transaction balanced for the given cert.
    fn make_deleg_tx(utxo_set: &mut UtxoSet, cert: Certificate) -> Transaction {
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xBBu8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.certificates.push(cert);
        tx
    }

    #[test]
    fn test_stake_deleg_unregistered_pool_rejected() {
        // StakeDelegation to an unregistered pool must produce
        // DelegateePoolNotRegistered.
        let pool_id = Hash28::from_bytes([0x20u8; 28]);
        let cred = dugite_primitives::credentials::Credential::VerificationKey(Hash28::from_bytes(
            [0x21u8; 28],
        ));
        let params = ProtocolParameters::mainnet_defaults();
        let mut utxo_set = UtxoSet::new();
        let tx = make_deleg_tx(
            &mut utxo_set,
            Certificate::StakeDelegation {
                credential: cred,
                pool_hash: pool_id,
            },
        );

        // registered_pools is Some but does NOT contain pool_id
        let registered_pools: std::collections::HashSet<Hash28> = HashSet::new();

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            Some(&registered_pools), // pool not present
            None,
            None,
            None,
            None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        assert!(
            result.is_err(),
            "Expected DelegateePoolNotRegistered for delegation to unregistered pool; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::DelegateePoolNotRegistered { .. })),
            "Expected DelegateePoolNotRegistered; got: {errors:?}"
        );
    }

    #[test]
    fn test_stake_deleg_registered_pool_accepted() {
        // StakeDelegation to a registered pool must not produce
        // DelegateePoolNotRegistered.
        let pool_id = Hash28::from_bytes([0x22u8; 28]);
        let cred = dugite_primitives::credentials::Credential::VerificationKey(Hash28::from_bytes(
            [0x23u8; 28],
        ));
        let params = ProtocolParameters::mainnet_defaults();
        let mut utxo_set = UtxoSet::new();
        let tx = make_deleg_tx(
            &mut utxo_set,
            Certificate::StakeDelegation {
                credential: cred,
                pool_hash: pool_id,
            },
        );

        // registered_pools contains the pool_id
        let mut registered_pools: std::collections::HashSet<Hash28> = HashSet::new();
        registered_pools.insert(pool_id);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            Some(&registered_pools),
            None,
            None,
            None,
            None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        let has_pool_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::DelegateePoolNotRegistered { .. })
        }));
        assert!(
            !has_pool_err,
            "Expected no DelegateePoolNotRegistered for registered pool; got: {result:?}"
        );
    }

    #[test]
    fn test_stake_deleg_no_registered_pools_skips_check() {
        // When registered_pools is None, the pool registration check must be
        // skipped — structural validation only.
        let pool_id = Hash28::from_bytes([0x24u8; 28]);
        let cred = dugite_primitives::credentials::Credential::VerificationKey(Hash28::from_bytes(
            [0x25u8; 28],
        ));
        let params = ProtocolParameters::mainnet_defaults();
        let mut utxo_set = UtxoSet::new();
        let tx = make_deleg_tx(
            &mut utxo_set,
            Certificate::StakeDelegation {
                credential: cred,
                pool_hash: pool_id,
            },
        );

        // registered_pools = None → check must be skipped
        let result = validate_transaction_with_pools(
            &tx, &utxo_set, &params, 100, 300, None,
            None, // registered_pools = None → check skipped
            None, None, None, None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        let has_pool_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::DelegateePoolNotRegistered { .. })
        }));
        assert!(
            !has_pool_err,
            "Expected no DelegateePoolNotRegistered when registered_pools is None; got: {result:?}"
        );
    }

    // ---------------------------------------------------------------------------
    // DelegateeDRepNotRegisteredDELEG
    //
    // Haskell `DelegateeDRepNotRegisteredDELEG` — vote-delegation certs that
    // target a specific KeyHash/ScriptHash DRep must be rejected when that DRep
    // is not in the registered-DRep set.  AlwaysAbstain/NoConfidence are exempt.
    //
    // Reference: Haskell `DelegateeDRepNotRegisteredDELEG` in
    // `cardano-ledger-conway:Cardano.Ledger.Conway.Rules.Deleg`.
    // ---------------------------------------------------------------------------

    /// Helper: build a vote-delegation transaction for the given cert.
    fn make_vote_deleg_tx(utxo_set: &mut UtxoSet, cert: Certificate) -> Transaction {
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xDDu8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.certificates.push(cert);
        tx
    }

    /// Helper: build a registered reward-accounts map containing a stake credential.
    fn make_reward_accounts_with_cred(cred_bytes: [u8; 28]) -> imbl::HashMap<Hash32, Lovelace> {
        use dugite_primitives::credentials::Credential;
        let cred = Credential::VerificationKey(Hash28::from_bytes(cred_bytes));
        let key = cred.to_typed_hash32();
        let mut accounts = imbl::HashMap::new();
        accounts.insert(key, Lovelace(0));
        accounts
    }

    #[test]
    fn test_vote_deleg_to_unregistered_drep_rejected() {
        // VoteDelegation to an unregistered DRep must produce
        // DelegateeDRepNotRegistered — but ONLY at PV >= 10. The PV9 Conway
        // bootstrap phase skips the check (see the PV9-accept test below).
        let drep_cred_bytes = [0x40u8; 28];
        let stake_cred_bytes = [0x41u8; 28];
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 10; // PV10 — DRep-registered check active

        let drep_hash = Hash28::from_bytes(drep_cred_bytes).to_hash32_padded();
        // DRep target as a KeyHash DRep
        let drep = DRep::KeyHash(drep_hash);
        let stake_cred = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(stake_cred_bytes),
        );

        let mut utxo_set = UtxoSet::new();
        let tx = make_vote_deleg_tx(
            &mut utxo_set,
            Certificate::VoteDelegation {
                credential: stake_cred.clone(),
                drep,
            },
        );

        // registered_dreps is empty — drep is NOT registered
        let registered_dreps: std::collections::HashSet<Hash32> = std::collections::HashSet::new();
        // Stake credential is registered in reward accounts
        let reward_accounts = make_reward_accounts_with_cred(stake_cred_bytes);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            Some(&registered_dreps),
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        assert!(
            result.is_err(),
            "Expected DelegateeDRepNotRegistered for VoteDelegation to unregistered DRep; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::DelegateeDRepNotRegistered { .. })),
            "Expected DelegateeDRepNotRegistered; got: {errors:?}"
        );
    }

    #[test]
    fn test_vote_deleg_to_unregistered_drep_accepted_at_pv9_bootstrap() {
        // During the PV9 Conway bootstrap phase the DRep-registered check is
        // SKIPPED (hardforkConwayBootstrapPhase pvMajor==9). A VoteDelegation to
        // a not-yet-registered DRep is ACCEPTED — the on-chain
        // self-register-then-self-delegate pattern (VoteDelegation cert[0] +
        // RegDRep cert[1]) that diverged 26× on mainnet at epoch 507+ before the
        // >= 9 → >= 10 fix. Pins the bootstrap-phase relaxation.
        let drep_cred_bytes = [0x40u8; 28];
        let stake_cred_bytes = [0x41u8; 28];
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // PV9 — Conway bootstrap, check skipped

        let drep_hash = Hash28::from_bytes(drep_cred_bytes).to_hash32_padded();
        let drep = DRep::KeyHash(drep_hash);
        let stake_cred = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(stake_cred_bytes),
        );

        let mut utxo_set = UtxoSet::new();
        let tx = make_vote_deleg_tx(
            &mut utxo_set,
            Certificate::VoteDelegation {
                credential: stake_cred.clone(),
                drep,
            },
        );

        let registered_dreps: std::collections::HashSet<Hash32> = std::collections::HashSet::new();
        let reward_accounts = make_reward_accounts_with_cred(stake_cred_bytes);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            Some(&registered_dreps),
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        // At PV9 the bootstrap phase skips the check — there must be NO
        // DelegateeDRepNotRegistered error (other unrelated errors, if any, are
        // not this rule).
        if let Err(errors) = &result {
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::DelegateeDRepNotRegistered { .. })),
                "PV9 bootstrap must NOT emit DelegateeDRepNotRegistered; got: {errors:?}"
            );
        }
    }

    #[test]
    fn test_vote_deleg_to_registered_drep_accepted() {
        // VoteDelegation to a registered DRep must not produce
        // DelegateeDRepNotRegistered.
        let drep_cred_bytes = [0x42u8; 28];
        let stake_cred_bytes = [0x43u8; 28];
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway

        let drep_hash = Hash28::from_bytes(drep_cred_bytes).to_hash32_padded();
        let drep = DRep::KeyHash(drep_hash);
        let stake_cred = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(stake_cred_bytes),
        );

        let mut utxo_set = UtxoSet::new();
        let tx = make_vote_deleg_tx(
            &mut utxo_set,
            Certificate::VoteDelegation {
                credential: stake_cred.clone(),
                drep,
            },
        );

        // registered_dreps contains the target DRep
        let mut registered_dreps: std::collections::HashSet<Hash32> =
            std::collections::HashSet::new();
        registered_dreps.insert(drep_hash);
        let reward_accounts = make_reward_accounts_with_cred(stake_cred_bytes);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            Some(&registered_dreps),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let has_drep_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::DelegateeDRepNotRegistered { .. })
        }));
        assert!(
            !has_drep_err,
            "Expected no DelegateeDRepNotRegistered for registered DRep; got: {result:?}"
        );
    }

    #[test]
    fn test_vote_deleg_always_abstain_exempt_from_drep_check() {
        // VoteDelegation to AlwaysAbstain (synthetic DRep) must not require
        // a registry entry — AlwaysAbstain is always valid.
        let stake_cred_bytes = [0x44u8; 28];
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway
        let stake_cred = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(stake_cred_bytes),
        );

        let mut utxo_set = UtxoSet::new();
        let tx = make_vote_deleg_tx(
            &mut utxo_set,
            Certificate::VoteDelegation {
                credential: stake_cred.clone(),
                drep: DRep::Abstain,
            },
        );

        // registered_dreps is empty — but AlwaysAbstain doesn't need an entry
        let registered_dreps: std::collections::HashSet<Hash32> = std::collections::HashSet::new();
        let reward_accounts = make_reward_accounts_with_cred(stake_cred_bytes);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            Some(&registered_dreps),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let has_drep_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::DelegateeDRepNotRegistered { .. })
        }));
        assert!(
            !has_drep_err,
            "AlwaysAbstain DRep target must be exempt from DelegateeDRepNotRegistered; got: {result:?}"
        );
    }

    #[test]
    fn test_vote_deleg_same_tx_drep_reg_then_delegate_accepted() {
        // A transaction that first registers a DRep (RegDRep cert) and then
        // delegates to it (VoteDelegation cert) in the same tx must be accepted.
        // This mirrors Haskell's sequential CERTS semantics.
        let drep_cred_bytes = [0x45u8; 28];
        let stake_cred_bytes = [0x46u8; 28];
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway

        let drep_cred = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(drep_cred_bytes),
        );
        let drep_hash = Hash28::from_bytes(drep_cred_bytes).to_hash32_padded();
        let stake_cred = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(stake_cred_bytes),
        );

        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xEEu8; 32]),
            index: 0,
        };
        let deposit = params.drep_deposit.0;
        let mut utxo_set = UtxoSet::new();
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(1_000_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let fee = 200_000u64;
        let output = 1_000_000_000u64 - fee - deposit;
        let mut tx = make_simple_tx(input, output, fee);
        // First cert: register the DRep
        tx.body.certificates.push(Certificate::RegDRep {
            credential: drep_cred,
            deposit: Lovelace(deposit),
            anchor: None,
        });
        // Second cert: delegate to the just-registered DRep
        tx.body.certificates.push(Certificate::VoteDelegation {
            credential: stake_cred.clone(),
            drep: DRep::KeyHash(drep_hash),
        });

        // Pre-tx registered_dreps is empty (DRep doesn't exist yet), but
        // the RegDRep cert in this tx should make the VoteDelegation valid.
        let registered_dreps: std::collections::HashSet<Hash32> = std::collections::HashSet::new();
        let reward_accounts = make_reward_accounts_with_cred(stake_cred_bytes);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            1000,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            Some(&registered_dreps),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let has_drep_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::DelegateeDRepNotRegistered { .. })
        }));
        assert!(
            !has_drep_err,
            "RegDRep in same tx must satisfy VoteDelegation DRep check; got: {result:?}"
        );
    }

    // ---------------------------------------------------------------------------
    // StakeKeyNotRegisteredDELEG
    //
    // Haskell `StakeKeyNotRegisteredDELEG` — delegation certs (StakeDelegation,
    // VoteDelegation, StakeVoteDelegation) require the stake credential to be
    // registered.  Combined reg+deleg certs (RegStakeDeleg, RegStakeVoteDeleg,
    // VoteRegDeleg) are exempt — they register the key atomically.
    //
    // Reference: Haskell `StakeKeyNotRegisteredDELEG` in
    // `cardano-ledger-shelley:Cardano.Ledger.Shelley.Rules.Deleg`.
    // ---------------------------------------------------------------------------

    #[test]
    fn test_stake_deleg_unregistered_stake_key_rejected() {
        // StakeDelegation with an unregistered stake credential must produce
        // StakeKeyNotRegisteredForDelegation.
        let pool_id = Hash28::from_bytes([0x50u8; 28]);
        let stake_cred_bytes = [0x51u8; 28];
        let stake_cred = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(stake_cred_bytes),
        );
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway

        let mut utxo_set = UtxoSet::new();
        let tx = make_deleg_tx(
            &mut utxo_set,
            Certificate::StakeDelegation {
                credential: stake_cred,
                pool_hash: pool_id,
            },
        );

        // Pool is registered (so DelegateePoolNotRegistered doesn't fire)
        let mut registered_pools: std::collections::HashSet<Hash28> = HashSet::new();
        registered_pools.insert(pool_id);
        // reward_accounts is provided but does NOT contain the stake credential
        let reward_accounts: imbl::HashMap<Hash32, Lovelace> = imbl::HashMap::new();

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            Some(&registered_pools),
            None,
            Some(&reward_accounts),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        assert!(
            result.is_err(),
            "Expected StakeKeyNotRegisteredForDelegation for unregistered stake key; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::StakeKeyNotRegisteredForDelegation { .. }
            )),
            "Expected StakeKeyNotRegisteredForDelegation; got: {errors:?}"
        );
    }

    #[test]
    fn test_stake_deleg_registered_stake_key_accepted() {
        // StakeDelegation with a registered stake credential must not produce
        // StakeKeyNotRegisteredForDelegation.
        let pool_id = Hash28::from_bytes([0x52u8; 28]);
        let stake_cred_bytes = [0x53u8; 28];
        let stake_cred = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(stake_cred_bytes),
        );
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway

        let mut utxo_set = UtxoSet::new();
        let tx = make_deleg_tx(
            &mut utxo_set,
            Certificate::StakeDelegation {
                credential: stake_cred,
                pool_hash: pool_id,
            },
        );

        // Pool registered
        let mut registered_pools: std::collections::HashSet<Hash28> = HashSet::new();
        registered_pools.insert(pool_id);
        // Stake credential IS in reward_accounts
        let reward_accounts = make_reward_accounts_with_cred(stake_cred_bytes);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            Some(&registered_pools),
            None,
            Some(&reward_accounts),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let has_stake_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::StakeKeyNotRegisteredForDelegation { .. })
        }));
        assert!(
            !has_stake_err,
            "Expected no StakeKeyNotRegisteredForDelegation for registered stake key; got: {result:?}"
        );
    }

    #[test]
    fn test_vote_deleg_unregistered_stake_key_rejected() {
        // VoteDelegation with an unregistered stake credential must produce
        // StakeKeyNotRegisteredForDelegation.
        let stake_cred_bytes = [0x54u8; 28];
        let drep_cred_bytes = [0x55u8; 28];
        let stake_cred = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(stake_cred_bytes),
        );
        let drep_hash = Hash28::from_bytes(drep_cred_bytes).to_hash32_padded();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway

        let mut utxo_set = UtxoSet::new();
        let tx = make_vote_deleg_tx(
            &mut utxo_set,
            Certificate::VoteDelegation {
                credential: stake_cred,
                drep: DRep::KeyHash(drep_hash),
            },
        );

        // DRep IS registered (so DelegateeDRepNotRegistered doesn't fire)
        let mut registered_dreps: std::collections::HashSet<Hash32> =
            std::collections::HashSet::new();
        registered_dreps.insert(drep_hash);
        // reward_accounts is provided but stake credential is NOT in it
        let reward_accounts: imbl::HashMap<Hash32, Lovelace> = imbl::HashMap::new();

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            Some(&registered_dreps),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        assert!(
            result.is_err(),
            "Expected StakeKeyNotRegisteredForDelegation for VoteDelegation with unregistered stake key; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::StakeKeyNotRegisteredForDelegation { .. }
            )),
            "Expected StakeKeyNotRegisteredForDelegation; got: {errors:?}"
        );
    }

    #[test]
    fn test_reg_stake_deleg_exempt_from_stake_key_not_registered() {
        // RegStakeDeleg (combined register+delegate cert, tag 11) must NOT
        // fire StakeKeyNotRegisteredForDelegation even when the stake
        // credential is not pre-registered — it registers atomically.
        let pool_id = Hash28::from_bytes([0x56u8; 28]);
        let stake_cred_bytes = [0x57u8; 28];
        let stake_cred = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(stake_cred_bytes),
        );
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway

        let deposit = params.key_deposit.0;
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xFFu8; 32]),
            index: 0,
        };
        let mut utxo_set = UtxoSet::new();
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let fee = 200_000u64;
        let output = 10_000_000u64 - fee - deposit;
        let mut tx = make_simple_tx(input, output, fee);
        tx.body.certificates.push(Certificate::RegStakeDeleg {
            credential: stake_cred,
            pool_hash: pool_id,
            deposit: Lovelace(deposit),
        });

        // Pool registered
        let mut registered_pools: std::collections::HashSet<Hash28> = HashSet::new();
        registered_pools.insert(pool_id);
        // reward_accounts does NOT contain the stake credential (unregistered)
        let reward_accounts: imbl::HashMap<Hash32, Lovelace> = imbl::HashMap::new();

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            Some(&registered_pools),
            None,
            Some(&reward_accounts),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let has_stake_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::StakeKeyNotRegisteredForDelegation { .. })
        }));
        assert!(
            !has_stake_err,
            "RegStakeDeleg must be exempt from StakeKeyNotRegisteredForDelegation; got: {result:?}"
        );
    }

    #[test]
    fn test_stake_not_registered_check_skipped_when_no_reward_accounts() {
        // When reward_accounts is None (structural validation mode), the
        // StakeKeyNotRegisteredForDelegation check must be skipped.
        let pool_id = Hash28::from_bytes([0x58u8; 28]);
        let stake_cred = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes([0x59u8; 28]),
        );
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;

        let mut utxo_set = UtxoSet::new();
        let tx = make_deleg_tx(
            &mut utxo_set,
            Certificate::StakeDelegation {
                credential: stake_cred,
                pool_hash: pool_id,
            },
        );

        // reward_accounts = None → check must be skipped
        let result = validate_transaction_with_pools(
            &tx, &utxo_set, &params, 100, 300, None, None, // registered_pools = None
            None, None, // reward_accounts = None → check skipped
            None, None, None, None, None, None, None, None, None,
        );

        let has_stake_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::StakeKeyNotRegisteredForDelegation { .. })
        }));
        assert!(
            !has_stake_err,
            "StakeKeyNotRegisteredForDelegation must be skipped when reward_accounts is None; got: {result:?}"
        );
    }

    // ---------------------------------------------------------------------------
    // DRep re-registration: DRepAlreadyRegistered
    //
    // Haskell `ConwayDRepAlreadyRegistered` — RegDRep certificate naming a
    // credential already in the DRep registry must be rejected.
    //
    // Reference: Haskell `ConwayDRepAlreadyRegistered` in
    // `cardano-ledger-conway:Cardano.Ledger.Conway.Rules.Deleg`.
    // ---------------------------------------------------------------------------

    /// Helper: build a DRep registration transaction balanced with a deposit.
    fn make_drep_reg_tx(utxo_set: &mut UtxoSet, cred_bytes: [u8; 28], deposit: u64) -> Transaction {
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xCCu8; 32]),
            index: 0,
        };
        // Use a 1 000 ADA UTxO so the value balance holds for any deposit amount
        // up to ~1 000 ADA (DRep deposit is 500 ADA on mainnet defaults).
        let utxo_value = 1_000_000_000u64;
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(utxo_value),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let fee = 200_000u64;
        let output_value = utxo_value - fee - deposit;
        let mut tx = make_simple_tx(input, output_value, fee);
        let credential = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(cred_bytes),
        );
        tx.body.certificates.push(Certificate::RegDRep {
            credential,
            deposit: dugite_primitives::value::Lovelace(deposit),
            anchor: None,
        });
        tx
    }

    #[test]
    fn test_drep_reg_already_registered_rejected() {
        // RegDRep for an already-registered DRep credential must produce
        // DRepAlreadyRegistered in Conway era.
        let cred_bytes = [0x30u8; 28];
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway
        let drep_deposit = params.drep_deposit.0;

        let mut utxo_set = UtxoSet::new();
        let tx = make_drep_reg_tx(&mut utxo_set, cred_bytes, drep_deposit);

        // Build a registered_dreps set containing this credential
        let key = Hash28::from_bytes(cred_bytes).to_hash32_padded();
        let mut registered_dreps: std::collections::HashSet<Hash32> =
            std::collections::HashSet::new();
        registered_dreps.insert(key);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            None,
            Some(&registered_dreps),
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        assert!(
            result.is_err(),
            "Expected DRepAlreadyRegistered for duplicate DRep registration; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::DRepAlreadyRegistered { .. })),
            "Expected DRepAlreadyRegistered; got: {errors:?}"
        );
    }

    #[test]
    fn test_drep_reg_fresh_accepted() {
        // RegDRep for a DRep not already registered must not produce
        // DRepAlreadyRegistered.
        let cred_bytes = [0x31u8; 28];
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway
        let drep_deposit = params.drep_deposit.0;

        let mut utxo_set = UtxoSet::new();
        let tx = make_drep_reg_tx(&mut utxo_set, cred_bytes, drep_deposit);

        // registered_dreps contains a DIFFERENT credential — ours is not present
        let other_key = Hash28::from_bytes([0xFFu8; 28]).to_hash32_padded();
        let mut registered_dreps: std::collections::HashSet<Hash32> =
            std::collections::HashSet::new();
        registered_dreps.insert(other_key);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            None,
            Some(&registered_dreps),
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        let has_drep_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::DRepAlreadyRegistered { .. })
        }));
        assert!(
            !has_drep_err,
            "Expected no DRepAlreadyRegistered for fresh DRep; got: {result:?}"
        );
    }

    #[test]
    fn test_drep_reg_no_drep_registry_skips_check() {
        // When registered_dreps is None, the DRep re-registration check must be
        // skipped — structural validation only.
        let cred_bytes = [0x32u8; 28];
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway
        let drep_deposit = params.drep_deposit.0;

        let mut utxo_set = UtxoSet::new();
        let tx = make_drep_reg_tx(&mut utxo_set, cred_bytes, drep_deposit);

        let result = validate_transaction_with_pools(
            &tx, &utxo_set, &params, 100, 300, None, None, None, None, None,
            None, // registered_dreps = None → check skipped
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        let has_drep_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::DRepAlreadyRegistered { .. })
        }));
        assert!(
            !has_drep_err,
            "Expected no DRepAlreadyRegistered when registered_dreps is None; got: {result:?}"
        );
    }

    #[test]
    fn test_drep_reg_pre_conway_skips_check() {
        // The DRepAlreadyRegistered check is only enforced in Conway (proto >= 9).
        // Pre-Conway blocks cannot carry RegDRep certs (era-gating), but we still
        // ensure the check is bypassed when proto < 9 for defence-in-depth.
        let cred_bytes = [0x33u8; 28];
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 8; // Pre-Conway (Babbage)
                                           // Use a non-zero deposit so we don't accidentally pass due to value conservation
        let drep_deposit = 500_000u64; // not key_deposit — doesn't matter for this test

        let mut utxo_set = UtxoSet::new();
        // Build tx manually since drep_deposit amount is arbitrary here
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xDDu8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let credential = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(cred_bytes),
        );
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.certificates.push(Certificate::RegDRep {
            credential,
            deposit: dugite_primitives::value::Lovelace(drep_deposit),
            anchor: None,
        });

        // registered_dreps contains the credential — check should be skipped in pre-Conway
        let key = Hash28::from_bytes(cred_bytes).to_hash32_padded();
        let mut registered_dreps: std::collections::HashSet<Hash32> =
            std::collections::HashSet::new();
        registered_dreps.insert(key);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            None,
            Some(&registered_dreps),
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        let has_drep_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::DRepAlreadyRegistered { .. })
        }));
        assert!(
            !has_drep_err,
            "Expected no DRepAlreadyRegistered in pre-Conway (proto=8); got: {result:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Pool registration: VRF key deduplication (Conway+, `VRFKeyHashAlreadyRegistered`)
    // -----------------------------------------------------------------------

    /// A pool with `vrf` in its active parameters.
    fn holds_vrf(vrf: Hash32) -> crate::eras::dijkstra_pool::Held {
        crate::eras::dijkstra_pool::Held {
            active: crate::eras::dijkstra_pool::OwnKeys { vrf, bls: None },
            future: None,
        }
    }

    /// Helper: build a PoolRegistration cert with a given pool ID and VRF key.
    fn make_pool_params_with_vrf(pool_id: Hash28, vrf_keyhash: Hash32) -> PoolParams {
        PoolParams {
            operator: pool_id,
            vrf_keyhash,
            pledge: Lovelace(100_000_000),
            // cost=340 ADA is above mainnet min_pool_cost (170 ADA)
            cost: Lovelace(340_000_000),
            margin: Rational {
                numerator: 1,
                denominator: 100,
            },
            // 0xe1 = mainnet reward account (0b1110_0001)
            reward_account: vec![0xe1u8; 29],
            pool_owners: vec![pool_owner_hash()],
            relays: vec![],
            pool_metadata: None,
            bls_key: None,
        }
    }

    /// `verifyBlsKey` and `BlsKeyAlreadyRegistered` (`Dijkstra/Rules/Pool.hs`): what the rules
    /// say about the BLS keys of the registrations of one transaction.
    #[test]
    fn a_dijkstra_registration_proves_a_bls_key_that_no_other_pool_uses() {
        let pool = |n: u8| Hash28::from_bytes([n; 28]);
        let key = |seed: u8, proof_of: u8| {
            let key = |seed| dugite_crypto::leios::key_with_proof(&[seed; 32]);
            dugite_primitives::transaction::PoolBlsKey {
                public_key: key(seed).0,
                possession_proof: key(proof_of).1,
            }
        };
        let held = key(9, 9);
        let mut registry = crate::validation::VrfKeyRegistry::default();
        let mut of_nine = make_pool_params_with_vrf(pool(9), Hash32::from_bytes([9; 32]));
        of_nine.bls_key = Some(held.clone());
        registry.register(&of_nine);

        let judge = |pools: Vec<(u8, dugite_primitives::transaction::PoolBlsKey)>, is_valid| {
            let mut params = ProtocolParameters::mainnet_defaults();
            params.protocol_version_major = 12;
            let input = TransactionInput {
                transaction_id: Hash32::from_bytes([1; 32]),
                index: 0,
            };
            let mut tx = make_simple_tx(input, 1, 1);
            tx.is_valid = is_valid;
            for (n, key) in pools {
                let mut cert = make_pool_params_with_vrf(pool(n), Hash32::from_bytes([n; 32]));
                cert.bls_key = Some(key);
                let certificates = &mut tx.body.certificates;
                certificates.push(Certificate::PoolRegistration(cert));
            }
            let result = validate_transaction_with_pools(
                &tx,
                &UtxoSet::new(),
                &params,
                100,
                300,
                None,
                Some(&Default::default()),
                None,
                None,
                None,
                None, // registered_dreps
                Some(&registry),
                None, // node_network
                None, // committee_members
                None, // committee_resigned
                None, // stake_key_deposits
                None, // constitution_script_hash
                None, // vote_delegations
            );
            let of_bls = |error: &ValidationError| match error {
                ValidationError::BlsKeyInvalidProofOfPossession { pool, .. } => {
                    Some(("no proof", pool.clone()))
                }
                ValidationError::BlsKeyAlreadyRegistered { pool, .. } => {
                    Some(("taken", pool.clone()))
                }
                _ => None,
            };
            // The input does not exist, so there is always another error.
            let errors = result.unwrap_err();
            errors.iter().filter_map(of_bls).collect::<Vec<_>>()
        };
        assert_eq!(judge(vec![(1, key(1, 1)), (2, key(2, 2))], true), []);
        let no_proof = [("no proof", pool(1).to_hex())];
        assert_eq!(judge(vec![(1, key(1, 2))], true), no_proof);
        assert_eq!(judge(vec![(1, key(1, 2))], false), []);
        let taken = |n| [("taken", pool(n).to_hex())];
        assert_eq!(judge(vec![(1, held.clone())], true), taken(1));
        // By a registration before it in the same transaction.
        assert_eq!(judge(vec![(1, key(1, 1)), (2, key(1, 1))], true), taken(2));
        // By itself.
        assert_eq!(judge(vec![(9, held)], true), []);
    }

    #[test]
    fn test_vrf_key_already_registered_rejected_at_pv11() {
        // A new pool registration using a VRF key that belongs to a DIFFERENT
        // registered pool must be rejected only from PV 11 onward (Haskell
        // hardforkConwayDisallowDuplicatedVRFKeys = pvMajor > 10).
        let pool_a = Hash28::from_bytes([0xA0u8; 28]);
        let pool_b = Hash28::from_bytes([0xB0u8; 28]);
        let shared_vrf = Hash32::from_bytes([0xCCu8; 32]);

        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 11; // check active at PV >= 11

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x01u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(1_000_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Pool B tries to register with the VRF key already held by Pool A.
        let pool_deposit = params.pool_deposit.0;
        let fee = 200_000u64;
        let output = 1_000_000_000 - fee - pool_deposit;
        let mut tx = make_simple_tx(input, output, fee);
        tx.body
            .certificates
            .push(Certificate::PoolRegistration(make_pool_params_with_vrf(
                pool_b, shared_vrf,
            )));

        // registered_vrf_keys: shared_vrf is already held by pool_a
        // `psVRFKeyHashes` holds an occurrence count; the exemption of a re-registration needs
        // what the pool itself holds.
        let mut registered_vrf_keys = crate::validation::VrfKeyRegistry::default();
        registered_vrf_keys.occurrences.insert(shared_vrf, 1);
        registered_vrf_keys
            .registered_since
            .insert(pool_a, holds_vrf(shared_vrf));

        // registered_pools: pool_b is NEW (so deposit is charged → value conserved)
        let registered_pools: std::collections::HashSet<Hash28> = std::collections::HashSet::new();

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            Some(&registered_pools),
            None,
            None,
            None,
            None, // registered_dreps
            Some(&registered_vrf_keys),
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        assert!(
            result.is_err(),
            "Expected VrfKeyHashAlreadyRegistered for duplicate VRF key at PV11; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::VrfKeyHashAlreadyRegistered { .. })),
            "Expected VrfKeyHashAlreadyRegistered; got: {errors:?}"
        );
    }

    #[test]
    fn test_vrf_key_already_registered_same_pool_allowed() {
        // A pool re-registering with its OWN VRF key must be accepted (no collision)
        // even when the duplicate-VRF check is active (PV >= 11).
        let pool_a = pool_operator_hash();
        let own_vrf = Hash32::from_bytes([0xCCu8; 32]);

        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 11; // check active at PV >= 11

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x02u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Pool A re-registers with its own VRF key (no deposit charged for re-reg).
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body
            .certificates
            .push(Certificate::PoolRegistration(make_pool_params_with_vrf(
                pool_a, own_vrf,
            )));
        let (owner_witness, _) = make_pool_owner_witness_for_tx(&tx.hash);
        tx.witness_set.vkey_witnesses.push(owner_witness);
        tx.witness_set
            .vkey_witnesses
            .push(make_pool_operator_witness_for_tx(&tx.hash));

        // VRF key is currently held by pool_a itself — re-registration is fine.
        let mut registered_vrf_keys = crate::validation::VrfKeyRegistry::default();
        registered_vrf_keys.occurrences.insert(own_vrf, 1);
        registered_vrf_keys
            .registered_since
            .insert(pool_a, holds_vrf(own_vrf));

        // pool_a is already registered → re-reg (no deposit charged)
        let mut registered_pools: std::collections::HashSet<Hash28> =
            std::collections::HashSet::new();
        registered_pools.insert(pool_a);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            Some(&registered_pools),
            None,
            None,
            None,
            None, // registered_dreps
            Some(&registered_vrf_keys),
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        assert!(
            result.is_ok(),
            "Pool re-registration with own VRF key must succeed; got: {result:?}"
        );
    }

    #[test]
    fn test_vrf_key_dedup_skipped_pre_conway() {
        // VRF key deduplication is only enforced from PV 11 onward
        // (hardforkConwayDisallowDuplicatedVRFKeys = pvMajor > 10). In Babbage
        // (proto = 8) duplicate VRF keys are allowed.
        let pool_a = Hash28::from_bytes([0xA1u8; 28]);
        let pool_b = Hash28::from_bytes([0xB1u8; 28]);
        let shared_vrf = Hash32::from_bytes([0xDDu8; 32]);

        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 8; // Babbage — VRF dedup not enforced

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x03u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(1_000_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let pool_deposit = params.pool_deposit.0;
        let fee = 200_000u64;
        let output = 1_000_000_000 - fee - pool_deposit;
        let mut tx = make_simple_tx(input, output, fee);
        tx.body
            .certificates
            .push(Certificate::PoolRegistration(make_pool_params_with_vrf(
                pool_b, shared_vrf,
            )));

        // `psVRFKeyHashes` holds an occurrence count; the exemption of a re-registration needs
        // what the pool itself holds.
        let mut registered_vrf_keys = crate::validation::VrfKeyRegistry::default();
        registered_vrf_keys.occurrences.insert(shared_vrf, 1);
        registered_vrf_keys
            .registered_since
            .insert(pool_a, holds_vrf(shared_vrf));

        let registered_pools: std::collections::HashSet<Hash28> = std::collections::HashSet::new();

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            Some(&registered_pools),
            None,
            None,
            None,
            None, // registered_dreps
            Some(&registered_vrf_keys),
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        let has_vrf_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::VrfKeyHashAlreadyRegistered { .. })
        }));
        assert!(
            !has_vrf_err,
            "VRF key dedup must not fire in pre-Conway (proto=8); got: {result:?}"
        );
    }

    /// Regression for the mainnet epoch-523 (PV 9.0) divergence: a NEW pool
    /// registering with a VRF key already held by a DIFFERENT pool must be
    /// ACCEPTED during the Conway bootstrap window (PV 9 and PV 10), because
    /// `hardforkConwayDisallowDuplicatedVRFKeys = pvMajor > 10` is False there.
    /// dugite previously gated at PV >= 9 and falsely rejected mainnet tx
    /// 054c270b6fed2be05cec72077e5dea18c041eb33e9c632a8f9c750d70b1c02df.
    #[test]
    fn test_vrf_key_dedup_skipped_during_conway_bootstrap_pv9_pv10() {
        for pv in [9u64, 10u64] {
            let pool_a = Hash28::from_bytes([0xA3u8; 28]);
            let pool_b = Hash28::from_bytes([0xB3u8; 28]);
            let shared_vrf = Hash32::from_bytes([0xDFu8; 32]);

            let mut params = ProtocolParameters::mainnet_defaults();
            params.protocol_version_major = pv;

            let mut utxo_set = UtxoSet::new();
            let input = TransactionInput {
                transaction_id: Hash32::from_bytes([0x05u8; 32]),
                index: 0,
            };
            utxo_set.insert(
                input.clone(),
                TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(1_000_000_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                },
            );

            let pool_deposit = params.pool_deposit.0;
            let fee = 200_000u64;
            let output = 1_000_000_000 - fee - pool_deposit;
            let mut tx = make_simple_tx(input, output, fee);
            tx.body
                .certificates
                .push(Certificate::PoolRegistration(make_pool_params_with_vrf(
                    pool_b, shared_vrf,
                )));

            let mut registered_vrf_keys = crate::validation::VrfKeyRegistry::default();
            registered_vrf_keys.occurrences.insert(shared_vrf, 1);
            registered_vrf_keys
                .registered_since
                .insert(pool_a, holds_vrf(shared_vrf));
            let registered_pools: std::collections::HashSet<Hash28> =
                std::collections::HashSet::new();

            let result = validate_transaction_with_pools(
                &tx,
                &utxo_set,
                &params,
                100,
                300,
                None,
                Some(&registered_pools),
                None,
                None,
                None,
                None, // registered_dreps
                Some(&registered_vrf_keys),
                None, // node_network
                None, // committee_members
                None, // committee_resigned
                None, // stake_key_deposits
                None, // constitution_script_hash
                None, // vote_delegations
            );

            let has_vrf_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
                matches!(e, ValidationError::VrfKeyHashAlreadyRegistered { .. })
            }));
            assert!(
                !has_vrf_err,
                "VRF key dedup must NOT fire during Conway bootstrap (PV {pv}); got: {result:?}"
            );
        }
    }

    #[test]
    fn test_vrf_key_dedup_no_map_skips_check() {
        // When registered_vrf_keys is None, the VRF dedup check must be skipped.
        // pool_a would hold the shared_vrf key in a real map, but we pass None here.
        let _pool_a = Hash28::from_bytes([0xA2u8; 28]);
        let pool_b = Hash28::from_bytes([0xB2u8; 28]);
        let shared_vrf = Hash32::from_bytes([0xEEu8; 32]);

        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 11; // check active at PV >= 11 — but map is None

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x04u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(1_000_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let pool_deposit = params.pool_deposit.0;
        let fee = 200_000u64;
        let output = 1_000_000_000 - fee - pool_deposit;
        let mut tx = make_simple_tx(input, output, fee);
        tx.body
            .certificates
            .push(Certificate::PoolRegistration(make_pool_params_with_vrf(
                pool_b, shared_vrf,
            )));

        let registered_pools: std::collections::HashSet<Hash28> = std::collections::HashSet::new();

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            Some(&registered_pools),
            None,
            None,
            None,
            None, // registered_dreps
            None, // registered_vrf_keys = None → check skipped
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        // The only expected error is VRF dedup — all other checks should pass.
        let has_vrf_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::VrfKeyHashAlreadyRegistered { .. })
        }));
        assert!(
            !has_vrf_err,
            "VRF dedup check must be skipped when registered_vrf_keys is None; got: {result:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Pool registration: minimum pool cost (`StakePoolCostTooLowPOOL`)
    // -----------------------------------------------------------------------

    #[test]
    fn test_pool_cost_below_min_rejected() {
        // A pool registration with cost < min_pool_cost must be rejected, up to protocol version
        // 11: `Dijkstra/Rules/Pool.hs` has no such rule, the rewards take the minimum instead.
        let pool_id = Hash28::from_bytes([0xC0u8; 28]);

        let mut params = ProtocolParameters::mainnet_defaults();
        // Raise min_pool_cost above 340 ADA to trigger the check.
        params.min_pool_cost = Lovelace(500_000_000); // 500 ADA minimum

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x10u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(1_000_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // make_pool_params_with_vrf uses cost = 340 ADA, below the 500 ADA minimum.
        let pool_deposit = params.pool_deposit.0;
        let fee = 200_000u64;
        let output = 1_000_000_000 - fee - pool_deposit;
        let mut tx = make_simple_tx(input, output, fee);
        tx.body
            .certificates
            .push(Certificate::PoolRegistration(make_pool_params_with_vrf(
                pool_id,
                Hash32::from_bytes([0x00u8; 32]),
            )));

        let registered_pools: std::collections::HashSet<Hash28> = std::collections::HashSet::new();

        let judge = |params: &ProtocolParameters| {
            validate_transaction_with_pools(
                &tx,
                &utxo_set,
                params,
                100,
                300,
                None,
                Some(&registered_pools),
                None,
                None,
                None,
                None, // registered_dreps
                None, // registered_vrf_keys
                None, // node_network
                None, // committee_members
                None, // committee_resigned
                None, // stake_key_deposits
                None, // constitution_script_hash
                None, // vote_delegations
            )
        };
        params.protocol_version_major = 11;
        let result = judge(&params);

        assert!(
            result.is_err(),
            "Pool cost below minimum must be rejected; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::StakePoolCostTooLow { .. })),
            "Expected StakePoolCostTooLow; got: {errors:?}"
        );

        params.protocol_version_major = 12;
        let errors = judge(&params).err().unwrap_or_default();
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::StakePoolCostTooLow { .. })),
            "{errors:?}"
        );
    }

    #[test]
    fn test_pool_cost_at_minimum_accepted() {
        // A pool registration with cost == min_pool_cost must be accepted.
        let pool_id = pool_operator_hash();

        let mut params = ProtocolParameters::mainnet_defaults();
        // Set min_pool_cost to exactly 340 ADA (which is also the cert's cost).
        params.min_pool_cost = Lovelace(340_000_000);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x11u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(1_000_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let pool_deposit = params.pool_deposit.0;
        let fee = 200_000u64;
        let output = 1_000_000_000 - fee - pool_deposit;
        let mut tx = make_simple_tx(input, output, fee);
        tx.body
            .certificates
            .push(Certificate::PoolRegistration(make_pool_params_with_vrf(
                pool_id,
                Hash32::from_bytes([0x00u8; 32]),
            )));
        let (owner_witness, _) = make_pool_owner_witness_for_tx(&tx.hash);
        tx.witness_set.vkey_witnesses.push(owner_witness);
        tx.witness_set
            .vkey_witnesses
            .push(make_pool_operator_witness_for_tx(&tx.hash));

        let registered_pools: std::collections::HashSet<Hash28> = std::collections::HashSet::new();

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            Some(&registered_pools),
            None,
            None,
            None,
            None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        assert!(
            result.is_ok(),
            "Pool cost at minimum must be accepted; got: {result:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Pool registration: reward account network. Haskell compares it with
    // the LEDGER's network (`WrongNetworkPOOL`), never with the body's
    // network id, which is compared with the ledger's (`WrongNetworkInTxBody`).
    // -----------------------------------------------------------------------

    #[test]
    fn test_pool_reward_account_wrong_network_rejected() {
        // A pool registration with a testnet reward account, in a mainnet tx
        // on a mainnet ledger, is rejected with `WrongNetworkPOOL`.
        let pool_id = Hash28::from_bytes([0xD0u8; 28]);
        let params = ProtocolParameters::mainnet_defaults();

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x20u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(1_000_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let pool_deposit = params.pool_deposit.0;
        let fee = 200_000u64;
        let output = 1_000_000_000 - fee - pool_deposit;
        let mut tx = make_simple_tx(input, output, fee);

        // Declare network_id = 1 (mainnet) in the tx body.
        tx.body.network_id = Some(1);

        // Pool reward account: 0xe0 = testnet (bit 0 = 0)
        let mut pool_params = make_pool_params_with_vrf(pool_id, Hash32::from_bytes([0x00u8; 32]));
        pool_params.reward_account = vec![0xe0u8; 29]; // testnet header
        tx.body
            .certificates
            .push(Certificate::PoolRegistration(pool_params));

        let registered_pools: std::collections::HashSet<Hash28> = std::collections::HashSet::new();

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            Some(&registered_pools),
            None,
            None,
            None,
            None,                                                 // registered_dreps
            None,                                                 // registered_vrf_keys
            Some(dugite_primitives::network::NetworkId::Mainnet), // node_network
            None,                                                 // committee_members
            None,                                                 // committee_resigned
            None,                                                 // stake_key_deposits
            None,                                                 // constitution_script_hash
            None,                                                 // vote_delegations
        );

        assert!(
            result.is_err(),
            "Pool with testnet reward account in mainnet tx must be rejected; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::WrongNetworkPool { .. })),
            "Expected WrongNetworkPool; got: {errors:?}"
        );
    }

    #[test]
    fn test_pool_reward_account_correct_network_accepted() {
        // A pool registration with a matching mainnet reward account in a mainnet tx
        // must be accepted.
        let pool_id = pool_operator_hash();
        let params = ProtocolParameters::mainnet_defaults();

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x21u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(1_000_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let pool_deposit = params.pool_deposit.0;
        let fee = 200_000u64;
        let output = 1_000_000_000 - fee - pool_deposit;
        let mut tx = make_simple_tx(input, output, fee);

        // Declare network_id = 1 (mainnet) in the tx body.
        tx.body.network_id = Some(1);

        // Pool reward account: 0xe1 = mainnet (bit 0 = 1)
        let mut pool_params = make_pool_params_with_vrf(pool_id, Hash32::from_bytes([0x00u8; 32]));
        pool_params.reward_account = vec![0xe1u8; 29]; // mainnet header
        tx.body
            .certificates
            .push(Certificate::PoolRegistration(pool_params));
        let (owner_witness, _) = make_pool_owner_witness_for_tx(&tx.hash);
        tx.witness_set.vkey_witnesses.push(owner_witness);
        tx.witness_set
            .vkey_witnesses
            .push(make_pool_operator_witness_for_tx(&tx.hash));

        let registered_pools: std::collections::HashSet<Hash28> = std::collections::HashSet::new();

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            Some(&registered_pools),
            None,
            None,
            None,
            None,                                                 // registered_dreps
            None,                                                 // registered_vrf_keys
            Some(dugite_primitives::network::NetworkId::Mainnet), // node_network
            None,                                                 // committee_members
            None,                                                 // committee_resigned
            None,                                                 // stake_key_deposits
            None,                                                 // constitution_script_hash
            None,                                                 // vote_delegations
        );

        assert!(
            result.is_ok(),
            "Pool with correct mainnet reward account must be accepted; got: {result:?}"
        );
    }

    #[test]
    fn test_pool_reward_account_no_network_id_in_tx_skips_check() {
        // When the tx body has no network_id field, the pool reward account
        // network check must be skipped (pre-Alonzo or network-agnostic tx).
        let pool_id = Hash28::from_bytes([0xD2u8; 28]);
        let params = ProtocolParameters::mainnet_defaults();

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x22u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(1_000_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let pool_deposit = params.pool_deposit.0;
        let fee = 200_000u64;
        let output = 1_000_000_000 - fee - pool_deposit;
        let mut tx = make_simple_tx(input, output, fee);

        // No network_id in the tx body, and the testnet reward account is on
        // the (testnet) ledger's network: no network failure of any kind.
        let mut pool_params = make_pool_params_with_vrf(pool_id, Hash32::from_bytes([0x00u8; 32]));
        pool_params.reward_account = vec![0xe0u8; 29]; // testnet — would fail if checked
        tx.body
            .certificates
            .push(Certificate::PoolRegistration(pool_params));

        let registered_pools: std::collections::HashSet<Hash28> = std::collections::HashSet::new();

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            Some(&registered_pools),
            None,
            None,
            None,
            None,                                                 // registered_dreps
            None,                                                 // registered_vrf_keys
            Some(dugite_primitives::network::NetworkId::Testnet), // node_network
            None,                                                 // committee_members
            None,                                                 // committee_resigned
            None,                                                 // stake_key_deposits
            None,                                                 // constitution_script_hash
            None,                                                 // vote_delegations
        );

        let has_net_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(
                e,
                ValidationError::WrongNetworkPool { .. }
                    | ValidationError::WrongNetworkInTxBody { .. }
            )
        }));
        assert!(!has_net_err, "No network failure expected; got: {result:?}");
    }

    // ---------------------------------------------------------------------------
    // CommitteeHotAuth: unelected member and previously-resigned member checks
    //
    // Conway LEDGER / CERT rule: CommitteeHotAuth certificates are only valid
    // when:
    //   1. The cold credential is currently elected (present in committee_members).
    //   2. The cold credential has not previously resigned.
    //
    // These checks are only enforced in Conway (protocol_version_major >= 9) when
    // the committee state is provided (block validation mode).
    // ---------------------------------------------------------------------------

    /// Helper: build a UTxO set with a single entry and return the input reference.
    fn make_hot_auth_utxo(utxo_set: &mut UtxoSet) -> TransactionInput {
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xCCu8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        input
    }

    /// Build a transaction with a single CommitteeHotAuth certificate.
    fn make_hot_auth_tx(
        utxo_set: &mut UtxoSet,
        cold_bytes: [u8; 28],
        hot_bytes: [u8; 28],
    ) -> Transaction {
        use dugite_primitives::credentials::Credential;
        let input = make_hot_auth_utxo(utxo_set);
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.certificates.push(Certificate::CommitteeHotAuth {
            cold_credential: Credential::VerificationKey(Hash28::from_bytes(cold_bytes)),
            hot_credential: Credential::VerificationKey(Hash28::from_bytes(hot_bytes)),
        });
        tx
    }

    #[test]
    fn test_committee_hot_auth_unknown_member_rejected() {
        // CommitteeHotAuth with a cold credential NOT in committee_members must be
        // rejected with UnelectedCommitteeMember (Conway+).
        let mut utxo_set = UtxoSet::new();
        let cold_bytes = [0xC0u8; 28];
        let hot_bytes = [0xC1u8; 28];
        let tx = make_hot_auth_tx(&mut utxo_set, cold_bytes, hot_bytes);

        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;

        // Empty committee_members set — cold credential is not a member.
        let committee_members: std::collections::HashSet<Hash32> = std::collections::HashSet::new();

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None, // slot_config
            None, // registered_pools
            None, // current_treasury
            None, // reward_accounts
            None, // current_epoch
            None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            Some(&committee_members),
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        assert!(
            result.is_err(),
            "Expected UnelectedCommitteeMember for unknown CC cold credential; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::UnelectedCommitteeMember { .. })),
            "Expected UnelectedCommitteeMember error; got: {errors:?}"
        );
    }

    #[test]
    fn test_committee_hot_auth_known_member_accepted() {
        // CommitteeHotAuth with a cold credential present in committee_members must
        // NOT produce UnelectedCommitteeMember.
        let mut utxo_set = UtxoSet::new();
        let cold_bytes = [0xC2u8; 28];
        let hot_bytes = [0xC3u8; 28];
        let tx = make_hot_auth_tx(&mut utxo_set, cold_bytes, hot_bytes);

        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;

        // committee_members contains the cold credential.
        let cold_hash = Hash28::from_bytes(cold_bytes).to_hash32_padded();
        let mut committee_members: std::collections::HashSet<Hash32> =
            std::collections::HashSet::new();
        committee_members.insert(cold_hash);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None, // node_network
            Some(&committee_members),
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        let has_unelected = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::UnelectedCommitteeMember { .. })
        }));
        assert!(
            !has_unelected,
            "Known CC member must not trigger UnelectedCommitteeMember; got: {result:?}"
        );
    }

    #[test]
    fn test_committee_hot_auth_resigned_member_rejected() {
        // CommitteeHotAuth for a cold credential present in committee_resigned must
        // be rejected with CommitteeHasPreviouslyResigned.
        let mut utxo_set = UtxoSet::new();
        let cold_bytes = [0xC4u8; 28];
        let hot_bytes = [0xC5u8; 28];
        let tx = make_hot_auth_tx(&mut utxo_set, cold_bytes, hot_bytes);

        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;

        let cold_hash = Hash28::from_bytes(cold_bytes).to_hash32_padded();
        // committee_members contains the cold credential (passes the unelected check).
        let mut committee_members: std::collections::HashSet<Hash32> =
            std::collections::HashSet::new();
        committee_members.insert(cold_hash);
        // committee_resigned also contains it — this is the governing check.
        let mut committee_resigned: std::collections::HashSet<Hash32> =
            std::collections::HashSet::new();
        committee_resigned.insert(cold_hash);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None, // node_network
            Some(&committee_members),
            Some(&committee_resigned),
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        assert!(
            result.is_err(),
            "Expected CommitteeHasPreviouslyResigned for resigned CC member; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::CommitteeHasPreviouslyResigned { .. })),
            "Expected CommitteeHasPreviouslyResigned error; got: {errors:?}"
        );
    }

    #[test]
    fn test_committee_hot_auth_check_skipped_when_no_state() {
        // When committee_members and committee_resigned are both None (e.g. mempool
        // structural validation without ledger context), the CC checks must be skipped.
        let mut utxo_set = UtxoSet::new();
        let cold_bytes = [0xC6u8; 28];
        let hot_bytes = [0xC7u8; 28];
        let tx = make_hot_auth_tx(&mut utxo_set, cold_bytes, hot_bytes);

        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;

        let result = validate_transaction_with_pools(
            &tx, &utxo_set, &params, 100, 300, None, None, None, None, None, None, None,
            None, // node_network
            None, // committee_members = None → check skipped
            None, // committee_resigned = None → check skipped
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        let has_committee_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(
                e,
                ValidationError::UnelectedCommitteeMember { .. }
                    | ValidationError::CommitteeHasPreviouslyResigned { .. }
            )
        }));
        assert!(
            !has_committee_err,
            "CC checks must be skipped when committee state is None; got: {result:?}"
        );
    }

    #[test]
    fn test_committee_hot_auth_check_skipped_pre_conway() {
        // In pre-Conway (protocol < 9), CommitteeHotAuth certificates are era-gated.
        // Even if committee_members is provided and the cold credential is absent,
        // the UnelectedCommitteeMember check must not fire (the era-gating check
        // rejects these certs first).
        let mut utxo_set = UtxoSet::new();
        let cold_bytes = [0xC8u8; 28];
        let hot_bytes = [0xC9u8; 28];
        let tx = make_hot_auth_tx(&mut utxo_set, cold_bytes, hot_bytes);

        // Pre-Conway (Babbage).
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 8;

        let committee_members: std::collections::HashSet<Hash32> = std::collections::HashSet::new(); // empty — would trigger UnelectedCommitteeMember in Conway

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None, // node_network
            Some(&committee_members),
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        // Must not produce UnelectedCommitteeMember in pre-Conway — the check is gated.
        let has_unelected = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::UnelectedCommitteeMember { .. })
        }));
        assert!(
            !has_unelected,
            "UnelectedCommitteeMember must not fire in pre-Conway era; got: {result:?}"
        );
    }

    // ─── Sub-task B: aux data hash content verification ──────────────────────

    #[test]
    fn test_aux_data_hash_content_mismatch() {
        // When raw_cbor is provided and its blake2b_256 does not match the
        // declared auxiliary_data_hash, AuxiliaryDataHashMismatch must fire.
        //
        // Reference: Haskell `AuxDataHashMismatch` predicate in
        // `cardano-ledger-shelley:Cardano.Ledger.Shelley.Rules.Utxow`.
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_000_000, 1_000_000);

        // Use some arbitrary bytes as the raw auxiliary CBOR.
        let raw_cbor = vec![0xA0u8]; // empty CBOR map

        // Compute the correct hash, then deliberately corrupt it.
        let correct_hash = dugite_primitives::hash::blake2b_256(&raw_cbor);
        let mut wrong_hash_bytes = *correct_hash.as_bytes();
        wrong_hash_bytes[0] ^= 0xFF; // flip bits in first byte
        let wrong_hash = Hash32::from_bytes(wrong_hash_bytes);

        tx.body.auxiliary_data_hash = Some(wrong_hash);
        tx.auxiliary_data = Some(AuxiliaryData {
            metadata: BTreeMap::new(),
            native_scripts: vec![],
            plutus_v1_scripts: vec![],
            plutus_v2_scripts: vec![],
            plutus_v3_scripts: vec![],
            plutus_v4_scripts: Vec::new(),
            raw_cbor: Some(raw_cbor),
        });

        let result = validate_transaction_with_pools(
            &tx, &utxo_set, &params, 100, 300, None, None, None, None, None, None, None,
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        assert!(
            result.is_err(),
            "Expected validation failure, got: {result:?}"
        );
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::AuxiliaryDataHashMismatch { .. })),
            "Expected AuxiliaryDataHashMismatch; got: {errors:?}"
        );
    }

    #[test]
    fn test_aux_data_hash_content_match() {
        // When raw_cbor is provided and its blake2b_256 equals the declared
        // auxiliary_data_hash, no content-mismatch error should fire.
        //
        // Reference: Haskell `AuxDataHashMismatch` predicate.
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_000_000, 1_000_000);

        let raw_cbor = vec![0xA0u8]; // empty CBOR map
        let correct_hash = dugite_primitives::hash::blake2b_256(&raw_cbor);

        tx.body.auxiliary_data_hash = Some(correct_hash);
        tx.auxiliary_data = Some(AuxiliaryData {
            metadata: BTreeMap::new(),
            native_scripts: vec![],
            plutus_v1_scripts: vec![],
            plutus_v2_scripts: vec![],
            plutus_v3_scripts: vec![],
            plutus_v4_scripts: Vec::new(),
            raw_cbor: Some(raw_cbor),
        });

        let result = validate_transaction_with_pools(
            &tx, &utxo_set, &params, 100, 300, None, None, None, None, None, None, None,
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        // Content matches — no mismatch error.
        let has_mismatch = matches!(&result, Err(errs) if errs.iter().any(|e| {
            matches!(e, ValidationError::AuxiliaryDataHashMismatch { .. })
        }));
        assert!(
            !has_mismatch,
            "AuxiliaryDataHashMismatch must not fire when content is correct; got: {result:?}"
        );
    }

    #[test]
    fn test_aux_data_hash_no_raw_cbor_skips_content_check() {
        // When raw_cbor is None the content-hash check is skipped.
        // The existing presence/absence checks still run (both present → ok even
        // though we cannot verify content).
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_000_000, 1_000_000);

        // Deliberately wrong declared hash — but raw_cbor is None so the
        // content check is skipped and no AuxiliaryDataHashMismatch fires.
        tx.body.auxiliary_data_hash = Some(Hash32::from_bytes([0xAB; 32]));
        tx.auxiliary_data = Some(AuxiliaryData {
            metadata: BTreeMap::new(),
            native_scripts: vec![],
            plutus_v1_scripts: vec![],
            plutus_v2_scripts: vec![],
            plutus_v3_scripts: vec![],
            plutus_v4_scripts: Vec::new(),
            raw_cbor: None,
        });

        let result = validate_transaction_with_pools(
            &tx, &utxo_set, &params, 100, 300, None, None, None, None, None, None, None,
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        // The content check is skipped when raw_cbor is absent; this should
        // pass (the hash/data presence checks both pass since both are present).
        let has_mismatch = matches!(&result, Err(errs) if errs.iter().any(|e| {
            matches!(e, ValidationError::AuxiliaryDataHashMismatch { .. })
        }));
        assert!(
            !has_mismatch,
            "AuxiliaryDataHashMismatch must not fire when raw_cbor is None; got: {result:?}"
        );
    }

    // ─── Sub-task B: unconditional network ID checks ──────────────────────────

    #[test]
    fn test_wrong_network_in_output_rejected() {
        // When node_network is Mainnet but an output carries a Testnet address,
        // WrongNetworkInOutput must fire (Rule 5c — unconditional network check).
        //
        // Reference: Haskell `WrongNetwork` in
        // `cardano-ledger-shelley:Cardano.Ledger.Shelley.Rules.Utxo`.
        use dugite_primitives::address::EnterpriseAddress;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::network::NetworkId;

        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_000_000, 1_000_000);

        // Replace the output with a Testnet Enterprise address.
        tx.body.outputs = vec![TransactionOutput {
            address: Address::Enterprise(EnterpriseAddress {
                network: NetworkId::Testnet,
                payment: Credential::VerificationKey(Hash28::from_bytes([0xAA; 28])),
            }),
            value: Value::lovelace(9_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        }];

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(NetworkId::Mainnet), // node expects Mainnet
            None,                     // committee_members
            None,                     // committee_resigned
            None,                     // stake_key_deposits
            None,                     // constitution_script_hash
            None,                     // vote_delegations
        );

        assert!(
            result.is_err(),
            "Expected WrongNetworkInOutput failure; got: {result:?}"
        );
        let errors = result.unwrap_err();
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::WrongNetworkInOutput {
                    expected: NetworkId::Mainnet,
                    actual: NetworkId::Testnet,
                    ..
                }
            )),
            "Expected WrongNetworkInOutput {{Mainnet, Testnet}}; got: {errors:?}"
        );
    }

    #[test]
    fn test_wrong_network_in_output_matching_network_ok() {
        // When node_network matches the output address network, no error fires.
        use dugite_primitives::address::EnterpriseAddress;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::network::NetworkId;

        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let mut tx = make_simple_tx(input, 9_000_000, 1_000_000);

        // Output is a Testnet address; node_network is also Testnet — OK.
        tx.body.outputs = vec![TransactionOutput {
            address: Address::Enterprise(EnterpriseAddress {
                network: NetworkId::Testnet,
                payment: Credential::VerificationKey(Hash28::from_bytes([0xAA; 28])),
            }),
            value: Value::lovelace(9_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        }];

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(NetworkId::Testnet), // node is Testnet — matches output
            None,                     // committee_members
            None,                     // committee_resigned
            None,                     // stake_key_deposits
            None,                     // constitution_script_hash
            None,                     // vote_delegations
        );

        let has_wrong_network = matches!(&result, Err(errs) if errs.iter().any(|e| {
            matches!(e, ValidationError::WrongNetworkInOutput { .. })
        }));
        assert!(
            !has_wrong_network,
            "WrongNetworkInOutput must not fire when networks match; got: {result:?}"
        );
    }

    #[test]
    fn test_wrong_network_withdrawal_rejected() {
        // When node_network is Mainnet but a withdrawal reward address is on
        // Testnet, WrongNetworkWithdrawal must fire (Rule 5d).
        //
        // Reward account byte layout (Shelley):
        //   0xe0 = Testnet key-hash, 0xe1 = Mainnet key-hash
        //
        // Reference: Haskell `WrongNetworkWithdrawal` in
        // `cardano-ledger-shelley:Cardano.Ledger.Shelley.Rules.Utxow`.
        use dugite_primitives::network::NetworkId;

        let (mut utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults();
        let keyhash = Hash28::from_bytes([0x55u8; 28]);

        // Seed the rewards ledger so the withdrawal amount is correct.
        let testnet_reward_addr = make_reward_account_vkey(keyhash); // 0xe0 prefix → Testnet

        // Pre-register the reward account with a non-zero balance so the
        // withdrawal amount check passes (we set the withdrawal to 0 to
        // avoid a ZeroWithdrawal error — the network check fires first in
        // the iteration order).
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let mut tx = make_simple_tx(input, 9_000_000, 1_000_000);
        // Insert a withdrawal for the Testnet reward account.
        // We do NOT register the account in the rewards ledger — the network
        // check runs before account-existence checks.
        // Use amount 0 triggers ZeroWithdrawal — use 1 lovelace instead.
        tx.body
            .withdrawals
            .insert(testnet_reward_addr.clone(), Lovelace(1));

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(NetworkId::Mainnet), // node expects Mainnet
            None,                     // committee_members
            None,                     // committee_resigned
            None,                     // stake_key_deposits
            None,                     // constitution_script_hash
            None,                     // vote_delegations
        );

        // The network check fires regardless of whether other withdrawal
        // checks also fail.
        let has_wrong_network = matches!(&result, Err(errs) if errs.iter().any(|e| {
            matches!(
                e,
                ValidationError::WrongNetworkWithdrawal {
                    expected: NetworkId::Mainnet,
                    actual: NetworkId::Testnet,
                    ..
                }
            )
        }));
        assert!(
            has_wrong_network,
            "Expected WrongNetworkWithdrawal {{Mainnet, Testnet}}; got: {result:?}"
        );
    }

    // ---------------------------------------------------------------------------
    // Combined registration duplicate check: StakeKeyAlreadyRegistered
    //
    // Haskell `AlreadyRegisteredKey` — combined registration certificates
    // (RegStakeDeleg, VoteRegDeleg, RegStakeVoteDeleg) that register a stake
    // key must be rejected when the credential is already registered.
    //
    // Reference: Haskell Conway DELEG rule `AlreadyRegisteredKey`.
    // ---------------------------------------------------------------------------

    #[test]
    fn test_combined_reg_stake_deleg_duplicate() {
        // RegStakeDeleg with an already-registered credential must produce
        // StakeKeyAlreadyRegistered.
        let cred_bytes = [0x40u8; 28];
        let credential = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(cred_bytes),
        );
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway
        let key_deposit = params.key_deposit.0;

        let pool_hash = Hash28::from_bytes([0x50u8; 28]);
        let mut utxo_set = UtxoSet::new();
        let tx = make_reg_tx(
            &mut utxo_set,
            Certificate::RegStakeDeleg {
                credential,
                pool_hash,
                deposit: Lovelace(key_deposit),
            },
            key_deposit,
        );

        let reward_accounts = make_reward_accounts(cred_bytes, 0);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None, // constitution_script_hash
            None, // vote_delegations
        );

        assert!(
            result.is_err(),
            "Expected StakeKeyAlreadyRegistered for duplicate RegStakeDeleg; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::StakeKeyAlreadyRegistered { .. })),
            "Expected StakeKeyAlreadyRegistered; got: {errors:?}"
        );
    }

    #[test]
    fn test_combined_vote_reg_deleg_duplicate() {
        // VoteRegDeleg with an already-registered credential must produce
        // StakeKeyAlreadyRegistered.
        let cred_bytes = [0x41u8; 28];
        let credential = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(cred_bytes),
        );
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway
        let key_deposit = params.key_deposit.0;

        let mut utxo_set = UtxoSet::new();
        let tx = make_reg_tx(
            &mut utxo_set,
            Certificate::VoteRegDeleg {
                credential,
                drep: DRep::Abstain,
                deposit: Lovelace(key_deposit),
            },
            key_deposit,
        );

        let reward_accounts = make_reward_accounts(cred_bytes, 0);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None, // constitution_script_hash
            None, // vote_delegations
        );

        assert!(
            result.is_err(),
            "Expected StakeKeyAlreadyRegistered for duplicate VoteRegDeleg; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::StakeKeyAlreadyRegistered { .. })),
            "Expected StakeKeyAlreadyRegistered; got: {errors:?}"
        );
    }

    #[test]
    fn test_combined_reg_stake_vote_deleg_duplicate() {
        // RegStakeVoteDeleg with an already-registered credential must produce
        // StakeKeyAlreadyRegistered.
        let cred_bytes = [0x42u8; 28];
        let credential = dugite_primitives::credentials::Credential::VerificationKey(
            Hash28::from_bytes(cred_bytes),
        );
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway
        let key_deposit = params.key_deposit.0;

        let pool_hash = Hash28::from_bytes([0x51u8; 28]);
        let mut utxo_set = UtxoSet::new();
        let tx = make_reg_tx(
            &mut utxo_set,
            Certificate::RegStakeVoteDeleg {
                credential,
                pool_hash,
                drep: DRep::Abstain,
                deposit: Lovelace(key_deposit),
            },
            key_deposit,
        );

        let reward_accounts = make_reward_accounts(cred_bytes, 0);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None, // constitution_script_hash
            None, // vote_delegations
        );

        assert!(
            result.is_err(),
            "Expected StakeKeyAlreadyRegistered for duplicate RegStakeVoteDeleg; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::StakeKeyAlreadyRegistered { .. })),
            "Expected StakeKeyAlreadyRegistered; got: {errors:?}"
        );
    }

    // ---------------------------------------------------------------------------
    // DRep deposit amount validation: DRepIncorrectDeposit
    //
    // Haskell `ConwayDRepIncorrectDeposit` — RegDRep certificate deposit must
    // match the current drep_deposit protocol parameter.
    //
    // Reference: Haskell `ConwayDRepIncorrectDeposit` in
    // `cardano-ledger-conway:Cardano.Ledger.Conway.Rules.GovCert`.
    // ---------------------------------------------------------------------------

    #[test]
    fn test_drep_incorrect_deposit_rejected() {
        // RegDRep with a deposit that doesn't match drep_deposit must produce
        // DRepIncorrectDeposit.
        let cred_bytes = [0x43u8; 28];
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway
        let wrong_deposit = params.drep_deposit.0 - 1; // one lovelace short

        let mut utxo_set = UtxoSet::new();
        let tx = make_drep_reg_tx(&mut utxo_set, cred_bytes, wrong_deposit);

        let result = validate_transaction_with_pools(
            &tx, &utxo_set, &params, 100, 300, None, None, None, None, None, None, None, None,
            None, None, None, None, // constitution_script_hash
            None, // vote_delegations
        );

        assert!(
            result.is_err(),
            "Expected DRepIncorrectDeposit for wrong DRep deposit; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::DRepIncorrectDeposit { .. })),
            "Expected DRepIncorrectDeposit; got: {errors:?}"
        );
    }

    #[test]
    fn test_drep_correct_deposit_accepted() {
        // RegDRep with the correct deposit must not produce DRepIncorrectDeposit.
        let cred_bytes = [0x44u8; 28];
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway
        let correct_deposit = params.drep_deposit.0;

        let mut utxo_set = UtxoSet::new();
        let tx = make_drep_reg_tx(&mut utxo_set, cred_bytes, correct_deposit);

        let result = validate_transaction_with_pools(
            &tx, &utxo_set, &params, 100, 300, None, None, None, None, None, None, None, None,
            None, None, None, None, // constitution_script_hash
            None, // vote_delegations
        );

        let has_deposit_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::DRepIncorrectDeposit { .. })
        }));
        assert!(
            !has_deposit_err,
            "Expected no DRepIncorrectDeposit for correct deposit; got: {result:?}"
        );
    }

    // ---------------------------------------------------------------------------
    // Per-proposal deposit validation: ProposalDepositIncorrect
    //
    // Haskell `ProposalDepositIncorrect` — each governance proposal's deposit
    // must match the current gov_action_deposit protocol parameter.
    //
    // Reference: Haskell `ProposalDepositIncorrect` in
    // `cardano-ledger-conway:Cardano.Ledger.Conway.Rules.Gov`.
    // ---------------------------------------------------------------------------

    /// Helper: build a transaction with a governance proposal, balanced for
    /// value conservation. Uses `gov_action_deposit` from params for the
    /// proposal_deposits side of the balance.
    fn make_proposal_tx(
        utxo_set: &mut UtxoSet,
        proposal_deposit: u64,
        params: &ProtocolParameters,
    ) -> Transaction {
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xEEu8; 32]),
            index: 0,
        };
        // Use a large UTxO to accommodate the gov_action_deposit (100B lovelace).
        let utxo_value = 200_000_000_000u64;
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(utxo_value),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let fee = 200_000u64;
        // Value conservation: consumed = utxo_value, produced = output + fee + proposal_deposit
        // Use the protocol param for the proposal_deposits accounting side
        // (phase1.rs multiplies count * gov_action_deposit, not the declared deposit).
        let output_value = utxo_value - fee - params.gov_action_deposit.0;
        let mut tx = make_simple_tx(input, output_value, fee);
        tx.body.proposal_procedures.push(ProposalProcedure {
            deposit: Lovelace(proposal_deposit),
            return_addr: vec![0u8; 29], // dummy return address
            gov_action: GovAction::InfoAction,
            anchor: Anchor {
                url: String::new(),
                data_hash: Hash32::ZERO,
            },
        });
        tx
    }

    /// #1030 item 1: Phase-1 failures must ACCUMULATE, not short-circuit.
    ///
    /// Haskell's STS `?!` never short-circuits within a rule body, so every
    /// applicable predicate failure reaches `MsgRejectTx`. dugite gated Rule 3
    /// (ADA conservation) on `errors.is_empty()`, so an unrelated
    /// `ProposalDepositIncorrect` raised immediately above it SUPPRESSED the
    /// conservation failure — a client saw one cause where cardano-node reports
    /// two. The verdict never diverged; the reported reason list was short.
    ///
    /// This drives a tx that violates BOTH at once and requires both to surface.
    #[test]
    fn phase1_failures_accumulate_proposal_deposit_and_value_conservation() {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;
        let wrong_deposit = params.gov_action_deposit.0 - 1;

        let mut utxo_set = UtxoSet::new();
        // Correctly-balanced proposal tx with a WRONG proposal deposit...
        let mut tx = make_proposal_tx(&mut utxo_set, wrong_deposit, &params);
        // ...then break ADA conservation too, by inflating the output.
        if let Some(out) = tx.body.outputs.first_mut() {
            out.value.coin = Lovelace(out.value.coin.0 + 1_000_000);
        }

        let errors = validate_transaction_with_pools(
            &tx, &utxo_set, &params, 100, 300, None, None, None, None, None, None, None, None,
            None, None, None, None, None,
        )
        .expect_err("both predicates are violated, so the tx must be rejected");

        let has_deposit = errors
            .iter()
            .any(|e| matches!(e, ValidationError::ProposalDepositIncorrect { .. }));
        let has_conservation = errors
            .iter()
            .any(|e| matches!(e, ValidationError::ValueNotConserved { .. }));

        assert!(
            has_deposit,
            "ProposalDepositIncorrect must be reported; got: {errors:?}"
        );
        assert!(
            has_conservation,
            "ValueNotConserved must ALSO be reported — an `errors.is_empty()` gate \
             on Rule 3 suppressed it, shortening the failure list vs cardano-node \
             (#1030 item 1); got: {errors:?}"
        );
    }

    #[test]
    fn test_proposal_incorrect_deposit_rejected() {
        // A proposal with a deposit that doesn't match gov_action_deposit must
        // produce ProposalDepositIncorrect.
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway
        let wrong_deposit = params.gov_action_deposit.0 - 1; // one lovelace short

        let mut utxo_set = UtxoSet::new();
        let tx = make_proposal_tx(&mut utxo_set, wrong_deposit, &params);

        let result = validate_transaction_with_pools(
            &tx, &utxo_set, &params, 100, 300, None, None, None, None, None, None, None, None,
            None, None, None, None, // constitution_script_hash
            None, // vote_delegations
        );

        assert!(
            result.is_err(),
            "Expected ProposalDepositIncorrect for wrong proposal deposit; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::ProposalDepositIncorrect { .. })),
            "Expected ProposalDepositIncorrect; got: {errors:?}"
        );
    }

    #[test]
    fn test_proposal_correct_deposit_accepted() {
        // A proposal with the correct deposit must not produce
        // ProposalDepositIncorrect.
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway
        let correct_deposit = params.gov_action_deposit.0;

        let mut utxo_set = UtxoSet::new();
        let tx = make_proposal_tx(&mut utxo_set, correct_deposit, &params);

        let result = validate_transaction_with_pools(
            &tx, &utxo_set, &params, 100, 300, None, None, None, None, None, None, None, None,
            None, None, None, None, // constitution_script_hash
            None, // vote_delegations
        );

        let has_deposit_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::ProposalDepositIncorrect { .. })
        }));
        assert!(
            !has_deposit_err,
            "Expected no ProposalDepositIncorrect for correct deposit; got: {result:?}"
        );
    }

    // ======================================================================
    // Certificate witness requirements (conwayWitsVKeyNeeded) — Issue #304
    // ======================================================================

    /// Helper: create a VKeyWitness from raw 32-byte vkey bytes, returning
    /// the witness and its blake2b-224 hash.
    fn make_cert_vkey_witness(vkey: [u8; 32]) -> (VKeyWitness, Hash28) {
        let hash = dugite_primitives::hash::blake2b_224(&vkey);
        let witness = VKeyWitness {
            vkey: vkey.to_vec(),
            signature: vec![0u8; 64],
        };
        (witness, hash)
    }

    /// Helper: create a UTxO set and transaction for certificate witness tests.
    /// The input value is large enough to cover any deposit, and the output
    /// is adjusted so value conservation passes with the given deposit/refund.
    ///
    /// Conservation: inputs + refund = outputs + fee + deposit
    fn make_cert_test_tx(
        deposit: u64,
        refund: u64,
    ) -> (UtxoSet, TransactionInput, Transaction, ProtocolParameters) {
        let params = ProtocolParameters::mainnet_defaults();
        let fee = 200_000u64;
        // inputs + refund = outputs + fee + deposit
        // Choose a large input, then compute outputs = inputs + refund - fee - deposit
        let input_value = 1_000_000_000u64; // 1000 ADA
        let output_value = input_value + refund - fee - deposit;

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(input_value),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = make_simple_tx(input.clone(), output_value, fee);
        (utxo_set, input, tx, params)
    }

    #[test]
    fn test_cert_witness_pool_registration_with_matching_operator_and_owner_witnesses() {
        // The operator (cold) key must sign as well as every owner
        // (`poolCertKeyHashWitness` + `owners`, cardano-ledger f649f975).
        let (_, result) = validate_pool_reg(9, false, 0xA0, &[0xA1, 0xA2], &[0xA0, 0xA1, 0xA2]);
        assert!(
            result.is_ok(),
            "operator + every owner witnessed must be accepted, got: {result:?}"
        );
    }

    #[test]
    fn test_cert_witness_pool_registration_missing_owner_witness() {
        // Operator and owners 1 and 2 sign; owner 3 does not. The error must
        // name exactly owner 3, so this test fails if the owner requirement
        // is dropped (the operator alone is satisfied).
        let (_, owner3) = pool_test_key(0xB3);
        let (_, result) =
            validate_pool_reg(9, false, 0xB0, &[0xB1, 0xB2, 0xB3], &[0xB0, 0xB1, 0xB2]);
        assert_eq!(
            missing_cert_witnesses(&result),
            vec![owner3.to_hex()],
            "Expected MissingCertificateWitness for exactly the unsigned owner, got: {result:?}"
        );
    }

    // ------------------------------------------------------------------
    // #1204: pool registration requires the OPERATOR (cold) key witness.
    //
    // cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5, every era
    // Shelley..Conway, first registration and re-registration alike:
    //   Core/TxCert.hs L151-154  poolCertKeyHashWitness (RegPool -> sppId)
    //   Shelley/TxCert.hs L596 / Conway/TxCert.hs L795  (called unconditionally)
    //   Shelley/UTxO.hs L237-244 owners (sppOwners of every RegPoolTxCert)
    //   Shelley/Rules/Utxow.hs L412-423 validateNeededWitnesses
    // ------------------------------------------------------------------

    fn pool_reg_cert(operator: Hash28, owners: Vec<Hash28>) -> Certificate {
        Certificate::PoolRegistration(PoolParams {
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
            pool_owners: owners,
            relays: vec![],
            pool_metadata: None,
            bls_key: None,
        })
    }

    /// A real signing key for `seed` and its key hash.
    fn pool_test_key(seed: u8) -> (dugite_crypto::keys::PaymentSigningKey, Hash28) {
        let sk = dugite_crypto::keys::PaymentSigningKey::from_bytes(&[seed; 32]).unwrap();
        let hash = sk.verification_key().hash();
        (sk, hash)
    }

    /// Validate a pool (re-)registration through `validate_transaction_with_context`.
    /// The operator and owners are real keys named by seed; `signers` are the
    /// seeds that actually sign (valid Ed25519 signatures over the tx hash).
    /// `already_registered` makes it a re-registration (no deposit), the case
    /// the issue is about.
    fn validate_pool_reg(
        pv_major: u64,
        already_registered: bool,
        operator_seed: u8,
        owner_seeds: &[u8],
        signers: &[u8],
    ) -> (Hash28, Result<(), Vec<ValidationError>>) {
        let deposit = if already_registered {
            0
        } else {
            ProtocolParameters::mainnet_defaults().pool_deposit.0
        };
        let (utxo_set, _input, mut tx, mut params) = make_cert_test_tx(deposit, 0);
        params.protocol_version_major = pv_major;
        let (_, operator) = pool_test_key(operator_seed);
        let owners: Vec<Hash28> = owner_seeds.iter().map(|s| pool_test_key(*s).1).collect();
        tx.body.certificates.push(pool_reg_cert(operator, owners));
        tx.witness_set.vkey_witnesses = signers
            .iter()
            .map(|seed| {
                let (sk, _) = pool_test_key(*seed);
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
        let mut ctx = ValidationContext::new();
        if already_registered {
            ctx = ctx.with_pools(HashSet::from([operator]));
        }
        (
            operator,
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 300, None, ctx),
        )
    }

    fn missing_cert_witnesses(r: &Result<(), Vec<ValidationError>>) -> Vec<String> {
        r.as_ref()
            .err()
            .map(|es| {
                es.iter()
                    .filter_map(|e| match e {
                        ValidationError::MissingCertificateWitness(h) => Some(h.clone()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A re-registration carrying every OWNER witness but not the operator's
    /// is rejected, naming exactly the operator key; adding the operator
    /// witness makes it pass. Holds for every protocol version.
    #[test]
    fn test_pool_reregistration_requires_operator_witness_in_every_era() {
        for pv in [2u64, 3, 4, 5, 6, 7, 8, 9, 10, 11] {
            let (operator, without) =
                validate_pool_reg(pv, true, 0xD0, &[0xD1, 0xD2], &[0xD1, 0xD2]);
            assert_eq!(
                missing_cert_witnesses(&without),
                vec![operator.to_hex()],
                "PV{pv}: re-registration without the operator witness must be rejected, \
                 naming only the operator; got {without:?}"
            );

            let (_, with) = validate_pool_reg(pv, true, 0xD0, &[0xD1, 0xD2], &[0xD0, 0xD1, 0xD2]);
            assert!(
                with.is_ok(),
                "PV{pv}: re-registration with operator + owner witnesses must be accepted; \
                 got {with:?}"
            );
        }
    }

    /// A FIRST registration needs the operator key too: Haskell does not
    /// distinguish new from existing pools when computing needed witnesses.
    #[test]
    fn test_pool_first_registration_requires_operator_witness() {
        let (operator, without) = validate_pool_reg(9, false, 0xD3, &[0xD4], &[0xD4]);
        assert_eq!(
            missing_cert_witnesses(&without),
            vec![operator.to_hex()],
            "{without:?}"
        );
        let (_, with) = validate_pool_reg(9, false, 0xD3, &[0xD4], &[0xD3, 0xD4]);
        assert!(with.is_ok(), "{with:?}");
    }

    /// An owner-less registration still needs the operator.
    #[test]
    fn test_pool_registration_without_owners_requires_operator_witness() {
        let (operator, without) = validate_pool_reg(9, true, 0xD5, &[], &[]);
        assert_eq!(
            missing_cert_witnesses(&without),
            vec![operator.to_hex()],
            "{without:?}"
        );
        let (_, with) = validate_pool_reg(9, true, 0xD5, &[], &[0xD5]);
        assert!(with.is_ok(), "{with:?}");
    }

    /// When the operator key is also listed as an owner, one witness covers
    /// both roles (Haskell's needed set is a `Set`), and a missing witness is
    /// reported once, not twice.
    #[test]
    fn test_pool_registration_operator_that_is_also_owner_needs_one_witness() {
        let (_, with) = validate_pool_reg(9, true, 0xD6, &[0xD6], &[0xD6]);
        assert!(with.is_ok(), "{with:?}");
        let (operator, without) = validate_pool_reg(9, true, 0xD6, &[0xD6], &[]);
        assert_eq!(
            missing_cert_witnesses(&without),
            vec![operator.to_hex()],
            "{without:?}"
        );
    }

    #[test]
    fn test_cert_witness_pool_retirement_with_matching_witness() {
        let (utxo_set, _input, mut tx, params) = make_cert_test_tx(0, 0);
        let (witness, operator_hash) = make_cert_vkey_witness([0xC1; 32]);

        tx.body.certificates.push(Certificate::PoolRetirement {
            pool_hash: operator_hash,
            epoch: 100,
        });
        tx.witness_set.vkey_witnesses.push(witness);

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        match result {
            Ok(()) => {}
            Err(errors) => {
                assert!(
                    !errors
                        .iter()
                        .any(|e| matches!(e, ValidationError::MissingCertificateWitness(_))),
                    "Should not have MissingCertificateWitness, got: {errors:?}"
                );
            }
        }
    }

    #[test]
    fn test_cert_witness_pool_retirement_missing_witness() {
        let (utxo_set, _input, mut tx, params) = make_cert_test_tx(0, 0);

        tx.body.certificates.push(Certificate::PoolRetirement {
            pool_hash: Hash28::from_bytes([0xDD; 28]),
            epoch: 100,
        });

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingCertificateWitness(_))),
            "Expected MissingCertificateWitness for pool retirement, got: {errors:?}"
        );
    }

    #[test]
    fn test_cert_witness_reg_drep_vkey_with_matching_witness() {
        let drep_deposit = 500_000_000u64;
        let (utxo_set, _input, mut tx, params) = make_cert_test_tx(drep_deposit, 0);
        let (witness, keyhash) = make_cert_vkey_witness([0xD1; 32]);

        tx.body.certificates.push(Certificate::RegDRep {
            credential: dugite_primitives::credentials::Credential::VerificationKey(keyhash),
            deposit: Lovelace(drep_deposit),
            anchor: None,
        });
        tx.witness_set.vkey_witnesses.push(witness);

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        match result {
            Ok(()) => {}
            Err(errors) => {
                assert!(
                    !errors
                        .iter()
                        .any(|e| matches!(e, ValidationError::MissingCertificateWitness(_))),
                    "Should not have MissingCertificateWitness, got: {errors:?}"
                );
            }
        }
    }

    #[test]
    fn test_cert_witness_reg_drep_vkey_missing_witness() {
        let drep_deposit = 500_000_000u64;
        let (utxo_set, _input, mut tx, params) = make_cert_test_tx(drep_deposit, 0);

        tx.body.certificates.push(Certificate::RegDRep {
            credential: dugite_primitives::credentials::Credential::VerificationKey(
                Hash28::from_bytes([0xEE; 28]),
            ),
            deposit: Lovelace(drep_deposit),
            anchor: None,
        });

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingCertificateWitness(_))),
            "Expected MissingCertificateWitness for RegDRep, got: {errors:?}"
        );
    }

    #[test]
    fn test_cert_witness_script_credential_no_vkey_required() {
        let drep_deposit = 500_000_000u64;
        let (utxo_set, _input, mut tx, params) = make_cert_test_tx(drep_deposit, 0);

        tx.body.certificates.push(Certificate::RegDRep {
            credential: dugite_primitives::credentials::Credential::Script(Hash28::from_bytes(
                [0xF1; 28],
            )),
            deposit: Lovelace(drep_deposit),
            anchor: None,
        });

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        match result {
            Ok(()) => {}
            Err(errors) => {
                assert!(
                    !errors
                        .iter()
                        .any(|e| matches!(e, ValidationError::MissingCertificateWitness(_))),
                    "Script credential should not require VKey witness, got: {errors:?}"
                );
            }
        }
    }

    #[test]
    fn test_cert_witness_unreg_drep_missing_witness() {
        let drep_refund = 500_000_000u64;
        let (utxo_set, _input, mut tx, params) = make_cert_test_tx(0, drep_refund);

        tx.body.certificates.push(Certificate::UnregDRep {
            credential: dugite_primitives::credentials::Credential::VerificationKey(
                Hash28::from_bytes([0xAA; 28]),
            ),
            refund: Lovelace(drep_refund),
        });

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingCertificateWitness(_))),
            "Expected MissingCertificateWitness for UnregDRep, got: {errors:?}"
        );
    }

    #[test]
    fn test_cert_witness_update_drep_missing_witness() {
        let (utxo_set, _input, mut tx, params) = make_cert_test_tx(0, 0);

        tx.body.certificates.push(Certificate::UpdateDRep {
            credential: dugite_primitives::credentials::Credential::VerificationKey(
                Hash28::from_bytes([0xBB; 28]),
            ),
            anchor: None,
        });

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingCertificateWitness(_))),
            "Expected MissingCertificateWitness for UpdateDRep, got: {errors:?}"
        );
    }

    #[test]
    fn test_cert_witness_committee_hot_auth_missing_witness() {
        let (utxo_set, _input, mut tx, params) = make_cert_test_tx(0, 0);

        tx.body.certificates.push(Certificate::CommitteeHotAuth {
            cold_credential: dugite_primitives::credentials::Credential::VerificationKey(
                Hash28::from_bytes([0xCC; 28]),
            ),
            hot_credential: dugite_primitives::credentials::Credential::VerificationKey(
                Hash28::from_bytes([0xDD; 28]),
            ),
        });

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(
            errors.iter().any(|e| matches!(e, ValidationError::MissingCertificateWitness(_))),
            "Expected MissingCertificateWitness for CommitteeHotAuth cold credential, got: {errors:?}"
        );
    }

    #[test]
    fn test_cert_witness_committee_cold_resign_missing_witness() {
        let (utxo_set, _input, mut tx, params) = make_cert_test_tx(0, 0);

        tx.body.certificates.push(Certificate::CommitteeColdResign {
            cold_credential: dugite_primitives::credentials::Credential::VerificationKey(
                Hash28::from_bytes([0xEE; 28]),
            ),
            anchor: None,
        });

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingCertificateWitness(_))),
            "Expected MissingCertificateWitness for CommitteeColdResign, got: {errors:?}"
        );
    }

    #[test]
    fn test_cert_witness_vote_delegation_missing_witness() {
        let (utxo_set, _input, mut tx, params) = make_cert_test_tx(0, 0);

        tx.body.certificates.push(Certificate::VoteDelegation {
            credential: dugite_primitives::credentials::Credential::VerificationKey(
                Hash28::from_bytes([0x11; 28]),
            ),
            drep: DRep::Abstain,
        });

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingCertificateWitness(_))),
            "Expected MissingCertificateWitness for VoteDelegation, got: {errors:?}"
        );
    }

    #[test]
    fn test_cert_witness_conway_stake_registration_missing_witness() {
        let key_deposit = 2_000_000u64;
        let (utxo_set, _input, mut tx, params) = make_cert_test_tx(key_deposit, 0);

        tx.body
            .certificates
            .push(Certificate::ConwayStakeRegistration {
                credential: dugite_primitives::credentials::Credential::VerificationKey(
                    Hash28::from_bytes([0x22; 28]),
                ),
                deposit: Lovelace(key_deposit),
            });

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingCertificateWitness(_))),
            "Expected MissingCertificateWitness for ConwayStakeRegistration, got: {errors:?}"
        );
    }

    #[test]
    fn test_cert_witness_shelley_stake_registration_no_witness_required() {
        // Shelley StakeRegistration charges key_deposit but does NOT require a witness.
        let key_deposit = ProtocolParameters::mainnet_defaults().key_deposit.0;
        let (utxo_set, _input, mut tx, params) = make_cert_test_tx(key_deposit, 0);

        tx.body.certificates.push(Certificate::StakeRegistration(
            dugite_primitives::credentials::Credential::VerificationKey(Hash28::from_bytes(
                [0x33; 28],
            )),
        ));

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        match result {
            Ok(()) => {}
            Err(errors) => {
                assert!(
                    !errors
                        .iter()
                        .any(|e| matches!(e, ValidationError::MissingCertificateWitness(_))),
                    "Shelley StakeRegistration should not require VKey witness, got: {errors:?}"
                );
            }
        }
    }

    #[test]
    fn test_cert_witness_stake_delegation_missing_witness() {
        let (utxo_set, _input, mut tx, params) = make_cert_test_tx(0, 0);

        tx.body.certificates.push(Certificate::StakeDelegation {
            credential: dugite_primitives::credentials::Credential::VerificationKey(
                Hash28::from_bytes([0x44; 28]),
            ),
            pool_hash: Hash28::from_bytes([0x55; 28]),
        });

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingCertificateWitness(_))),
            "Expected MissingCertificateWitness for StakeDelegation, got: {errors:?}"
        );
    }

    #[test]
    fn test_cert_witness_stake_deregistration_missing_witness() {
        // StakeDeregistration refunds key_deposit.
        let key_deposit = ProtocolParameters::mainnet_defaults().key_deposit.0;
        let (utxo_set, _input, mut tx, params) = make_cert_test_tx(0, key_deposit);

        tx.body.certificates.push(Certificate::StakeDeregistration(
            dugite_primitives::credentials::Credential::VerificationKey(Hash28::from_bytes(
                [0x66; 28],
            )),
        ));

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingCertificateWitness(_))),
            "Expected MissingCertificateWitness for StakeDeregistration, got: {errors:?}"
        );
    }

    #[test]
    fn test_cert_witness_stake_vote_delegation_missing_witness() {
        let (utxo_set, _input, mut tx, params) = make_cert_test_tx(0, 0);

        tx.body.certificates.push(Certificate::StakeVoteDelegation {
            credential: dugite_primitives::credentials::Credential::VerificationKey(
                Hash28::from_bytes([0x77; 28]),
            ),
            pool_hash: Hash28::from_bytes([0x88; 28]),
            drep: DRep::NoConfidence,
        });

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingCertificateWitness(_))),
            "Expected MissingCertificateWitness for StakeVoteDelegation, got: {errors:?}"
        );
    }

    #[test]
    fn test_cert_witness_reg_stake_deleg_missing_witness() {
        let stake_deposit = 2_000_000u64;
        let (utxo_set, _input, mut tx, params) = make_cert_test_tx(stake_deposit, 0);

        tx.body.certificates.push(Certificate::RegStakeDeleg {
            credential: dugite_primitives::credentials::Credential::VerificationKey(
                Hash28::from_bytes([0x99; 28]),
            ),
            pool_hash: Hash28::from_bytes([0xAA; 28]),
            deposit: Lovelace(stake_deposit),
        });

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingCertificateWitness(_))),
            "Expected MissingCertificateWitness for RegStakeDeleg, got: {errors:?}"
        );
    }

    #[test]
    fn test_cert_witness_multiple_certs_all_witnesses_present() {
        let drep_deposit = 500_000_000u64;
        let (utxo_set, _input, mut tx, params) = make_cert_test_tx(drep_deposit, 0);

        let (w1, keyhash1) = make_cert_vkey_witness([0xE1; 32]);
        let (w2, keyhash2) = make_cert_vkey_witness([0xE2; 32]);

        tx.body.certificates.push(Certificate::RegDRep {
            credential: dugite_primitives::credentials::Credential::VerificationKey(keyhash1),
            deposit: Lovelace(drep_deposit),
            anchor: None,
        });
        tx.body.certificates.push(Certificate::PoolRetirement {
            pool_hash: keyhash2,
            epoch: 200,
        });
        tx.witness_set.vkey_witnesses.push(w1);
        tx.witness_set.vkey_witnesses.push(w2);

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        match result {
            Ok(()) => {}
            Err(errors) => {
                assert!(
                    !errors.iter().any(|e| matches!(e, ValidationError::MissingCertificateWitness(_))),
                    "Should not have MissingCertificateWitness when all witnesses present, got: {errors:?}"
                );
            }
        }
    }

    // ─── Constitution guardrail policy_hash validation tests ────────────────────

    /// Helper: create a Conway-era transaction with a ParameterChange proposal.
    fn make_guardrail_proposal_tx(
        policy_hash: Option<Hash28>,
    ) -> (UtxoSet, TransactionInput, Transaction, ProtocolParameters) {
        let (utxo_set, input) = make_simple_utxo_set();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;
        // Set gov_action_deposit so proposal deposit validation doesn't interfere.
        params.gov_action_deposit = Lovelace(1_000_000);

        let anchor = Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        };

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input.clone()],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(8_800_000),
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
                proposal_procedures: vec![ProposalProcedure {
                    deposit: Lovelace(1_000_000),
                    return_addr: vec![0xE0; 29], // Shelley reward address
                    gov_action: GovAction::ParameterChange {
                        prev_action_id: None,
                        protocol_param_update: Box::new(ProtocolParamUpdate::default()),
                        policy_hash,
                    },
                    anchor: anchor.clone(),
                }],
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

        (utxo_set, input, tx, params)
    }

    #[test]
    fn test_constitution_policy_hash_match_accepted() {
        // When the constitution has a guardrail script and the proposal provides
        // a matching policy_hash, validation should NOT produce a
        // InvalidGuardrailsScriptHash error.
        let script_hash = Hash28::from_bytes([0xAB; 28]);
        let (utxo_set, _input, tx, params) = make_guardrail_proposal_tx(Some(script_hash));

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(Some(script_hash)), // constitution guardrail matches policy_hash
            None,                    // vote_delegations
        );
        // Should not have InvalidGuardrailsScriptHash (may have other errors
        // like MissingWitness — that's fine, we only care about the policy check).
        if let Err(errors) = result {
            assert!(
                !errors.iter().any(|e| matches!(e, ValidationError::InvalidGuardrailsScriptHash { .. })),
                "Should not have InvalidGuardrailsScriptHash when policy_hash matches, got: {errors:?}"
            );
        }
    }

    #[test]
    fn test_constitution_policy_hash_mismatch_rejected() {
        // When the constitution has a guardrail script and the proposal provides
        // a DIFFERENT policy_hash, validation must produce a
        // InvalidGuardrailsScriptHash error.
        let constitution_hash = Hash28::from_bytes([0xAB; 28]);
        let wrong_hash = Hash28::from_bytes([0xCD; 28]);
        let (utxo_set, _input, tx, params) = make_guardrail_proposal_tx(Some(wrong_hash));

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(Some(constitution_hash)), // constitution expects 0xAB, proposal has 0xCD
            None,                          // vote_delegations
        );
        let errors = result.expect_err("should reject mismatched policy_hash");
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::InvalidGuardrailsScriptHash { .. })),
            "Should have InvalidGuardrailsScriptHash, got: {errors:?}"
        );
    }

    #[test]
    fn test_constitution_policy_hash_missing_rejected() {
        // When the constitution has a guardrail script but the proposal has
        // no policy_hash (None), validation must produce a
        // InvalidGuardrailsScriptHash error.
        let constitution_hash = Hash28::from_bytes([0xAB; 28]);
        let (utxo_set, _input, tx, params) = make_guardrail_proposal_tx(None);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(Some(constitution_hash)), // constitution requires guardrail, proposal has None
            None,                          // vote_delegations
        );
        let errors = result.expect_err("should reject missing policy_hash");
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::InvalidGuardrailsScriptHash { .. })),
            "Should have InvalidGuardrailsScriptHash for missing policy_hash, got: {errors:?}"
        );
    }

    // ── #1028: SNothing-vs-not-plumbed, the full StrictMaybe matrix ────────
    //
    // Haskell:
    //   checkGuardrailsScriptHash expectedHash actualHash =
    //     failureUnless (actualHash == expectedHash) $
    //       InvalidGuardrailsScriptHash actualHash expectedHash
    //
    // `SNothing == SNothing` is required exactly as `SJust h == SJust h` is.
    // dugite gated the WHOLE check on `if let Some(hash) = ...`, so a
    // guardrail-less constitution accepted a proposal carrying any policy_hash
    // at all — accept-where-Haskell-rejects.

    /// **The #1028 regression.** Constitution enacted with NO guardrail
    /// (`Some(None)`), proposal supplies `SJust h` ⇒ MUST reject.
    #[test]
    fn guardrail_snothing_constitution_rejects_proposal_with_policy_hash() {
        let provided = Hash28::from_bytes([0xCD; 28]);
        let (utxo_set, _input, tx, params) = make_guardrail_proposal_tx(Some(provided));

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(None), // constitution ENACTED, guardrail SNothing
            None,       // vote_delegations
        );

        let errors =
            result.expect_err("a policy_hash against a guardrail-less constitution must reject");
        let found = errors
            .iter()
            .find_map(|e| match e {
                ValidationError::InvalidGuardrailsScriptHash { got, expected } => {
                    Some((*got, *expected))
                }
                _ => None,
            })
            .unwrap_or_else(|| {
                panic!(
                    "InvalidGuardrailsScriptHash MUST fire when the constitution has NO \
                     guardrail but the proposal supplies one (#1028); got: {errors:?}"
                )
            });
        assert_eq!(
            found.0,
            Some(provided),
            "`got` is the proposal's policy_hash"
        );
        assert_eq!(
            found.1, None,
            "`expected` is the constitution's SNothing guardrail"
        );
    }

    /// Constitution enacted with NO guardrail and proposal ALSO supplies none
    /// ⇒ must be accepted. `SNothing == SNothing`. Without this, a fix that
    /// rejected everything on a guardrail-less constitution would pass the test
    /// above.
    #[test]
    fn guardrail_snothing_constitution_accepts_proposal_without_policy_hash() {
        let (utxo_set, _input, tx, params) = make_guardrail_proposal_tx(None);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(None), // constitution ENACTED, guardrail SNothing
            None,
        );

        if let Err(errors) = result {
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::InvalidGuardrailsScriptHash { .. })),
                "SNothing constitution + SNothing proposal must NOT raise \
                 InvalidGuardrailsScriptHash; got: {errors:?}"
            );
        }
    }

    /// The two meanings of `None` must behave DIFFERENTLY on identical input.
    /// If they ever coincide, the doubly-optional type is pointless and #1028
    /// has regressed — this is the test that makes the distinction observable.
    #[test]
    fn guardrail_not_plumbed_and_snothing_are_distinguishable() {
        let provided = Hash28::from_bytes([0xCD; 28]);

        let fires = |guardrail: Option<Option<Hash28>>| -> bool {
            let (utxo_set, _input, tx, params) = make_guardrail_proposal_tx(Some(provided));
            let result = validate_transaction_with_pools(
                &tx, &utxo_set, &params, 100, 300, None, None, None, None, None, None, None, None,
                None, None, None, guardrail, None,
            );
            match result {
                Err(errors) => errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::InvalidGuardrailsScriptHash { .. })),
                Ok(_) => false,
            }
        };

        assert!(
            !fires(None),
            "outer None = context not plumbed in ⇒ check SKIPPED (lenient default)"
        );
        assert!(
            fires(Some(None)),
            "Some(None) = constitution known to have NO guardrail ⇒ check ENFORCED (#1028)"
        );
    }

    #[test]
    fn test_no_constitution_no_policy_required() {
        // #1028: this covers the OUTER `None` — the caller never plumbed the
        // guardrail context in, so the check is skipped under this module's
        // lenient-default convention for un-supplied context.
        //
        // It does NOT cover "the constitution exists and has no guardrail"
        // (`Some(None)`); the original comment here said it did, which is
        // exactly the conflation #1028 was about. That case is a real,
        // representable on-chain state where Haskell still enforces equality,
        // and it has its own tests below.
        let (utxo_set, _input, tx, params) =
            make_guardrail_proposal_tx(Some(Hash28::from_bytes([0xAB; 28])));

        let result = validate_transaction_with_pools(
            &tx, &utxo_set, &params, 100, 300, None, None, None, None, None, None, None, None,
            None, None, None, None, // no constitution script hash
            None, // vote_delegations
        );
        // Should not have InvalidGuardrailsScriptHash.
        if let Err(errors) = result {
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::InvalidGuardrailsScriptHash { .. })),
                "Should not have InvalidGuardrailsScriptHash when no constitution, got: {errors:?}"
            );
        }
    }

    #[test]
    fn test_treasury_withdrawals_policy_hash_mismatch_rejected() {
        // TreasuryWithdrawals with wrong policy_hash should also be rejected.
        let constitution_hash = Hash28::from_bytes([0xAB; 28]);
        let wrong_hash = Hash28::from_bytes([0xCD; 28]);
        let (utxo_set, _input, mut tx, params) = make_guardrail_proposal_tx(None);

        // Replace the ParameterChange with a TreasuryWithdrawals
        tx.body.proposal_procedures[0].gov_action = GovAction::TreasuryWithdrawals {
            withdrawals: BTreeMap::new(),
            policy_hash: Some(wrong_hash),
        };

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(Some(constitution_hash)),
            None, // vote_delegations
        );
        let errors = result.expect_err("should reject mismatched TreasuryWithdrawals policy_hash");
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::InvalidGuardrailsScriptHash { .. })),
            "Should have InvalidGuardrailsScriptHash for TreasuryWithdrawals, got: {errors:?}"
        );
    }

    #[test]
    fn test_propose_redeemer_bounds_full_proposal_list() {
        // Propose redeemer indices are positional in the FULL proposal_procedures
        // list, not renumbered.  A tx with [InfoAction, InfoAction, ParameterChange(hash)]
        // should accept a Propose redeemer at index 2.
        let script_hash = Hash28::from_bytes([0xAB; 28]);
        let (utxo_set, _input, mut tx, params) = make_guardrail_proposal_tx(Some(script_hash));

        let anchor = Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        };

        // Insert two InfoAction proposals before the ParameterChange
        tx.body.proposal_procedures.insert(
            0,
            ProposalProcedure {
                deposit: Lovelace(1_000_000),
                return_addr: vec![0xE0; 29],
                gov_action: GovAction::InfoAction,
                anchor: anchor.clone(),
            },
        );
        tx.body.proposal_procedures.insert(
            1,
            ProposalProcedure {
                deposit: Lovelace(1_000_000),
                return_addr: vec![0xE0; 29],
                gov_action: GovAction::InfoAction,
                anchor: anchor.clone(),
            },
        );
        // Now proposals = [InfoAction, InfoAction, ParameterChange(hash)]
        // The Propose redeemer at index 2 should be within bounds (max = 3).

        // Add a Propose redeemer at index 2 (the ParameterChange position)
        tx.witness_set.redeemers.push(Redeemer {
            tag: RedeemerTag::Propose,
            index: 2,
            data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
            ex_units: ExUnits {
                mem: 100_000,
                steps: 100_000,
            },
        });

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(Some(script_hash)),
            None, // vote_delegations
        );
        // The redeemer at index 2 should NOT trigger RedeemerIndexOutOfRange
        // (it may trigger other errors, but not a bounds error).
        if let Err(errors) = result {
            assert!(
                !errors.iter().any(|e| matches!(e,
                    ValidationError::RedeemerIndexOutOfRange { tag, index, .. }
                    if tag == "Propose" && *index == 2
                )),
                "Propose redeemer at index 2 should be within bounds (3 proposals), got: {errors:?}"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Tests for ConwayWdrlNotDelegatedToDRep (PV >= 10)
    // -----------------------------------------------------------------------

    /// Build a minimal Transaction with a single withdrawal for a KeyHash reward address.
    ///
    /// Reward address format:
    ///   byte 0  = 0xE0 (mainnet KeyHash reward account)
    ///   bytes 1-28 = credential hash
    fn make_withdrawal_tx(
        utxo_set: &mut crate::utxo::UtxoSet,
        cred_bytes: [u8; 28],
        protocol_version: u64,
    ) -> (
        Transaction,
        dugite_primitives::protocol_params::ProtocolParameters,
    ) {
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x11u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(100_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Build reward address: header + 28-byte credential
        let mut reward_addr = vec![0xE0u8]; // mainnet KeyHash reward
        reward_addr.extend_from_slice(&cred_bytes);

        let mut withdrawals = std::collections::BTreeMap::new();
        withdrawals.insert(reward_addr, Lovelace(1_000_000));

        let tx = Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::ZERO,
            body: TransactionBody {
                inputs: vec![input],
                outputs: vec![TransactionOutput {
                    address: crate::byron_fixture::address(),
                    value: Value::lovelace(98_800_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                }],
                fee: Lovelace(200_000),
                ttl: None,
                certificates: vec![],
                withdrawals,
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

        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = protocol_version;
        (tx, params)
    }

    #[test]
    fn test_wdrl_not_delegated_to_drep_pv10_rejects_undelegated() {
        // PV=10: KeyHash reward account with no DRep delegation must be rejected.
        let cred_bytes = [0xAAu8; 28];
        let mut utxo_set = UtxoSet::new();
        let (tx, params) = make_withdrawal_tx(&mut utxo_set, cred_bytes, 10);

        // Empty vote_delegations — no delegation for this account
        let vote_delegations: HashSet<Hash32> = HashSet::new();

        // Also provide a matching reward account balance so withdrawal amount check passes
        let mut reward_accounts = imbl::HashMap::new();
        let cred_hash = Hash28::from_bytes(cred_bytes).to_hash32_padded();
        reward_accounts.insert(cred_hash, Lovelace(1_000_000));

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None, // registered_pools
            None, // current_treasury
            Some(&reward_accounts),
            None,                    // current_epoch
            None,                    // registered_dreps
            None,                    // registered_vrf_keys
            None,                    // node_network
            None,                    // committee_members
            None,                    // committee_resigned
            None,                    // stake_key_deposits
            None,                    // constitution_script_hash
            Some(&vote_delegations), // vote_delegations — empty, so should reject
        );

        assert!(result.is_err(), "Expected WdrlNotDelegatedToDRep; got Ok");
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::WdrlNotDelegatedToDRep { .. })),
            "Expected WdrlNotDelegatedToDRep; got: {errors:?}"
        );
    }

    #[test]
    fn test_wdrl_not_delegated_to_drep_pv10_accepts_delegated() {
        // PV=10: KeyHash reward account WITH DRep delegation must be accepted.
        let cred_bytes = [0xBBu8; 28];
        let mut utxo_set = UtxoSet::new();
        let (tx, params) = make_withdrawal_tx(&mut utxo_set, cred_bytes, 10);

        // vote_delegations contains the credential — delegation exists
        let cred_hash = Hash28::from_bytes(cred_bytes).to_hash32_padded();
        let mut vote_delegations: HashSet<Hash32> = HashSet::new();
        vote_delegations.insert(cred_hash);

        // Provide a matching reward account balance
        let mut reward_accounts = imbl::HashMap::new();
        reward_accounts.insert(cred_hash, Lovelace(1_000_000));

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None, // registered_pools
            None, // current_treasury
            Some(&reward_accounts),
            None,                    // current_epoch
            None,                    // registered_dreps
            None,                    // registered_vrf_keys
            None,                    // node_network
            None,                    // committee_members
            None,                    // committee_resigned
            None,                    // stake_key_deposits
            None,                    // constitution_script_hash
            Some(&vote_delegations), // vote_delegations — has the credential
        );

        // Should not have WdrlNotDelegatedToDRep (may have other errors e.g. MissingWitness)
        if let Err(errors) = result {
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::WdrlNotDelegatedToDRep { .. })),
                "Should NOT have WdrlNotDelegatedToDRep when account is delegated; got: {errors:?}"
            );
        }
    }

    #[test]
    fn test_wdrl_not_delegated_to_drep_pv9_skips_check() {
        // PV=9: The ConwayWdrlNotDelegatedToDRep check must NOT fire (rule only applies PV >= 10).
        let cred_bytes = [0xCCu8; 28];
        let mut utxo_set = UtxoSet::new();
        let (tx, params) = make_withdrawal_tx(&mut utxo_set, cred_bytes, 9);

        // Empty vote_delegations — but check should not fire at PV9
        let vote_delegations: HashSet<Hash32> = HashSet::new();

        // Provide matching reward account balance
        let mut reward_accounts = imbl::HashMap::new();
        let cred_hash = Hash28::from_bytes(cred_bytes).to_hash32_padded();
        reward_accounts.insert(cred_hash, Lovelace(1_000_000));

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None, // registered_pools
            None, // current_treasury
            Some(&reward_accounts),
            None,                    // current_epoch
            None,                    // registered_dreps
            None,                    // registered_vrf_keys
            None,                    // node_network
            None,                    // committee_members
            None,                    // committee_resigned
            None,                    // stake_key_deposits
            None,                    // constitution_script_hash
            Some(&vote_delegations), // vote_delegations — empty, but PV=9 so check skipped
        );

        // WdrlNotDelegatedToDRep must NOT appear at PV9
        if let Err(errors) = result {
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::WdrlNotDelegatedToDRep { .. })),
                "WdrlNotDelegatedToDRep must NOT fire at PV=9; got: {errors:?}"
            );
        }
    }

    // -------------------------------------------------------------------------
    // DisallowedVoters integration tests for `validate_transaction_with_context`
    //
    // These tests exercise the wiring path end-to-end: a Conway transaction
    // contains votes that target either a locally-submitted proposal (same tx)
    // or an active on-chain proposal (`context.active_proposals`), and the
    // validator must surface a single aggregated `DisallowedVoters` error
    // whose `violations` vec carries every (Voter, GovActionId) pair that
    // breaks the authority matrix.
    // -------------------------------------------------------------------------

    use std::collections::HashMap;

    use super::super::{validate_transaction_with_context, ActiveProposal, ValidationContext};
    use dugite_primitives::time::EpochNo;

    /// Build a Conway-era pv=10 ProtocolParameters for the integration tests.
    /// Uses post-bootstrap so the predicate is exercised on the live path.
    fn conway_pparams_pv10() -> ProtocolParameters {
        let mut p = ProtocolParameters::mainnet_defaults();
        p.protocol_version_major = 10;
        p
    }

    /// Build a Conway transaction whose body contains the given proposals and
    /// voting procedures but no inputs/outputs. This deliberately produces a
    /// `NoInputs` Phase-1 error so the predicate is exercised even if the
    /// caller's UTxO set is empty — we filter for `DisallowedVoters` only.
    fn make_gov_tx(
        proposals: Vec<ProposalProcedure>,
        voting_procedures: BTreeMap<Voter, BTreeMap<GovActionId, VotingProcedure>>,
    ) -> Transaction {
        Transaction {
            era: dugite_primitives::era::Era::Conway,
            hash: Hash32::from_bytes([0xAB; 32]),
            body: TransactionBody {
                inputs: vec![],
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
                voting_procedures,
                proposal_procedures: proposals,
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

    fn anchor_stub() -> Anchor {
        Anchor {
            url: String::new(),
            data_hash: Hash32::from_bytes([0u8; 32]),
        }
    }

    fn new_constitution_action() -> GovAction {
        GovAction::NewConstitution {
            prev_action_id: None,
            constitution: Constitution {
                anchor: anchor_stub(),
                script_hash: None,
            },
        }
    }

    fn new_constitution_proposal() -> ProposalProcedure {
        ProposalProcedure {
            deposit: Lovelace(1_000_000_000),
            return_addr: vec![0xe0; 29],
            gov_action: new_constitution_action(),
            anchor: anchor_stub(),
        }
    }

    fn spo_voter_for_test() -> Voter {
        Voter::StakePool(Hash32::from_bytes([0x55; 32]))
    }

    fn yes_vote() -> VotingProcedure {
        VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        }
    }

    /// Test 1: SPO votes Yes on a `NewConstitution` proposal submitted in the
    /// SAME transaction. The validator must surface a `DisallowedVoters`
    /// error with exactly one (Voter::StakePool, GovActionId) violation.
    #[test]
    fn test_validate_transaction_rejects_spo_voting_on_local_new_constitution() {
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        // The validator computes per-tx GovActionIds as (tx.hash, idx).
        // `make_gov_tx` always sets `tx.hash = [0xAB; 32]`, so we can pin the
        // expected action_id up front.
        let action_id = GovActionId {
            transaction_id: Hash32::from_bytes([0xAB; 32]),
            action_index: 0,
        };
        let mut votes = BTreeMap::new();
        votes.insert(action_id.clone(), yes_vote());
        let mut voting_procedures = BTreeMap::new();
        voting_procedures.insert(spo_voter_for_test(), votes);

        let tx = make_gov_tx(vec![new_constitution_proposal()], voting_procedures);
        debug_assert_eq!(
            tx.hash, action_id.transaction_id,
            "make_gov_tx must use the action_id's transaction_id"
        );

        let context = ValidationContext::new();
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        let errors = result.expect_err("expected DisallowedVoters predicate to fire");
        let dv = errors
            .iter()
            .find_map(|e| match e {
                ValidationError::DisallowedVoters { violations } => Some(violations),
                _ => None,
            })
            .unwrap_or_else(|| panic!("DisallowedVoters not in error set: {errors:?}"));
        assert_eq!(
            dv.len(),
            1,
            "expected exactly one (voter, action_id) violation, got: {dv:?}"
        );
        let (voter, vid) = &dv[0];
        assert!(
            matches!(voter, Voter::StakePool(_)),
            "voter must be StakePool, got: {voter:?}"
        );
        assert_eq!(
            vid, &action_id,
            "violation action_id must match the local proposal"
        );
    }

    /// Test 2: SPO votes on a `NewConstitution` proposal already on-chain
    /// (passed via `context.active_proposals`). Must produce
    /// `DisallowedVoters` with the corresponding active GovActionId.
    #[test]
    fn test_validate_transaction_rejects_spo_voting_on_active_proposal() {
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        // Active proposal lives in context, not in the tx body.
        let active_id = GovActionId {
            transaction_id: Hash32::from_bytes([0x77; 32]),
            action_index: 3,
        };
        let active_proposal = ActiveProposal {
            gov_action: new_constitution_action(),
            return_addr: vec![0xe0; 29],
            deposit: Lovelace(1_000_000_000),
            expires_after_epoch: EpochNo(500),
            proposed_in_epoch: EpochNo(490),
        };

        let mut active_proposals: HashMap<GovActionId, ActiveProposal> = HashMap::new();
        active_proposals.insert(active_id.clone(), active_proposal);

        let mut votes = BTreeMap::new();
        votes.insert(active_id.clone(), yes_vote());
        let mut voting_procedures = BTreeMap::new();
        voting_procedures.insert(spo_voter_for_test(), votes);

        let tx = make_gov_tx(vec![], voting_procedures);

        let context = ValidationContext::new().with_active_proposals(active_proposals);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        let errors = result.expect_err("expected DisallowedVoters predicate to fire");
        let dv = errors
            .iter()
            .find_map(|e| match e {
                ValidationError::DisallowedVoters { violations } => Some(violations),
                _ => None,
            })
            .unwrap_or_else(|| panic!("DisallowedVoters not in error set: {errors:?}"));
        assert_eq!(dv.len(), 1, "expected exactly one violation, got: {dv:?}");
        let (voter, vid) = &dv[0];
        assert!(
            matches!(voter, Voter::StakePool(_)),
            "voter must be StakePool, got: {voter:?}"
        );
        assert_eq!(
            vid, &active_id,
            "violation action_id must match the active proposal id"
        );
    }

    /// Test 3: Voter targets a GovActionId that exists in NEITHER the local
    /// proposals nor `active_proposals`. The unknown-action case is handled
    /// by `GovActionsDoNotExist` (a different predicate, out of scope for
    /// this task). `DisallowedVoters` must not fire.
    #[test]
    fn test_validate_transaction_skips_unknown_gov_action() {
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        let unknown_id = GovActionId {
            transaction_id: Hash32::from_bytes([0xEE; 32]),
            action_index: 0,
        };
        let mut votes = BTreeMap::new();
        votes.insert(unknown_id, yes_vote());
        let mut voting_procedures = BTreeMap::new();
        // Even an SPO voting Yes on an unknown action must not trigger
        // DisallowedVoters here — the action's type is unknown to this rule.
        voting_procedures.insert(spo_voter_for_test(), votes);

        let tx = make_gov_tx(vec![], voting_procedures);

        let context = ValidationContext::new();
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        // The tx will fail Phase-1 (NoInputs etc.) but DisallowedVoters must
        // not be among the errors.
        if let Err(errors) = result {
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::DisallowedVoters { .. })),
                "DisallowedVoters must not fire for unknown gov action; got: {errors:?}"
            );
        }
    }

    // -------------------------------------------------------------------------
    // VotersDoNotExist integration tests for `validate_transaction_with_context`
    //
    // These tests exercise the wiring path end-to-end: a Conway transaction
    // contains votes from a DRep / SPO / committee voter whose credential is
    // NOT registered in the corresponding registry, and the validator must
    // surface a `VotersDoNotExist` error aggregating every unknown voter.
    //
    // Critical ordering property: VotersDoNotExist takes precedence over
    // DisallowedVoters — when a voter is unknown, it must NOT also appear in
    // a DisallowedVoters error (Haskell `internVoter` partitions unknowns out
    // before the authority check).
    // -------------------------------------------------------------------------

    fn drep_voter_for_test() -> Voter {
        use dugite_primitives::credentials::Credential;
        Voter::DRep(Credential::VerificationKey(Hash28::from_bytes([0xDD; 28])))
    }

    fn info_proposal() -> ProposalProcedure {
        ProposalProcedure {
            deposit: Lovelace(1_000_000_000),
            return_addr: vec![0xe0; 29],
            gov_action: GovAction::InfoAction,
            anchor: anchor_stub(),
        }
    }

    /// Test 1: A DRep votes on an InfoAction proposal in the same tx, but the
    /// DRep's credential is not in `registered_dreps`. Expect
    /// `VotersDoNotExist` whose `voters` list contains exactly that DRep.
    /// (InfoAction is used so `DisallowedVoters` cannot fire for any voter
    /// type, isolating the VotersDoNotExist wiring.)
    #[test]
    fn test_validate_transaction_rejects_vote_from_unregistered_drep() {
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        let action_id = GovActionId {
            transaction_id: Hash32::from_bytes([0xAB; 32]),
            action_index: 0,
        };
        let mut votes = BTreeMap::new();
        votes.insert(action_id.clone(), yes_vote());
        let mut voting_procedures = BTreeMap::new();
        voting_procedures.insert(drep_voter_for_test(), votes);

        let tx = make_gov_tx(vec![info_proposal()], voting_procedures);

        // Empty registered_dreps — the voter's credential is not registered.
        let context = ValidationContext::new().with_dreps(HashSet::new());
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        let errors = result.expect_err("expected VotersDoNotExist predicate to fire");
        let unknown_voters = errors
            .iter()
            .find_map(|e| match e {
                ValidationError::VotersDoNotExist { voters } => Some(voters),
                _ => None,
            })
            .unwrap_or_else(|| panic!("VotersDoNotExist not in error set: {errors:?}"));
        assert_eq!(
            unknown_voters.len(),
            1,
            "expected exactly one unknown voter, got: {unknown_voters:?}"
        );
        assert!(
            matches!(&unknown_voters[0], Voter::DRep(_)),
            "unknown voter must be a DRep, got: {:?}",
            unknown_voters[0]
        );
    }

    /// Test 2: An SPO votes Yes on a `NewConstitution` proposal AND the SPO is
    /// not in `registered_pools`. Two predicates could fire here:
    ///   - VotersDoNotExist (pool unregistered)
    ///   - DisallowedVoters (SPO not allowed on NewConstitution)
    ///
    /// Per Haskell `internVoter`, only `VotersDoNotExist` must fire because
    /// unknown voters are partitioned out before the authority check runs.
    #[test]
    fn test_validate_transaction_voters_do_not_exist_takes_precedence_over_disallowed_voters() {
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        let action_id = GovActionId {
            transaction_id: Hash32::from_bytes([0xAB; 32]),
            action_index: 0,
        };
        let mut votes = BTreeMap::new();
        votes.insert(action_id.clone(), yes_vote());
        let mut voting_procedures = BTreeMap::new();
        // SPO is forbidden on NewConstitution AND unregistered.
        voting_procedures.insert(spo_voter_for_test(), votes);

        let tx = make_gov_tx(vec![new_constitution_proposal()], voting_procedures);

        // Empty registered_pools — the SPO is not registered.  Per
        // `is_voter_unknown`'s lenient default, an absent (None) registry is
        // treated as "voter known", so we MUST pass an empty set explicitly to
        // exercise the unknown branch.
        let context = ValidationContext::new().with_pools(HashSet::new());
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        let errors = result.expect_err("expected VotersDoNotExist predicate to fire");

        // VotersDoNotExist must fire and contain the SPO.
        let unknown_voters = errors
            .iter()
            .find_map(|e| match e {
                ValidationError::VotersDoNotExist { voters } => Some(voters),
                _ => None,
            })
            .unwrap_or_else(|| panic!("VotersDoNotExist not in error set: {errors:?}"));
        assert!(
            unknown_voters
                .iter()
                .any(|v| matches!(v, Voter::StakePool(_))),
            "VotersDoNotExist must contain the unregistered SPO, got: {unknown_voters:?}"
        );

        // DisallowedVoters must NOT fire for this voter — Haskell partitions
        // unknown voters out before the authority check.  No DisallowedVoters
        // error should be present at all (the SPO is the only voter).
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::DisallowedVoters { .. })),
            "DisallowedVoters must not fire when the only voter is already \
             reported under VotersDoNotExist; got: {errors:?}"
        );
    }

    /// Test 3: At PV=8 (pre-Conway), the VotersDoNotExist check is gated off,
    /// so even an unregistered DRep voting must not produce VotersDoNotExist.
    /// (The era-gating layer surfaces a separate `GovernancePreConway` error
    /// for the same input, but that's not what we're testing here.)
    #[test]
    fn test_validate_transaction_skips_voter_check_when_pv_below_9() {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 8;
        let utxo_set = UtxoSet::new();

        let action_id = GovActionId {
            transaction_id: Hash32::from_bytes([0xAB; 32]),
            action_index: 0,
        };
        let mut votes = BTreeMap::new();
        votes.insert(action_id, yes_vote());
        let mut voting_procedures = BTreeMap::new();
        voting_procedures.insert(drep_voter_for_test(), votes);

        let tx = make_gov_tx(vec![info_proposal()], voting_procedures);

        let context = ValidationContext::new().with_dreps(HashSet::new());
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        // The tx will fail Phase-1 (NoInputs, GovernancePreConway, etc.) but
        // VotersDoNotExist must not fire at PV=8.
        if let Err(errors) = result {
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::VotersDoNotExist { .. })),
                "VotersDoNotExist must not fire pre-Conway; got: {errors:?}"
            );
        }
    }

    // -------------------------------------------------------------------------
    // VotingOnExpiredGovAction integration tests for `validate_transaction_with_context`
    //
    // Per Haskell `checkVotesAreNotForExpiredActions` in
    // `Cardano.Ledger.Conway.Rules.Gov`, votes against an action whose
    // `gasExpiresAfter` is strictly less than the current epoch are rejected.
    // Boundary case (`current_epoch == gasExpiresAfter`) is allowed.
    //
    // Same-tx proposals are skipped because they were just submitted and
    // cannot be expired.  Precedence: VotersDoNotExist > VotingOnExpiredGovAction.
    // -------------------------------------------------------------------------

    /// A registered DRep votes Yes on an active on-chain InfoAction proposal
    /// whose `expires_after_epoch < current_epoch`.  The validator must
    /// surface a `VotingOnExpiredGovAction` error with one entry for the
    /// (voter, action_id, expires_after, current_epoch) tuple.
    #[test]
    fn test_validate_transaction_rejects_vote_on_expired_action() {
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        let active_id = GovActionId {
            transaction_id: Hash32::from_bytes([0x77; 32]),
            action_index: 0,
        };
        let active_proposal = ActiveProposal {
            gov_action: GovAction::InfoAction,
            return_addr: vec![0xe0; 29],
            deposit: Lovelace(1_000_000_000),
            expires_after_epoch: EpochNo(10),
            proposed_in_epoch: EpochNo(4),
        };
        let mut active_proposals: HashMap<GovActionId, ActiveProposal> = HashMap::new();
        active_proposals.insert(active_id.clone(), active_proposal);

        // DRep voter (registered) votes on the expired action.
        let drep_voter = drep_voter_for_test();
        let drep_credential_hash = match &drep_voter {
            Voter::DRep(cred) => cred.to_hash().to_hash32_padded(),
            _ => unreachable!("drep_voter_for_test returns Voter::DRep"),
        };
        let mut registered_dreps: HashSet<Hash32> = HashSet::new();
        registered_dreps.insert(drep_credential_hash);

        let mut votes = BTreeMap::new();
        votes.insert(active_id.clone(), yes_vote());
        let mut voting_procedures = BTreeMap::new();
        voting_procedures.insert(drep_voter, votes);

        let tx = make_gov_tx(vec![], voting_procedures);

        // current_epoch = 20, expires_after = 10 -> rejected.
        let context = ValidationContext::new()
            .with_active_proposals(active_proposals)
            .with_dreps(registered_dreps)
            .with_epoch(20);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        let errors = result.expect_err("expected VotingOnExpiredGovAction predicate to fire");
        let expired = errors
            .iter()
            .find_map(|e| match e {
                ValidationError::VotingOnExpiredGovAction { expired_votes } => Some(expired_votes),
                _ => None,
            })
            .unwrap_or_else(|| panic!("VotingOnExpiredGovAction not in error set: {errors:?}"));
        assert_eq!(
            expired.len(),
            1,
            "expected exactly one expired-vote tuple, got: {expired:?}"
        );
        let (voter, vid, expires_after, current_epoch) = &expired[0];
        assert!(
            matches!(voter, Voter::DRep(_)),
            "voter must be DRep, got: {voter:?}"
        );
        assert_eq!(vid, &active_id, "action id must match active proposal");
        assert_eq!(*expires_after, 10, "expires_after must be from proposal");
        assert_eq!(*current_epoch, 20, "current_epoch must be from context");
    }

    /// A registered DRep votes Yes on a proposal submitted in the SAME tx.
    /// Same-tx proposals are always considered current (they were just
    /// submitted), so `VotingOnExpiredGovAction` must NOT fire — even though
    /// the active-proposals map (irrelevant in this case) and a generous
    /// `current_epoch` would otherwise put it in the past.
    #[test]
    fn test_validate_transaction_skips_expiry_check_for_same_tx_proposal() {
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        // Local proposal — id is (tx.hash, 0).
        let local_id = GovActionId {
            transaction_id: Hash32::from_bytes([0xAB; 32]),
            action_index: 0,
        };

        // DRep voter (registered) votes on the local proposal.
        let drep_voter = drep_voter_for_test();
        let drep_credential_hash = match &drep_voter {
            Voter::DRep(cred) => cred.to_hash().to_hash32_padded(),
            _ => unreachable!("drep_voter_for_test returns Voter::DRep"),
        };
        let mut registered_dreps: HashSet<Hash32> = HashSet::new();
        registered_dreps.insert(drep_credential_hash);

        let mut votes = BTreeMap::new();
        votes.insert(local_id.clone(), yes_vote());
        let mut voting_procedures = BTreeMap::new();
        voting_procedures.insert(drep_voter, votes);

        let tx = make_gov_tx(vec![info_proposal()], voting_procedures);
        debug_assert_eq!(
            tx.hash, local_id.transaction_id,
            "make_gov_tx must use the local action_id's transaction_id"
        );

        // current_epoch = 9999 — would obviously be past any expiry, but the
        // local-proposal branch must be skipped entirely.  An empty
        // active_proposals map is provided so the predicate's wiring runs.
        let active_proposals: HashMap<GovActionId, ActiveProposal> = HashMap::new();
        let context = ValidationContext::new()
            .with_active_proposals(active_proposals)
            .with_dreps(registered_dreps)
            .with_epoch(9999);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        // The tx will fail Phase-1 (NoInputs etc.) but
        // VotingOnExpiredGovAction must not be among the errors.
        if let Err(errors) = result {
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::VotingOnExpiredGovAction { .. })),
                "VotingOnExpiredGovAction must not fire for same-tx proposal; got: {errors:?}"
            );
        }
    }

    /// An UNREGISTERED DRep votes on an expired active proposal.  Two
    /// predicates could fire here (VotersDoNotExist and
    /// VotingOnExpiredGovAction).  Per the precedence chain, only
    /// `VotersDoNotExist` must fire; `VotingOnExpiredGovAction` must NOT
    /// fire for the same voter (Haskell partitions unknown voters out
    /// before any further per-voter check).
    #[test]
    fn test_validate_transaction_voters_do_not_exist_takes_precedence_over_voting_on_expired() {
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        // Active on-chain proposal that has expired.
        let active_id = GovActionId {
            transaction_id: Hash32::from_bytes([0x77; 32]),
            action_index: 0,
        };
        let active_proposal = ActiveProposal {
            gov_action: GovAction::InfoAction,
            return_addr: vec![0xe0; 29],
            deposit: Lovelace(1_000_000_000),
            expires_after_epoch: EpochNo(10),
            proposed_in_epoch: EpochNo(4),
        };
        let mut active_proposals: HashMap<GovActionId, ActiveProposal> = HashMap::new();
        active_proposals.insert(active_id.clone(), active_proposal);

        // DRep voter is NOT in registered_dreps.
        let drep_voter = drep_voter_for_test();
        let mut votes = BTreeMap::new();
        votes.insert(active_id.clone(), yes_vote());
        let mut voting_procedures = BTreeMap::new();
        voting_procedures.insert(drep_voter, votes);

        let tx = make_gov_tx(vec![], voting_procedures);

        // current_epoch=20 with expires_after=10 would make
        // VotingOnExpiredGovAction fire, but the unregistered DRep must be
        // partitioned out first.  Empty registered_dreps explicitly enables
        // the unknown-voter branch (None defaults to "treat as known").
        let context = ValidationContext::new()
            .with_active_proposals(active_proposals)
            .with_dreps(HashSet::new())
            .with_epoch(20);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        let errors = result.expect_err("expected VotersDoNotExist predicate to fire");

        // Direction 1: VotersDoNotExist DOES fire and contains the DRep voter.
        let unknown_voters = errors
            .iter()
            .find_map(|e| match e {
                ValidationError::VotersDoNotExist { voters } => Some(voters),
                _ => None,
            })
            .unwrap_or_else(|| panic!("VotersDoNotExist not in error set: {errors:?}"));
        assert!(
            unknown_voters.iter().any(|v| matches!(v, Voter::DRep(_))),
            "VotersDoNotExist must contain the unregistered DRep, got: {unknown_voters:?}"
        );

        // Direction 2: VotingOnExpiredGovAction must NOT fire for the
        // same voter — Haskell partitions unknown voters out before further
        // per-voter checks.
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::VotingOnExpiredGovAction { .. })),
            "VotingOnExpiredGovAction must not fire when the only voter is already \
             reported under VotersDoNotExist; got: {errors:?}"
        );
    }

    // -------------------------------------------------------------------------
    // ProposalReturnAccountDoesNotExist integration tests for
    // `validate_transaction_with_context`
    //
    // Per Haskell `processProposal` in `Cardano.Ledger.Conway.Rules.Gov`, every
    // proposal procedure's `pProcReturnAddr` credential must be registered.
    // The check is **skipped during Conway bootstrap** (`pvMajor == 9`) and
    // runs from PV >= 10 onwards.  The lenient default (`reward_accounts =
    // None`) skips the check.
    // -------------------------------------------------------------------------

    /// Build a 29-byte reward address (header `0xe0` for key-credential) over
    /// the given 28-byte credential hash.  Mirrors the helper in conway.rs's
    /// unit-test module so the integration tests speak the same shape.
    fn return_addr_29_key(cred_byte: u8) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(29);
        bytes.push(0xe0);
        bytes.extend_from_slice(&[cred_byte; 28]);
        bytes
    }

    /// Build an InfoAction proposal procedure with the given return_addr
    /// bytes.  InfoAction is used so no DisallowedVoters / authority check
    /// can interfere with the test.
    fn info_proposal_with_return_addr(return_addr: Vec<u8>) -> ProposalProcedure {
        ProposalProcedure {
            deposit: Lovelace(1_000_000_000),
            return_addr,
            gov_action: GovAction::InfoAction,
            anchor: Anchor {
                url: String::new(),
                data_hash: Hash32::from_bytes([0u8; 32]),
            },
        }
    }

    /// A Conway PV=10 transaction submits a proposal whose return_addr
    /// credential is not in `reward_accounts`.  The validator must surface
    /// a `ProposalReturnAccountDoesNotExist` error whose `bad_addrs` payload
    /// contains the proposal's hex-encoded return address.
    #[test]
    fn test_validate_transaction_rejects_proposal_with_unregistered_return_addr_post_bootstrap() {
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        let proposal = info_proposal_with_return_addr(return_addr_29_key(0x88));
        let expected_hex: String = proposal.return_addr.iter().fold(String::new(), |mut s, b| {
            use std::fmt::Write;
            let _ = write!(s, "{b:02x}");
            s
        });
        let tx = make_gov_tx(vec![proposal], BTreeMap::new());

        // Reward-accounts map carries an unrelated credential; the proposal's
        // [0x88; 28] credential is definitely not registered.
        let mut accounts: HashMap<Hash32, Lovelace> = HashMap::new();
        accounts.insert(
            Hash28::from_bytes([0x11; 28]).to_hash32_padded(),
            Lovelace(0),
        );
        let context = ValidationContext::new().with_reward_accounts(accounts);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        let errors =
            result.expect_err("expected ProposalReturnAccountDoesNotExist predicate to fire");
        let bad_addrs = errors
            .iter()
            .find_map(|e| match e {
                ValidationError::ProposalReturnAccountDoesNotExist { bad_addrs } => Some(bad_addrs),
                _ => None,
            })
            .unwrap_or_else(|| {
                panic!("ProposalReturnAccountDoesNotExist not in error set: {errors:?}")
            });
        assert_eq!(
            bad_addrs.len(),
            1,
            "expected exactly one bad return-addr, got: {bad_addrs:?}"
        );
        assert_eq!(
            bad_addrs[0], expected_hex,
            "bad_addrs payload must be the proposal's hex-encoded return_addr"
        );
    }

    /// At PV=9 (Conway bootstrap), the predicate is skipped, so a proposal
    /// whose return_addr credential is unregistered must NOT produce
    /// `ProposalReturnAccountDoesNotExist`.  The Phase-1 layer is still
    /// expected to reject the tx (NoInputs etc.), but the GOV-bootstrap
    /// predicate must be quiet.
    #[test]
    fn test_validate_transaction_skips_proposal_return_addr_check_in_bootstrap() {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway bootstrap.
        let utxo_set = UtxoSet::new();

        let proposal = info_proposal_with_return_addr(return_addr_29_key(0x88));
        let tx = make_gov_tx(vec![proposal], BTreeMap::new());

        // Empty reward-accounts — the credential is unregistered, but the
        // bootstrap-phase skip must short-circuit the check.
        let context = ValidationContext::new().with_reward_accounts(HashMap::new());
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        if let Err(errors) = result {
            assert!(
                !errors.iter().any(|e| matches!(
                    e,
                    ValidationError::ProposalReturnAccountDoesNotExist { .. }
                )),
                "ProposalReturnAccountDoesNotExist must not fire at PV=9 (bootstrap); \
                 got: {errors:?}"
            );
        }
    }

    /// At PV=10 with a properly registered return-addr credential, the
    /// predicate must NOT produce `ProposalReturnAccountDoesNotExist`.
    /// Other Phase-1 errors (NoInputs etc.) may still be present — we only
    /// assert this specific predicate is absent.
    #[test]
    fn test_validate_transaction_proposal_with_registered_return_addr_accepted() {
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        let proposal = info_proposal_with_return_addr(return_addr_29_key(0x88));

        // Compute the canonical lookup key the predicate will use, then seed
        // reward_accounts with exactly that key so the credential is registered.
        let key = crate::state::LedgerState::reward_account_to_hash(&proposal.return_addr);
        let mut accounts: HashMap<Hash32, Lovelace> = HashMap::new();
        accounts.insert(key, Lovelace(0));

        let tx = make_gov_tx(vec![proposal], BTreeMap::new());
        let context = ValidationContext::new().with_reward_accounts(accounts);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        if let Err(errors) = result {
            assert!(
                !errors.iter().any(|e| matches!(
                    e,
                    ValidationError::ProposalReturnAccountDoesNotExist { .. }
                )),
                "ProposalReturnAccountDoesNotExist must not fire when the return-addr \
                 credential is registered; got: {errors:?}"
            );
        }
    }

    // -------------------------------------------------------------------------
    // ProposalProcedureNetworkIdMismatch integration tests for
    // `validate_transaction_with_context`
    //
    // Per Haskell `processProposal` in `Cardano.Ledger.Conway.Rules.Gov`, every
    // proposal procedure's `pProcReturnAddr` must be on the same network as
    // the node.  Bit 0 of the reward-account header byte encodes the network
    // (`0` = testnet, `1` = mainnet).  This check is **always enforced** —
    // there is NO Conway-bootstrap skip (unlike
    // `ProposalReturnAccountDoesNotExist`).  The lenient default
    // (`node_network = None`) skips the check.
    // -------------------------------------------------------------------------

    /// Build a 29-byte reward address whose header network bit is the given
    /// value (0 = testnet, 1 = mainnet).  Header high nibble `0xe0` (key
    /// credential, stake/reward address); low bit flipped accordingly.
    fn return_addr_29_for_network(network_bit: u8) -> Vec<u8> {
        let header: u8 = 0xe0 | (network_bit & 0x01);
        let mut bytes = Vec::with_capacity(29);
        bytes.push(header);
        bytes.extend_from_slice(&[0x88u8; 28]);
        bytes
    }

    /// A Conway PV=10 transaction submits a proposal whose return_addr
    /// network does not match the node's configured network.  The
    /// validator must surface a `ProposalProcedureNetworkIdMismatch` error
    /// whose `mismatched` payload carries the proposal's hex-encoded
    /// return_addr and the actual mismatched network value.
    #[test]
    fn test_validate_transaction_rejects_proposal_with_wrong_network_return_addr() {
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        // Node is mainnet; proposal's return_addr is testnet.
        let return_addr = return_addr_29_for_network(0);
        let expected_hex: String = return_addr.iter().fold(String::new(), |mut s, b| {
            use std::fmt::Write;
            let _ = write!(s, "{b:02x}");
            s
        });
        let proposal = info_proposal_with_return_addr(return_addr);
        let tx = make_gov_tx(vec![proposal], BTreeMap::new());

        let context =
            ValidationContext::new().with_network(dugite_primitives::network::NetworkId::Mainnet);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        let errors =
            result.expect_err("expected ProposalProcedureNetworkIdMismatch predicate to fire");
        let (expected, mismatched) = errors
            .iter()
            .find_map(|e| match e {
                ValidationError::ProposalProcedureNetworkIdMismatch {
                    expected,
                    mismatched,
                } => Some((*expected, mismatched)),
                _ => None,
            })
            .unwrap_or_else(|| {
                panic!("ProposalProcedureNetworkIdMismatch not in error set: {errors:?}")
            });
        assert_eq!(expected, 1, "node is mainnet -> expected = 1");
        assert_eq!(
            mismatched.len(),
            1,
            "expected exactly one mismatched return-addr, got: {mismatched:?}"
        );
        assert_eq!(
            mismatched[0].0, expected_hex,
            "mismatched payload must carry the proposal's hex-encoded return_addr"
        );
        assert_eq!(
            mismatched[0].1, 0,
            "mismatched payload must carry the actual network bit (0 = testnet)"
        );
    }

    /// At PV=9 (Conway bootstrap), the predicate is **still enforced** —
    /// unlike `ProposalReturnAccountDoesNotExist`, there is no
    /// bootstrap-phase skip for the network-id check.  This test proves
    /// the validator surfaces `ProposalProcedureNetworkIdMismatch` even at
    /// PV=9.
    #[test]
    fn test_validate_transaction_rejects_proposal_wrong_network_in_bootstrap() {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway bootstrap.
        let utxo_set = UtxoSet::new();

        // Node is mainnet; proposal is testnet.
        let proposal = info_proposal_with_return_addr(return_addr_29_for_network(0));
        let tx = make_gov_tx(vec![proposal], BTreeMap::new());

        let context =
            ValidationContext::new().with_network(dugite_primitives::network::NetworkId::Mainnet);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        let errors = result.expect_err("expected ProposalProcedureNetworkIdMismatch even at PV=9");
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::ProposalProcedureNetworkIdMismatch { .. }
            )),
            "ProposalProcedureNetworkIdMismatch MUST fire at PV=9 (no bootstrap skip); \
             got: {errors:?}"
        );
    }

    /// At PV=10 with a return_addr whose network matches the node, the
    /// predicate must NOT produce `ProposalProcedureNetworkIdMismatch`.
    /// Other Phase-1 errors (NoInputs etc.) may still be present — we only
    /// assert this specific predicate is absent.
    #[test]
    fn test_validate_transaction_proposal_correct_network_accepted() {
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        // Node is mainnet; proposal's return_addr is also mainnet.
        let proposal = info_proposal_with_return_addr(return_addr_29_for_network(1));
        let tx = make_gov_tx(vec![proposal], BTreeMap::new());

        let context =
            ValidationContext::new().with_network(dugite_primitives::network::NetworkId::Mainnet);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        if let Err(errors) = result {
            assert!(
                !errors.iter().any(|e| matches!(
                    e,
                    ValidationError::ProposalProcedureNetworkIdMismatch { .. }
                )),
                "ProposalProcedureNetworkIdMismatch must not fire when the return-addr \
                 network matches the node; got: {errors:?}"
            );
        }
    }

    // -------------------------------------------------------------------------
    // TreasuryWithdrawalsNetworkIdMismatch integration tests for
    // `validate_transaction_with_context`
    //
    // Per Haskell `processProposal` in `Cardano.Ledger.Conway.Rules.Gov`
    // (TreasuryWithdrawals branch), every destination address in the
    // withdrawals map must be on the same network as the node.  Bit 0 of the
    // reward-account header byte encodes the network (`0` = testnet,
    // `1` = mainnet).  This check is **always enforced** — there is NO
    // Conway-bootstrap skip.  All mismatched destinations across all TW
    // proposals are aggregated into a single error.
    // -------------------------------------------------------------------------

    /// Build a 29-byte reward address whose header network bit is the given
    /// value (0 = testnet, 1 = mainnet) and whose 28-byte credential is
    /// `[cred_byte; 28]`.
    fn reward_addr_29(network_bit: u8, cred_byte: u8) -> Vec<u8> {
        let header: u8 = 0xe0 | (network_bit & 0x01);
        let mut bytes = Vec::with_capacity(29);
        bytes.push(header);
        bytes.extend_from_slice(&[cred_byte; 28]);
        bytes
    }

    /// Build a `TreasuryWithdrawals` proposal whose destinations are the
    /// given `(reward_addr_bytes, lovelace)` entries.  `return_addr` is set
    /// to mainnet so the proposal's *own* network-id check is satisfied;
    /// only the withdrawal-destinations check is exercised.
    fn treasury_withdrawals_proposal_for_test(
        entries: Vec<(Vec<u8>, Lovelace)>,
    ) -> ProposalProcedure {
        let withdrawals: BTreeMap<Vec<u8>, Lovelace> = entries.into_iter().collect();
        ProposalProcedure {
            deposit: Lovelace(1_000_000_000),
            return_addr: reward_addr_29(1, 0xCC),
            gov_action: GovAction::TreasuryWithdrawals {
                withdrawals,
                policy_hash: None,
            },
            anchor: anchor_stub(),
        }
    }

    /// Post-bootstrap: a TreasuryWithdrawals proposal carries a destination
    /// whose network does not match the node.  The validator must surface
    /// `TreasuryWithdrawalsNetworkIdMismatch` whose `mismatched` payload
    /// contains the offending hex address and `actual = 0` (testnet).
    #[test]
    fn test_validate_transaction_rejects_tw_wrong_network_post_bootstrap() {
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        // Node = mainnet; one entry on testnet.
        let bad = reward_addr_29(0, 0x11);
        let bad_hex: String = bad.iter().fold(String::new(), |mut s, b| {
            use std::fmt::Write;
            let _ = write!(s, "{b:02x}");
            s
        });
        let proposal = treasury_withdrawals_proposal_for_test(vec![(bad, Lovelace(42))]);
        let tx = make_gov_tx(vec![proposal], BTreeMap::new());

        let context =
            ValidationContext::new().with_network(dugite_primitives::network::NetworkId::Mainnet);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        let errors =
            result.expect_err("expected TreasuryWithdrawalsNetworkIdMismatch predicate to fire");
        let (expected, mismatched) = errors
            .iter()
            .find_map(|e| match e {
                ValidationError::TreasuryWithdrawalsNetworkIdMismatch {
                    expected,
                    mismatched,
                } => Some((*expected, mismatched)),
                _ => None,
            })
            .unwrap_or_else(|| {
                panic!("TreasuryWithdrawalsNetworkIdMismatch not in error set: {errors:?}")
            });
        assert_eq!(expected, 1, "node is mainnet -> expected = 1");
        assert_eq!(mismatched.len(), 1, "exactly one mismatched destination");
        assert_eq!(mismatched[0].0, bad_hex);
        assert_eq!(mismatched[0].1, 0, "actual must be 0 (testnet)");
    }

    /// At PV=9 (Conway bootstrap) the TreasuryWithdrawals network-id check
    /// is **still enforced** — there is no bootstrap skip for this rule.
    #[test]
    fn test_validate_transaction_rejects_tw_wrong_network_in_bootstrap() {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway bootstrap.
        let utxo_set = UtxoSet::new();

        // Node = mainnet; destination on testnet.
        let bad = reward_addr_29(0, 0x22);
        let proposal = treasury_withdrawals_proposal_for_test(vec![(bad, Lovelace(7))]);
        let tx = make_gov_tx(vec![proposal], BTreeMap::new());

        let context =
            ValidationContext::new().with_network(dugite_primitives::network::NetworkId::Mainnet);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        let errors =
            result.expect_err("expected TreasuryWithdrawalsNetworkIdMismatch even at PV=9");
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::TreasuryWithdrawalsNetworkIdMismatch { .. }
            )),
            "TreasuryWithdrawalsNetworkIdMismatch MUST fire at PV=9 (no bootstrap skip); \
             got: {errors:?}"
        );
    }

    /// Multiple TreasuryWithdrawals proposals each with mismatched
    /// destinations give ONE `TreasuryWithdrawalsNetworkIdMismatch` PER
    /// proposal, each carrying that proposal's mismatches
    /// (Gov.hs L538-544 runs inside `processProposal`, folded per proposal at
    /// L568-570).
    #[test]
    fn test_validate_transaction_reports_tw_mismatches_per_proposal() {
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        // Node = mainnet.  Two TW proposals, each with two testnet
        // destinations -> 4 mismatches total in one error.
        let p1 = treasury_withdrawals_proposal_for_test(vec![
            (reward_addr_29(0, 0xAA), Lovelace(1)),
            (reward_addr_29(0, 0xBB), Lovelace(2)),
        ]);
        let p2 = treasury_withdrawals_proposal_for_test(vec![
            (reward_addr_29(0, 0xCC), Lovelace(3)),
            (reward_addr_29(0, 0xDD), Lovelace(4)),
        ]);
        let tx = make_gov_tx(vec![p1, p2], BTreeMap::new());

        let context =
            ValidationContext::new().with_network(dugite_primitives::network::NetworkId::Mainnet);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        let errors =
            result.expect_err("expected TreasuryWithdrawalsNetworkIdMismatch predicate to fire");
        let count = errors
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    ValidationError::TreasuryWithdrawalsNetworkIdMismatch { .. }
                )
            })
            .count();
        assert_eq!(count, 2, "one error per proposal");
        let sizes: Vec<usize> = errors
            .iter()
            .filter_map(|e| match e {
                ValidationError::TreasuryWithdrawalsNetworkIdMismatch { mismatched, .. } => {
                    Some(mismatched.len())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            sizes,
            vec![2, 2],
            "each proposal carries its own 2 mismatches"
        );
    }

    // -------------------------------------------------------------------------
    // ZeroTreasuryWithdrawals integration tests for
    // `validate_transaction_with_context`
    //
    // Per Haskell `processProposal` (TreasuryWithdrawals branch), the sum of
    // every withdrawal entry's `Coin` must be strictly positive.  The check
    // is **skipped during Conway bootstrap** (PV == 9).
    // -------------------------------------------------------------------------

    /// Build a TreasuryWithdrawals proposal whose entries all match the
    /// node's network (so the network-id check is satisfied) and whose
    /// `return_addr` is mainnet (so the proposal-procedure network check
    /// is also satisfied).  All entries are zero-Coin so `sum == 0`.
    fn tw_proposal_mainnet_zero_sum() -> ProposalProcedure {
        let mut a = vec![0xe1u8];
        a.extend_from_slice(&[0xAAu8; 28]);
        let mut b = vec![0xe1u8];
        b.extend_from_slice(&[0xBBu8; 28]);
        let mut withdrawals: BTreeMap<Vec<u8>, Lovelace> = BTreeMap::new();
        withdrawals.insert(a, Lovelace(0));
        withdrawals.insert(b, Lovelace(0));
        ProposalProcedure {
            deposit: Lovelace(1_000_000_000),
            return_addr: reward_addr_29(1, 0xCC),
            gov_action: GovAction::TreasuryWithdrawals {
                withdrawals,
                policy_hash: None,
            },
            anchor: anchor_stub(),
        }
    }

    /// Post-bootstrap (PV=10): a TreasuryWithdrawals proposal whose total
    /// amount is zero must surface `ZeroTreasuryWithdrawals` whose
    /// `offending_proposals` carries the proposal's hex `return_addr`.
    #[test]
    fn test_validate_transaction_rejects_zero_tw_post_bootstrap() {
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        let proposal = tw_proposal_mainnet_zero_sum();
        let expected_id_hex: String =
            proposal.return_addr.iter().fold(String::new(), |mut s, b| {
                use std::fmt::Write;
                let _ = write!(s, "{b:02x}");
                s
            });
        let tx = make_gov_tx(vec![proposal], BTreeMap::new());

        let context =
            ValidationContext::new().with_network(dugite_primitives::network::NetworkId::Mainnet);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        let errors = result.expect_err("expected ZeroTreasuryWithdrawals predicate to fire");
        let offending = errors
            .iter()
            .find_map(|e| match e {
                ValidationError::ZeroTreasuryWithdrawals {
                    offending_proposals,
                } => Some(offending_proposals),
                _ => None,
            })
            .unwrap_or_else(|| panic!("ZeroTreasuryWithdrawals not in error set: {errors:?}"));
        assert_eq!(offending.len(), 1, "exactly one offending proposal");
        assert_eq!(offending[0], expected_id_hex);
    }

    /// At PV=9 (Conway bootstrap) the zero-sum check is skipped, so the
    /// validator must NOT produce `ZeroTreasuryWithdrawals` even for a
    /// zero-sum TreasuryWithdrawals proposal.  Other Phase-1 errors may
    /// still be present.
    #[test]
    fn test_validate_transaction_skips_zero_tw_in_bootstrap() {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway bootstrap.
        let utxo_set = UtxoSet::new();

        let proposal = tw_proposal_mainnet_zero_sum();
        let tx = make_gov_tx(vec![proposal], BTreeMap::new());

        let context =
            ValidationContext::new().with_network(dugite_primitives::network::NetworkId::Mainnet);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        if let Err(errors) = result {
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::ZeroTreasuryWithdrawals { .. })),
                "ZeroTreasuryWithdrawals must not fire at PV=9 (bootstrap); got: {errors:?}"
            );
        }
    }

    // -------------------------------------------------------------------------
    // ConflictingCommitteeUpdate integration tests for
    // `validate_transaction_with_context`
    //
    // Per Haskell `processProposal` (UpdateCommittee branch), the
    // intersection of the add-set keys and the remove-set must be empty.
    // **Always enforced** — no Conway-bootstrap skip.
    // -------------------------------------------------------------------------

    /// Build an `UpdateCommittee` proposal with the given add and remove
    /// sets.  Threshold is 1/2.  `return_addr` mainnet so the network-id
    /// check passes.
    fn update_committee_proposal_for_test(
        members_to_add: BTreeMap<dugite_primitives::credentials::Credential, u64>,
        members_to_remove: Vec<dugite_primitives::credentials::Credential>,
    ) -> ProposalProcedure {
        ProposalProcedure {
            deposit: Lovelace(1_000_000_000),
            return_addr: reward_addr_29(1, 0xCC),
            gov_action: GovAction::UpdateCommittee {
                prev_action_id: None,
                members_to_remove,
                members_to_add,
                threshold: Rational {
                    numerator: 1,
                    denominator: 2,
                },
            },
            anchor: anchor_stub(),
        }
    }

    /// Post-bootstrap: an `UpdateCommittee` proposal both adds and removes
    /// the same credential; validator must surface
    /// `ConflictingCommitteeUpdate` whose `conflicts` carries the typed
    /// hash hex of the conflicting credential.
    #[test]
    fn test_validate_transaction_rejects_conflicting_committee_update_post_bootstrap() {
        use dugite_primitives::credentials::Credential;

        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        let cred = Credential::VerificationKey(Hash28::from_bytes([0x44; 28]));
        let mut adds: BTreeMap<Credential, u64> = BTreeMap::new();
        adds.insert(cred.clone(), 100);
        let proposal = update_committee_proposal_for_test(adds, vec![cred.clone()]);
        let tx = make_gov_tx(vec![proposal], BTreeMap::new());

        let context =
            ValidationContext::new().with_network(dugite_primitives::network::NetworkId::Mainnet);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        let errors = result.expect_err("expected ConflictingCommitteeUpdate predicate to fire");
        let conflicts = errors
            .iter()
            .find_map(|e| match e {
                ValidationError::ConflictingCommitteeUpdate { conflicts } => Some(conflicts),
                _ => None,
            })
            .unwrap_or_else(|| panic!("ConflictingCommitteeUpdate not in error set: {errors:?}"));
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0], cred.to_typed_hash32().to_hex());
    }

    // -------------------------------------------------------------------------
    // #1026: DisallowedProposalDuringBootstrap (ConwayGovPredFailure tag 12)
    //
    // These are the tests that prove the predicate is WIRED into the live
    // `validate_transaction_with_context` path, not merely that a helper
    // function returns the right boolean. #977's lesson: eight unit tests were
    // green while the production path did nothing, because they all drove a
    // `#[doc(hidden)]` helper instead of the real dispatch.
    // -------------------------------------------------------------------------

    /// Build a bootstrap-DISALLOWED proposal (TreasuryWithdrawals).
    fn treasury_withdrawal_proposal_for_test() -> ProposalProcedure {
        ProposalProcedure {
            deposit: Lovelace(1_000_000),
            return_addr: std::iter::once(0xE1)
                .chain(std::iter::repeat_n(0x11, 28))
                .collect(),
            gov_action: dugite_primitives::transaction::GovAction::TreasuryWithdrawals {
                withdrawals: BTreeMap::new(),
                policy_hash: None,
            },
            anchor: dugite_primitives::transaction::Anchor {
                url: "https://x".to_string(),
                data_hash: Hash32::from_bytes([0xAA; 32]),
            },
        }
    }

    /// Build a bootstrap-ALLOWED proposal (InfoAction).
    fn info_action_proposal_for_test() -> ProposalProcedure {
        ProposalProcedure {
            deposit: Lovelace(1_000_000),
            return_addr: std::iter::once(0xE1)
                .chain(std::iter::repeat_n(0x11, 28))
                .collect(),
            gov_action: dugite_primitives::transaction::GovAction::InfoAction,
            anchor: dugite_primitives::transaction::Anchor {
                url: "https://x".to_string(),
                data_hash: Hash32::from_bytes([0xAA; 32]),
            },
        }
    }

    /// At PV9 a `TreasuryWithdrawals` proposal MUST be rejected with
    /// `DisallowedProposalDuringBootstrap`. Before #1026 dugite accepted it —
    /// accept-where-Haskell-rejects.
    #[test]
    fn treasury_withdrawal_proposal_rejected_during_bootstrap_pv9() {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;
        let utxo_set = UtxoSet::new();

        let tx = make_gov_tx(
            vec![treasury_withdrawal_proposal_for_test()],
            BTreeMap::new(),
        );
        let context =
            ValidationContext::new().with_network(dugite_primitives::network::NetworkId::Mainnet);
        let errors =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context)
                .expect_err("a TreasuryWithdrawals proposal must be rejected at PV9");

        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::DisallowedProposalDuringBootstrap { .. })),
            "DisallowedProposalDuringBootstrap MUST fire at PV9 for TreasuryWithdrawals \
             (#1026); got: {errors:?}"
        );
    }

    /// The PV gate: at PV10 the same proposal must NOT raise this predicate.
    /// `hardforkConwayBootstrapPhase pv = pvMajor pv == natVersion @9`, so an
    /// over-broad fix that rejected TreasuryWithdrawals on live networks would
    /// be a false-reject far worse than the gap it closed.
    #[test]
    fn treasury_withdrawal_proposal_allowed_post_bootstrap_pv10() {
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        let tx = make_gov_tx(
            vec![treasury_withdrawal_proposal_for_test()],
            BTreeMap::new(),
        );
        let context =
            ValidationContext::new().with_network(dugite_primitives::network::NetworkId::Mainnet);
        // The tx still fails (no inputs), so filter for THIS predicate only.
        let errors =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context)
                .expect_err("tx has no inputs, so it fails for unrelated reasons");

        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::DisallowedProposalDuringBootstrap { .. })),
            "DisallowedProposalDuringBootstrap must NOT fire at PV10 — the bootstrap \
             phase is PV9 only; got: {errors:?}"
        );
    }

    /// An `InfoAction` proposal is bootstrap-ALLOWED and must not raise the
    /// predicate even at PV9. Without this, a fix that rejected every proposal
    /// during bootstrap would pass the test above.
    #[test]
    fn info_action_proposal_allowed_during_bootstrap_pv9() {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;
        let utxo_set = UtxoSet::new();

        let tx = make_gov_tx(vec![info_action_proposal_for_test()], BTreeMap::new());
        let context =
            ValidationContext::new().with_network(dugite_primitives::network::NetworkId::Mainnet);
        let errors =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context)
                .expect_err("tx has no inputs, so it fails for unrelated reasons");

        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::DisallowedProposalDuringBootstrap { .. })),
            "InfoAction is a bootstrap action and must stay proposable at PV9; got: {errors:?}"
        );
    }

    /// The payload must identify WHICH proposal failed, so a tx carrying several
    /// proposals is diagnosable — and it must carry the whole
    /// `ProposalProcedure`, which is what lets the N2C encoder emit a byte-exact
    /// GOV tag-12 frame instead of a generic `ConwayMempoolFailure`.
    #[test]
    fn disallowed_proposal_during_bootstrap_payload_identifies_the_proposal() {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;
        let utxo_set = UtxoSet::new();

        // index 0 allowed, index 1 disallowed.
        let tx = make_gov_tx(
            vec![
                info_action_proposal_for_test(),
                treasury_withdrawal_proposal_for_test(),
            ],
            BTreeMap::new(),
        );
        let context =
            ValidationContext::new().with_network(dugite_primitives::network::NetworkId::Mainnet);
        let errors =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context)
                .expect_err("the disallowed proposal must reject the tx");

        let found = errors
            .iter()
            .find_map(|e| match e {
                ValidationError::DisallowedProposalDuringBootstrap {
                    action_index,
                    action_type,
                    proposal,
                } => Some((*action_index, *action_type, proposal.clone())),
                _ => None,
            })
            .expect("DisallowedProposalDuringBootstrap must be present");

        assert_eq!(found.0, 1, "must name the SECOND proposal, not the first");
        assert_eq!(found.1, "TreasuryWithdrawals");
        assert_eq!(
            found.2.deposit,
            Lovelace(1_000_000),
            "payload must carry the whole ProposalProcedure for the tag-12 encoder"
        );
    }

    /// At PV=9 (Conway bootstrap) the conflicting-update check is **still
    /// enforced** — there is no bootstrap skip for this rule.
    #[test]
    fn test_validate_transaction_rejects_conflicting_committee_update_in_bootstrap() {
        use dugite_primitives::credentials::Credential;

        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway bootstrap.
        let utxo_set = UtxoSet::new();

        let cred = Credential::VerificationKey(Hash28::from_bytes([0x55; 28]));
        let mut adds: BTreeMap<Credential, u64> = BTreeMap::new();
        adds.insert(cred.clone(), 100);
        let proposal = update_committee_proposal_for_test(adds, vec![cred]);
        let tx = make_gov_tx(vec![proposal], BTreeMap::new());

        let context =
            ValidationContext::new().with_network(dugite_primitives::network::NetworkId::Mainnet);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        let errors = result.expect_err("expected ConflictingCommitteeUpdate even at PV=9");
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::ConflictingCommitteeUpdate { .. })),
            "ConflictingCommitteeUpdate MUST fire at PV=9 (no bootstrap skip); got: {errors:?}"
        );
    }

    // -------------------------------------------------------------------------
    // ExpirationEpochTooSmall integration tests for
    // `validate_transaction_with_context`
    //
    // Per Haskell `processProposal` (UpdateCommittee branch), every new
    // member's `validUntil` epoch must be strictly greater than the
    // current epoch (i.e. boundary `validUntil == currentEpoch` is
    // rejected).  **Always enforced** — no Conway-bootstrap skip.
    // -------------------------------------------------------------------------

    /// Post-bootstrap (PV=10): a new committee member with `validUntil <=
    /// currentEpoch` must surface `ExpirationEpochTooSmall` whose
    /// `invalid_members` payload carries the offending credential's typed
    /// hash and bad expiry.
    #[test]
    fn test_validate_transaction_rejects_expiration_too_small_post_bootstrap() {
        use dugite_primitives::credentials::Credential;

        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        let cred = Credential::VerificationKey(Hash28::from_bytes([0x66; 28]));
        let mut adds: BTreeMap<Credential, u64> = BTreeMap::new();
        adds.insert(cred.clone(), 100); // expiry == current_epoch (boundary)
        let proposal = update_committee_proposal_for_test(adds, vec![]);
        let tx = make_gov_tx(vec![proposal], BTreeMap::new());

        let context = ValidationContext::new()
            .with_network(dugite_primitives::network::NetworkId::Mainnet)
            .with_epoch(100);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        let errors = result.expect_err("expected ExpirationEpochTooSmall predicate to fire");
        let invalid = errors
            .iter()
            .find_map(|e| match e {
                ValidationError::ExpirationEpochTooSmall { invalid_members } => {
                    Some(invalid_members)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("ExpirationEpochTooSmall not in error set: {errors:?}"));
        assert_eq!(invalid.len(), 1, "exactly one offending member");
        assert_eq!(invalid[0].0, cred.to_typed_hash32().to_hex());
        assert_eq!(invalid[0].1, 100, "boundary expiry must be reported");
    }

    /// At PV=9 (Conway bootstrap) the expiration check is **still
    /// enforced** — no bootstrap skip for this rule.
    #[test]
    fn test_validate_transaction_rejects_expiration_too_small_in_bootstrap() {
        use dugite_primitives::credentials::Credential;

        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9; // Conway bootstrap.
        let utxo_set = UtxoSet::new();

        let cred = Credential::VerificationKey(Hash28::from_bytes([0x77; 28]));
        let mut adds: BTreeMap<Credential, u64> = BTreeMap::new();
        adds.insert(cred, 50); // expiry well below current_epoch
        let proposal = update_committee_proposal_for_test(adds, vec![]);
        let tx = make_gov_tx(vec![proposal], BTreeMap::new());

        let context = ValidationContext::new()
            .with_network(dugite_primitives::network::NetworkId::Mainnet)
            .with_epoch(100);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        let errors = result.expect_err("expected ExpirationEpochTooSmall even at PV=9");
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::ExpirationEpochTooSmall { .. })),
            "ExpirationEpochTooSmall MUST fire at PV=9 (no bootstrap skip); got: {errors:?}"
        );
    }

    // -------------------------------------------------------------------
    // MIR (Move Instantaneous Rewards) — integration tests via
    // `validate_transaction_with_context`.  Unit tests for each individual
    // predicate live in `validation/mir/tests.rs`; these tests verify the
    // wiring through the full validation pipeline (cert iteration, era
    // gating, error aggregation).
    // -------------------------------------------------------------------

    fn make_mir_tx(input: TransactionInput, source: MIRSource, target: MIRTarget) -> Transaction {
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body
            .certificates
            .push(Certificate::MoveInstantaneousRewards { source, target });
        tx
    }

    /// Pre-Alonzo (PV=4): MIR pot-to-pot transfer must be rejected with
    /// `MIRTransferNotCurrentlyAllowed` via the validation pipeline.
    #[test]
    fn test_validate_transaction_rejects_pre_alonzo_mir_transfer() {
        let (utxo_set, input) = make_simple_utxo_set();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 4;
        let tx = make_mir_tx(
            input,
            MIRSource::Reserves,
            MIRTarget::OtherAccountingPot(100),
        );

        let context = ValidationContext::new()
            .with_pots(Lovelace(1_000_000), Lovelace(1_000_000))
            .with_epoch_geometry(432_000, 432);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);
        let errors = result.expect_err("pre-Alonzo MIR transfer must be rejected");
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MIRTransferNotCurrentlyAllowed)),
            "expected MIRTransferNotCurrentlyAllowed; got: {errors:?}"
        );
    }

    /// Alonzo+ (PV=5): an MIR cert requesting more than the pot balance
    /// must be rejected with `InsufficientForInstantaneousRewards` via the
    /// validation pipeline.
    #[test]
    fn test_validate_transaction_rejects_insufficient_for_mir() {
        use dugite_primitives::credentials::Credential;
        let (utxo_set, input) = make_simple_utxo_set();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 5;
        let cred = Credential::VerificationKey(Hash28::from_bytes([0xAA; 28]));
        let tx = make_mir_tx(
            input,
            MIRSource::Reserves,
            MIRTarget::StakeCredentials(vec![(cred, 1_000_000_000)]),
        );

        let context = ValidationContext::new()
            .with_pots(Lovelace(1_000_000), Lovelace(100)) // reserves=100
            .with_epoch_geometry(432_000, 432);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);
        let errors = result.expect_err("MIR over pot balance must be rejected");
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::InsufficientForInstantaneousRewards { .. }
            )),
            "expected InsufficientForInstantaneousRewards; got: {errors:?}"
        );
    }

    /// Alonzo+ (PV=5): an MIR cert near the next-epoch boundary must be
    /// rejected with `MIRCertificateTooLateInEpoch`.
    #[test]
    fn test_validate_transaction_rejects_mir_cert_too_late() {
        let (utxo_set, input) = make_simple_utxo_set();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 5;
        params.active_slots_coeff = dugite_primitives::transaction::Rational {
            numerator: 1,
            denominator: 20,
        };
        let tx = make_mir_tx(
            input,
            MIRSource::Reserves,
            MIRTarget::StakeCredentials(vec![]),
        );

        // k=432, f=1/20 → stability_window = ceil(3*432*20/1) = 25_920.
        // first_slot_next_epoch (current_epoch=0) = 432_000.
        // deadline = 432_000 - 25_920 = 406_080.
        let context = ValidationContext::new()
            .with_pots(Lovelace(1_000_000), Lovelace(1_000_000))
            .with_epoch_geometry(432_000, 432)
            .with_epoch(0);
        let result = validate_transaction_with_context(
            &tx, &utxo_set, &params, 406_080, // == deadline → reject
            500, None, context,
        );
        let errors = result.expect_err("MIR cert at deadline must be rejected");
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MIRCertificateTooLateInEpoch { .. })),
            "expected MIRCertificateTooLateInEpoch; got: {errors:?}"
        );
    }

    /// Conway (PV>=9): MIR predicates short-circuit even for malformed
    /// certs.  The MIR cert itself will be rejected by Conway era gating
    /// (Conway certs are a closed set), but no MIR-specific error variant
    /// must appear.
    #[test]
    fn test_validate_transaction_skips_mir_check_in_conway() {
        use dugite_primitives::credentials::Credential;
        let (utxo_set, input) = make_simple_utxo_set();
        let params = ProtocolParameters::mainnet_defaults(); // PV=9
        let cred = Credential::VerificationKey(Hash28::from_bytes([0xBB; 28]));
        let tx = make_mir_tx(
            input,
            MIRSource::Reserves,
            MIRTarget::StakeCredentials(vec![(cred, 1_000_000_000)]),
        );

        let context = ValidationContext::new()
            .with_pots(Lovelace(1_000_000), Lovelace(0)) // reserves=0 → would trigger Insufficient pre-Conway
            .with_epoch_geometry(432_000, 432);
        let result = validate_transaction_with_context(
            &tx,
            &utxo_set,
            &params,
            999_999_999, // would trigger MIRCertificateTooLateInEpoch pre-Conway
            500,
            None,
            context,
        );
        // The transaction may or may not pass overall (other Conway checks
        // could fire), but no MIR-flavoured error must be present.
        if let Err(errors) = result {
            for e in &errors {
                assert!(
                    !matches!(
                        e,
                        ValidationError::MIRCertificateTooLateInEpoch { .. }
                            | ValidationError::InsufficientForInstantaneousRewards { .. }
                            | ValidationError::MIRTransferNotCurrentlyAllowed
                            | ValidationError::MIRNegativesNotCurrentlyAllowed
                            | ValidationError::MIRProducesNegativeUpdate { .. }
                            | ValidationError::InsufficientForTransferDELEG { .. }
                            | ValidationError::MIRNegativeTransfer { .. }
                    ),
                    "MIR predicates must be no-ops at PV>=9; got: {e:?}"
                );
            }
        }
    }

    // ---------------------------------------------------------------------
    // WithdrawalsNotInRewardsCERTS / ConwayWithdrawalsMissingAccounts /
    // ConwayIncompleteWithdrawals — integration tests.
    //
    // Reference: Haskell `Cardano.Ledger.Conway.Rules.Certs.conwayCertsTransition`
    // (PV ≤ 10) and `Cardano.Ledger.Conway.Rules.Ledger.testIncompleteAndMissingWithdrawals`
    // (PV ≥ 11 after the move-checks-to-LEDGER hard fork).
    // ---------------------------------------------------------------------

    #[test]
    fn test_validate_transaction_pv10_combined_withdrawals_error() {
        use dugite_primitives::network::NetworkId;
        // PV = 10 reports the same split LEDGER predicates as PV 11 (the pinned ledger has no
        // PV gate and no combined CERTS predicate).
        let (utxo_set, input) = make_simple_utxo_set();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 10;

        // Two withdrawals: one mismatched amount, one unregistered account.
        let kh_a = Hash28::from_bytes([0xAAu8; 28]);
        let kh_b = Hash28::from_bytes([0xBBu8; 28]);
        let addr_a = make_reward_account_vkey(kh_a); // 0xe0 (testnet)
        let addr_b = make_reward_account_vkey(kh_b);

        let mut tx = make_simple_tx(input, 9_000_000, 1_000_000);
        tx.body.withdrawals.insert(addr_a.clone(), Lovelace(50));
        tx.body.withdrawals.insert(addr_b.clone(), Lovelace(75));

        // Reward accounts: addr_a registered at 100 (mismatch), addr_b absent.
        let mut accounts: HashMap<Hash32, Lovelace> = HashMap::new();
        accounts.insert(
            crate::state::LedgerState::reward_account_to_hash(&addr_a),
            Lovelace(100),
        );

        let context = ValidationContext::default()
            .with_reward_accounts(accounts)
            .with_network(NetworkId::Testnet);

        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 300, None, context);
        let errs = result.expect_err("expected withdrawal failure");

        assert!(
            errs.iter()
                .any(|e| matches!(e, ValidationError::ConwayWithdrawalsMissingAccounts { missing } if missing.len() == 1)),
            "expected one missing account in {errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| matches!(e, ValidationError::ConwayIncompleteWithdrawals { incomplete } if incomplete.len() == 1)),
            "expected one incomplete withdrawal in {errs:?}"
        );
    }

    #[test]
    fn test_validate_transaction_pv11_split_withdrawals_errors() {
        use dugite_primitives::network::NetworkId;
        // PV = 11 → predicate splits into MissingAccounts + IncompleteWithdrawals.
        let (utxo_set, input) = make_simple_utxo_set();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 11;

        let kh_a = Hash28::from_bytes([0xAAu8; 28]);
        let kh_b = Hash28::from_bytes([0xBBu8; 28]);
        let addr_a = make_reward_account_vkey(kh_a);
        let addr_b = make_reward_account_vkey(kh_b);

        let mut tx = make_simple_tx(input, 9_000_000, 1_000_000);
        tx.body.withdrawals.insert(addr_a.clone(), Lovelace(50));
        tx.body.withdrawals.insert(addr_b.clone(), Lovelace(75));

        // addr_a registered at 100 (mismatch → incomplete);
        // addr_b unregistered (→ missing).
        let mut accounts: HashMap<Hash32, Lovelace> = HashMap::new();
        accounts.insert(
            crate::state::LedgerState::reward_account_to_hash(&addr_a),
            Lovelace(100),
        );

        let context = ValidationContext::default()
            .with_reward_accounts(accounts)
            .with_network(NetworkId::Testnet);

        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 300, None, context);
        let errs = result.expect_err("expected withdrawal failure");

        let has_missing = errs.iter().any(|e| {
            matches!(
                e,
                ValidationError::ConwayWithdrawalsMissingAccounts { missing }
                    if missing.len() == 1
            )
        });
        let has_incomplete = errs.iter().any(|e| {
            matches!(
                e,
                ValidationError::ConwayIncompleteWithdrawals { incomplete }
                    if incomplete.len() == 1
            )
        });
        assert!(
            has_missing,
            "expected ConwayWithdrawalsMissingAccounts in {errs:?}"
        );
        assert!(
            has_incomplete,
            "expected ConwayIncompleteWithdrawals in {errs:?}"
        );
    }

    #[test]
    fn test_validate_transaction_correct_withdrawals_pass() {
        use dugite_primitives::network::NetworkId;
        // Withdrawals on the right network, registered, and amount-matches:
        // none of the new predicates should fire.
        let (utxo_set, input) = make_simple_utxo_set();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 11;

        let kh = Hash28::from_bytes([0xCCu8; 28]);
        let addr = make_reward_account_vkey(kh); // 0xe0 testnet
        let mut tx = make_simple_tx(input, 9_000_000, 1_000_000);
        tx.body.withdrawals.insert(addr.clone(), Lovelace(42));

        let mut accounts: HashMap<Hash32, Lovelace> = HashMap::new();
        accounts.insert(
            crate::state::LedgerState::reward_account_to_hash(&addr),
            Lovelace(42),
        );

        let context = ValidationContext::default()
            .with_reward_accounts(accounts)
            .with_network(NetworkId::Testnet);

        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 300, None, context);
        // Other unrelated checks may or may not pass; assert only that none
        // of the new withdrawal predicates appear.
        if let Err(errors) = result {
            for e in &errors {
                assert!(
                    !matches!(
                        e,
                        ValidationError::ConwayWithdrawalsMissingAccounts { .. }
                            | ValidationError::ConwayIncompleteWithdrawals { .. }
                    ),
                    "well-formed withdrawal must not trigger CERTS/LEDGER predicates: {e:?}"
                );
            }
        }
    }

    // ===================================================================
    // #804 — GenesisKeyDelegation genesis-key witness requirement.
    //
    // Haskell `shelleyWitsVKeyNeeded`: a `GenesisDelegCert gk _ _` requires
    // a VKey witness by the named genesis key `gk`. `cert_required_witnesses`
    // previously returned `vec![]` for this cert (see the table doc comment
    // above `cert_required_witnesses`), silently accepting an unwitnessed
    // genesis-key delegation.
    // ===================================================================

    #[test]
    fn test_804_genesis_key_delegation_missing_witness_rejected() {
        let (utxo_set, _input, mut tx, params) = make_cert_test_tx(0, 0);

        // No witness supplied for this genesis key — the cert requires
        // `blake2b_224([0xD1;32])` truncated into a Hash32 genesis_hash.
        let (_unrelated_witness, gkey_hash) = make_cert_vkey_witness([0xD1; 32]);
        let mut genesis_hash_bytes = [0u8; 32];
        genesis_hash_bytes[..28].copy_from_slice(gkey_hash.as_bytes());

        tx.body
            .certificates
            .push(Certificate::GenesisKeyDelegation {
                genesis_hash: Hash32::from_bytes(genesis_hash_bytes),
                genesis_delegate_hash: Hash32::from_bytes([0x22; 32]),
                vrf_keyhash: Hash32::from_bytes([0x33; 32]),
            });
        // Deliberately do NOT push a witness for gkey_hash.

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::MissingCertificateWitness(_))),
            "Expected MissingCertificateWitness for unwitnessed GenesisKeyDelegation, got: {errors:?}"
        );
    }

    #[test]
    fn test_804_genesis_key_delegation_with_matching_witness_accepted() {
        let (utxo_set, _input, mut tx, params) = make_cert_test_tx(0, 0);

        let (witness, gkey_hash) = make_cert_vkey_witness([0xD2; 32]);
        let mut genesis_hash_bytes = [0u8; 32];
        genesis_hash_bytes[..28].copy_from_slice(gkey_hash.as_bytes());

        tx.body
            .certificates
            .push(Certificate::GenesisKeyDelegation {
                genesis_hash: Hash32::from_bytes(genesis_hash_bytes),
                genesis_delegate_hash: Hash32::from_bytes([0x22; 32]),
                vrf_keyhash: Hash32::from_bytes([0x33; 32]),
            });
        tx.witness_set.vkey_witnesses.push(witness);

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        match result {
            Ok(()) => {}
            Err(errors) => {
                assert!(
                    !errors
                        .iter()
                        .any(|e| matches!(e, ValidationError::MissingCertificateWitness(_))),
                    "Should not have MissingCertificateWitness when the genesis key witnessed, got: {errors:?}"
                );
            }
        }
    }

    // ===================================================================
    // dugite #470 — PV11 reference-input disjointness relaxation tests.
    //
    // Phase-1 disjointness was relaxed by Haskell cardano-ledger PR #5011
    // (commit 44de8edcc1005ec0fe3442898b59ee57060ff72c).  V1/V2/native txs
    // with `inputs ∩ reference_inputs ≠ ∅` are accepted at PV >= 11; the
    // equivalent check moves to PlutusV3 TxInfo translation
    // (`ConwayContextError::ReferenceInputsNotDisjointFromInputs`, tag 15).
    //
    // The 7-row test matrix from issue #470 is split across phase1.rs
    // (PV gating: tests 14, 14a, 14b, 14c) and these tests here (V1/V2
    // script and V3 script with overlap).
    // ===================================================================

    /// Helper: build a transaction whose only input is at a Script address.
    /// The script-credential hash is `script_hash`.  The input is at txin
    /// `(tx_id, 0)` with 10 ADA. Returns (utxo_set, input).
    fn build_script_input(
        tx_id: [u8; 32],
        script_hash: Hash28,
    ) -> (UtxoSet, TransactionInput, TransactionInput) {
        use dugite_primitives::address::EnterpriseAddress;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::network::NetworkId;

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes(tx_id),
            index: 0,
        };
        let address = Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Mainnet,
            payment: Credential::Script(script_hash),
        });
        let output = TransactionOutput {
            address,
            value: Value::lovelace(10_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        utxo_set.insert(input.clone(), output);
        // Pure-ADA collateral input at a Byron address (no witness needed).
        let collateral = TransactionInput {
            transaction_id: Hash32::from_bytes([0x99u8; 32]),
            index: 0,
        };
        utxo_set.insert(
            collateral.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        (utxo_set, input, collateral)
    }

    /// Build a tx that spends `input` (script-locked) with a single Spend
    /// redeemer at index 0.  The witness set contains exactly one Plutus
    /// script of language version `lang` (1=V1, 2=V2, 3=V3) whose hash
    /// matches the input's address script credential.
    fn build_plutus_script_tx(
        input: TransactionInput,
        script_bytes: Vec<u8>,
        lang: u8,
    ) -> Transaction {
        let mut tx = make_simple_tx(input, 9_000_000, 1_000_000);
        // Plug in a redeemer for Spend at index 0 with non-zero ex-units to
        // ensure phase-2 collateral checks see it.  ex-units are placeholder.
        tx.witness_set.redeemers = vec![Redeemer {
            tag: RedeemerTag::Spend,
            index: 0,
            data: dugite_primitives::transaction::PlutusData::Integer(num_bigint::BigInt::from(
                0i64,
            )),
            ex_units: ExUnits {
                mem: 1_000_000,
                steps: 1_000_000,
            },
        }];
        match lang {
            1 => tx.witness_set.plutus_v1_scripts = vec![script_bytes],
            2 => tx.witness_set.plutus_v2_scripts = vec![script_bytes],
            3 => tx.witness_set.plutus_v3_scripts = vec![script_bytes],
            _ => unreachable!("invalid lang"),
        }
        tx
    }

    /// PV11 + V1 script + overlap → ACCEPT (rule relaxed for V1/V2/native).
    /// We assert that the new `ReferenceInputsNotDisjointFromInputs` is NOT
    /// raised; other phase-1/phase-2 failures may still appear (we ignore
    /// them — this test only guards the relaxation).
    #[test]
    fn test_pv11_v1_overlap_no_disjointness_error() {
        let script_bytes = vec![0x49u8, 0x48, 0x01, 0x00, 0x00, 0x21, 0x20, 0x01];
        let script_hash = dugite_primitives::hash::blake2b_224_tagged(1, &script_bytes);
        let (utxo_set, input, collateral) = build_script_input([0x33; 32], script_hash);
        let mut tx = build_plutus_script_tx(input.clone(), script_bytes, 1);
        tx.body.reference_inputs.push(input);
        tx.body.collateral = vec![collateral];

        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 11;

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        if let Err(errors) = result {
            for e in &errors {
                assert!(
                    !matches!(
                        e,
                        ValidationError::ReferenceInputsNotDisjointFromInputs(_)
                            | ValidationError::ReferenceInputOverlapsInput(_)
                    ),
                    "PV11 V1 overlap must not raise disjointness errors: {e:?}",
                );
            }
        }
    }

    /// PV11 + V2 script + overlap → ACCEPT.  Same shape as the V1 test.
    #[test]
    fn test_pv11_v2_overlap_no_disjointness_error() {
        let script_bytes = vec![0x49u8, 0x48, 0x01, 0x00, 0x00, 0x21, 0x20, 0x01];
        let script_hash = dugite_primitives::hash::blake2b_224_tagged(2, &script_bytes);
        let (utxo_set, input, collateral) = build_script_input([0x44; 32], script_hash);
        let mut tx = build_plutus_script_tx(input.clone(), script_bytes, 2);
        tx.body.reference_inputs.push(input);
        tx.body.collateral = vec![collateral];

        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 11;

        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        if let Err(errors) = result {
            for e in &errors {
                assert!(
                    !matches!(
                        e,
                        ValidationError::ReferenceInputsNotDisjointFromInputs(_)
                            | ValidationError::ReferenceInputOverlapsInput(_)
                    ),
                    "PV11 V2 overlap must not raise disjointness errors: {e:?}",
                );
            }
        }
    }

    /// PV11 + V3 script + overlap → REJECT with
    /// `ReferenceInputsNotDisjointFromInputs` (Haskell phase-2
    /// `ConwayContextError` tag 15, surfaced as `BadTranslation`).
    #[test]
    fn test_pv11_v3_overlap_rejected_with_disjointness_error() {
        let script_bytes = vec![0x49u8, 0x48, 0x01, 0x00, 0x00, 0x21, 0x20, 0x01];
        let script_hash = dugite_primitives::hash::blake2b_224_tagged(3, &script_bytes);
        let (utxo_set, input, collateral) = build_script_input([0x55; 32], script_hash);
        let mut tx = build_plutus_script_tx(input.clone(), script_bytes, 3);
        tx.body.reference_inputs.push(input.clone());
        tx.body.collateral = vec![collateral];

        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 11;

        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .expect_err("V3 overlap at PV11 must be rejected");
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::ReferenceInputsNotDisjointFromInputs(_))),
            "expected ReferenceInputsNotDisjointFromInputs at PV11+V3, got {errors:?}"
        );
        // And the legacy phase-1 variant must NOT fire.
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::ReferenceInputOverlapsInput(_))),
            "phase-1 ReferenceInputOverlapsInput must not fire at PV11, got {errors:?}"
        );
    }

    /// PV11+ (Dijkstra, PV12) + V4 script + overlap → REJECT with
    /// `ReferenceInputsNotDisjointFromInputs`, same as V3 above.
    ///
    /// Issue #1000: `IntersectMBO/cardano-ledger` @
    /// `4849c13d6f70e5ab46add9af6e0ec5c537b61f69`,
    /// `eras/dijkstra/impl/src/Cardano/Ledger/Dijkstra/TxInfo.hs` —
    /// `instance EraPlutusTxInfo 'PlutusV4 DijkstraEra`'s `toPlutusTxInfo`
    /// (`mkAnyLevelTxInfo`) calls `Conway.checkReferenceInputsNotDisjointFromInputs
    /// txBody` UNCONDITIONALLY, identically to the V3 Dijkstra instance a few
    /// lines above it in the same file. dugite's gate at
    /// `validation/mod.rs` originally only matched `v == 3`
    /// (`any_v3_executed`), so this exact scenario with a V4 script instead of
    /// V3 was silently ACCEPTED — an accept-where-Haskell-rejects divergence.
    ///
    /// V4 has no witness-set slot (see `dugite_uplc::redeemer_resolve::
    /// find_script_bytes`'s doc comment), so unlike the V1/V2/V3 tests above,
    /// the script is provided via `script_ref` — the only real on-chain V4
    /// surface.
    #[test]
    fn test_pv11_v4_overlap_rejected_with_disjointness_error() {
        use dugite_primitives::address::EnterpriseAddress;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::network::NetworkId;
        use dugite_primitives::transaction::ScriptRef;

        let script_bytes = vec![0x49u8, 0x48, 0x01, 0x00, 0x00, 0x21, 0x20, 0x01];
        let script_ref = ScriptRef::PlutusV4(script_bytes.clone());
        // Hash prefix 0x04 (matches `compute_script_ref_hash`'s PlutusV4 arm) —
        // computed directly here, same style as the V1/V2/V3 tests above
        // (`blake2b_224_tagged(3, &script_bytes)`), to avoid a `super::`
        // module-path dependency on `validation::scripts`.
        let script_hash = dugite_primitives::hash::blake2b_224_tagged(4, &script_bytes);

        let mut utxo_set = UtxoSet::new();
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x66; 32]),
            index: 0,
        };
        let address = Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Mainnet,
            payment: Credential::Script(script_hash),
        });
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address,
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: Some(script_ref),
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let collateral = TransactionInput {
            transaction_id: Hash32::from_bytes([0x9a; 32]),
            index: 0,
        };
        utxo_set.insert(
            collateral.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // No witness-set script for V4 — resolved entirely via `script_ref`.
        let mut tx = make_simple_tx(input.clone(), 9_000_000, 1_000_000);
        tx.witness_set.redeemers = vec![Redeemer {
            tag: RedeemerTag::Spend,
            index: 0,
            data: dugite_primitives::transaction::PlutusData::Integer(num_bigint::BigInt::from(
                0i64,
            )),
            ex_units: ExUnits {
                mem: 1_000_000,
                steps: 1_000_000,
            },
        }];
        tx.body.reference_inputs.push(input);
        tx.body.collateral = vec![collateral];

        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 12; // Dijkstra — the only PV a V4 script is valid at.

        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .expect_err("V4 overlap at PV12 must be rejected");
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::ReferenceInputsNotDisjointFromInputs(_))),
            "expected ReferenceInputsNotDisjointFromInputs at PV12+V4, got {errors:?}"
        );
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::ReferenceInputOverlapsInput(_))),
            "phase-1 ReferenceInputOverlapsInput must not fire at PV12, got {errors:?}"
        );
    }

    // ── IsValidTagMismatch (#522) ─────────────────────────────────────────────

    /// A transaction with `is_valid=false` and NO Plutus scripts (no redeemers)
    /// must not be rejected with `IsValidTagMismatch`.  The Phase-2 evaluator
    /// is only invoked when `has_plutus_scripts(tx)` is true; when the tx body
    /// has no Plutus involvement, `is_valid=false` is a valid (if unusual) flag.
    ///
    /// Regression guard: this was the accidental blocking of legitimate
    /// is_valid=false legacy txs before the #522 fix scoped the check to
    /// redeemer-bearing txs only.
    #[test]
    fn is_valid_false_no_scripts_not_rejected_as_tag_mismatch() {
        let (utxo_set, input) = make_simple_utxo_set();
        let mut tx = make_simple_tx(input, 9_000_000, 1_000_000);
        // Declare is_valid=false with no Plutus scripts or redeemers — the
        // IsValidTagMismatch check must not fire because there is nothing to
        // evaluate. Phase-1 still runs and the tx passes all structural rules.
        tx.is_valid = false;

        let params = ProtocolParameters::mainnet_defaults();
        // Must succeed: no Plutus, so no Phase-2, so no tag-mismatch check.
        // The tx will fail other checks (no collateral for is_valid=false without
        // scripts) only if the implementation mistakenly runs collateral checks on
        // non-Plutus txs. Verify the result does NOT contain IsValidTagMismatch.
        let result = validate_transaction(&tx, &utxo_set, &params, 100, 300, None);
        if let Err(ref errors) = result {
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::IsValidTagMismatch { .. })),
                "is_valid=false with no scripts must not produce IsValidTagMismatch, got {errors:?}"
            );
        }
        // Either Ok or some other error is acceptable — IsValidTagMismatch
        // must never appear for a non-Plutus tx.
    }

    // -------------------------------------------------------------------------
    // GovActionsDoNotExist integration tests
    //
    // Per Haskell `conwayGovTransition` step 5 (Gov.hs line 605):
    //   `failOnNonEmpty unknownGovActionIds (injectFailure . GovActionsDoNotExist)`
    //
    // A vote that references a `GovActionId` not in:
    //   - the same tx's `proposal_procedures` (local proposal), OR
    //   - the `active_proposals` context map (on-chain proposals)
    // must be rejected with `GovActionsDoNotExist`.
    //
    // The root-cause bug (2026-05-27): after a rollback the mempool re-validation
    // path used `validate_transaction` (no governance context), so vote txs
    // whose referenced proposals were rolled back could re-enter the mempool.
    // The next forged block containing such a vote was rejected by cardano-node
    // with `ConwayGovFailure (GovActionsDoNotExist …)`.  These tests pin the
    // predicate behaviour to guard against regressions.
    // -------------------------------------------------------------------------

    /// A registered DRep votes on a GovActionId that exists in neither the
    /// local proposals nor `active_proposals`.  With `active_proposals` provided
    /// (non-None), the check must fire and return `GovActionsDoNotExist`
    /// containing the missing id.
    #[test]
    fn test_gov_actions_do_not_exist_fires_for_unknown_action_id() {
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        // Vote references an action that is not on-chain and not in this tx.
        let missing_id = GovActionId {
            transaction_id: Hash32::from_bytes([0xCC; 32]),
            action_index: 0,
        };
        let drep_voter = drep_voter_for_test();
        let drep_hash = match &drep_voter {
            Voter::DRep(cred) => cred.to_hash().to_hash32_padded(),
            _ => unreachable!(),
        };
        let mut registered_dreps: std::collections::HashSet<Hash32> =
            std::collections::HashSet::new();
        registered_dreps.insert(drep_hash);

        let mut votes = BTreeMap::new();
        votes.insert(missing_id.clone(), yes_vote());
        let mut voting_procedures = BTreeMap::new();
        voting_procedures.insert(drep_voter, votes);

        // No proposals in tx; active_proposals is an empty (non-None) map.
        let tx = make_gov_tx(vec![], voting_procedures);
        let context = ValidationContext::new()
            .with_active_proposals(HashMap::new())
            .with_dreps(registered_dreps);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        let errors = result.expect_err("expected GovActionsDoNotExist predicate to fire");
        let missing = errors
            .iter()
            .find_map(|e| match e {
                ValidationError::GovActionsDoNotExist { action_ids } => Some(action_ids),
                _ => None,
            })
            .unwrap_or_else(|| panic!("GovActionsDoNotExist not in error set: {errors:?}"));
        assert!(
            missing.contains(&missing_id),
            "GovActionsDoNotExist payload must contain the missing action id, got: {missing:?}"
        );
    }

    /// A registered DRep votes on a GovActionId that exists in `active_proposals`
    /// (on-chain).  The vote must NOT produce `GovActionsDoNotExist`.
    #[test]
    fn test_gov_actions_do_not_exist_does_not_fire_for_active_proposal() {
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        let active_id = GovActionId {
            transaction_id: Hash32::from_bytes([0x99; 32]),
            action_index: 0,
        };
        let active_proposal = ActiveProposal {
            gov_action: GovAction::InfoAction,
            return_addr: vec![0xe0; 29],
            deposit: Lovelace(1_000_000_000),
            expires_after_epoch: EpochNo(500),
            proposed_in_epoch: EpochNo(490),
        };
        let mut active_proposals: HashMap<GovActionId, ActiveProposal> = HashMap::new();
        active_proposals.insert(active_id.clone(), active_proposal);

        let drep_voter = drep_voter_for_test();
        let drep_hash = match &drep_voter {
            Voter::DRep(cred) => cred.to_hash().to_hash32_padded(),
            _ => unreachable!(),
        };
        let mut registered_dreps: std::collections::HashSet<Hash32> =
            std::collections::HashSet::new();
        registered_dreps.insert(drep_hash);

        let mut votes = BTreeMap::new();
        votes.insert(active_id.clone(), yes_vote());
        let mut voting_procedures = BTreeMap::new();
        voting_procedures.insert(drep_voter, votes);

        let tx = make_gov_tx(vec![], voting_procedures);
        let context = ValidationContext::new()
            .with_active_proposals(active_proposals)
            .with_dreps(registered_dreps);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        // May fail with other errors (NoInputs, etc.) but must not contain
        // GovActionsDoNotExist.
        if let Err(errors) = result {
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::GovActionsDoNotExist { .. })),
                "GovActionsDoNotExist must not fire when action is in active_proposals; \
                 got: {errors:?}"
            );
        }
    }

    /// A DRep votes on a GovActionId submitted in the SAME transaction
    /// (same-tx proposal).  Even when `active_proposals` is empty (non-None),
    /// the vote must NOT produce `GovActionsDoNotExist` — Haskell's
    /// `processProposal` runs before the voter-partition loop, so by the time
    /// the vote is checked the proposal is already in `proposals`.
    #[test]
    fn test_gov_actions_do_not_exist_does_not_fire_for_same_tx_proposal() {
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        // make_gov_tx sets tx.hash = [0xAB; 32].  Local action id = (0xAB..., 0).
        let local_id = GovActionId {
            transaction_id: Hash32::from_bytes([0xAB; 32]),
            action_index: 0,
        };
        let drep_voter = drep_voter_for_test();
        let drep_hash = match &drep_voter {
            Voter::DRep(cred) => cred.to_hash().to_hash32_padded(),
            _ => unreachable!(),
        };
        let mut registered_dreps: std::collections::HashSet<Hash32> =
            std::collections::HashSet::new();
        registered_dreps.insert(drep_hash);

        let mut votes = BTreeMap::new();
        votes.insert(local_id.clone(), yes_vote());
        let mut voting_procedures = BTreeMap::new();
        voting_procedures.insert(drep_voter, votes);

        // Tx includes the proposal — local_id belongs to this tx.
        let tx = make_gov_tx(vec![info_proposal()], voting_procedures);
        debug_assert_eq!(
            tx.hash, local_id.transaction_id,
            "make_gov_tx tx.hash must equal local_id.transaction_id"
        );

        // active_proposals is non-None but empty — the check wiring runs.
        let context = ValidationContext::new()
            .with_active_proposals(HashMap::new())
            .with_dreps(registered_dreps);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        if let Err(errors) = result {
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::GovActionsDoNotExist { .. })),
                "GovActionsDoNotExist must not fire for a same-tx local proposal; \
                 got: {errors:?}"
            );
        }
    }

    /// When `active_proposals` is None (not provided), the
    /// `GovActionsDoNotExist` check is silently skipped (lenient default).
    /// This ensures callers without ledger context do not see false positives
    /// for votes on proposals that exist on-chain but were not plumbed in.
    #[test]
    fn test_gov_actions_do_not_exist_skipped_when_active_proposals_none() {
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        let missing_id = GovActionId {
            transaction_id: Hash32::from_bytes([0xBB; 32]),
            action_index: 0,
        };
        let drep_voter = drep_voter_for_test();
        let drep_hash = match &drep_voter {
            Voter::DRep(cred) => cred.to_hash().to_hash32_padded(),
            _ => unreachable!(),
        };
        let mut registered_dreps: std::collections::HashSet<Hash32> =
            std::collections::HashSet::new();
        registered_dreps.insert(drep_hash);

        let mut votes = BTreeMap::new();
        votes.insert(missing_id.clone(), yes_vote());
        let mut voting_procedures = BTreeMap::new();
        voting_procedures.insert(drep_voter, votes);

        let tx = make_gov_tx(vec![], voting_procedures);

        // No `with_active_proposals` call — context.active_proposals = None.
        let context = ValidationContext::new().with_dreps(registered_dreps);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        if let Err(errors) = result {
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::GovActionsDoNotExist { .. })),
                "GovActionsDoNotExist must be skipped when active_proposals is None; \
                 got: {errors:?}"
            );
        }
    }

    /// Regression test: after a rollback, a vote tx whose referenced proposal
    /// is no longer on-chain must be rejected by the governance predicate.
    /// This simulates the exact mempool re-validation scenario fixed in
    /// `handle_rollback_inner` (sync.rs): validate_transaction_with_context
    /// is called with an `active_proposals` map that OMITS the rolled-back
    /// proposal — the vote must be rejected with `GovActionsDoNotExist`.
    #[test]
    fn test_gov_actions_do_not_exist_rejects_vote_after_rollback() {
        // Post-rollback state: active_proposals contains only the unrelated
        // proposal; the proposal that was in the rolled-back block is gone.
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();

        // The rolled-back proposal — no longer in active_proposals after rollback.
        let rolled_back_id = GovActionId {
            transaction_id: Hash32::from_bytes([0x01; 32]),
            action_index: 0,
        };
        // An unrelated on-chain proposal that survived the rollback.
        let surviving_id = GovActionId {
            transaction_id: Hash32::from_bytes([0x02; 32]),
            action_index: 0,
        };
        let surviving_proposal = ActiveProposal {
            gov_action: GovAction::InfoAction,
            return_addr: vec![0xe0; 29],
            deposit: Lovelace(1_000_000_000),
            expires_after_epoch: EpochNo(100),
            proposed_in_epoch: EpochNo(95),
        };
        // Post-rollback active_proposals: only the surviving proposal is present.
        let mut post_rollback_proposals: HashMap<GovActionId, ActiveProposal> = HashMap::new();
        post_rollback_proposals.insert(surviving_id.clone(), surviving_proposal);

        let drep_voter = drep_voter_for_test();
        let drep_hash = match &drep_voter {
            Voter::DRep(cred) => cred.to_hash().to_hash32_padded(),
            _ => unreachable!(),
        };
        let mut registered_dreps: std::collections::HashSet<Hash32> =
            std::collections::HashSet::new();
        registered_dreps.insert(drep_hash);

        // Vote tx references the rolled-back proposal — should be rejected.
        let mut votes = BTreeMap::new();
        votes.insert(rolled_back_id.clone(), yes_vote());
        let mut voting_procedures = BTreeMap::new();
        voting_procedures.insert(drep_voter, votes);

        let tx = make_gov_tx(vec![], voting_procedures);

        // Simulate what handle_rollback_inner does after fix:
        // validate_transaction_with_context with post-rollback active_proposals.
        let context = ValidationContext::new()
            .with_active_proposals(post_rollback_proposals)
            .with_dreps(registered_dreps);
        let result =
            validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context);

        let errors = result.expect_err(
            "expected GovActionsDoNotExist: vote on rolled-back proposal must be rejected",
        );
        let missing = errors
            .iter()
            .find_map(|e| match e {
                ValidationError::GovActionsDoNotExist { action_ids } => Some(action_ids),
                _ => None,
            })
            .unwrap_or_else(|| panic!("GovActionsDoNotExist not in error set: {errors:?}"));
        assert!(
            missing.contains(&rolled_back_id),
            "GovActionsDoNotExist payload must contain the rolled-back id, got: {missing:?}"
        );
    }

    /// Phase-2 admission matrix (#733/#734) — must mirror the Haskell UTXOS
    /// semantics exactly:
    ///
    /// | is_valid | phase-2 outcome             | Haskell                            | result                  |
    /// |----------|-----------------------------|------------------------------------|-------------------------|
    /// | true     | Ok                          | scripts pass                       | admit                   |
    /// | true     | script-eval failure         | TagMismatch FailedUnexpectedly     | ScriptFailed            |
    /// | true     | collection/context error    | UtxosFailure CollectErrors         | Phase2CollectError      |
    /// | false    | Ok                          | TagMismatch PassedUnexpectedly     | IsValidTagMismatch      |
    /// | false    | script-eval failure         | legit collateral path              | admit                   |
    /// | false    | collection/context error    | UtxosFailure CollectErrors         | Phase2CollectError      |
    ///
    /// The (false, collect-error) row is THE #734 fix: a collection error
    /// (e.g. TimeTranslationPastHorizon, strict UTxO decode) must never be
    /// mistaken for "scripts genuinely fail" and admit the tx.
    #[test]
    fn phase2_admission_matrix_matches_haskell() {
        use crate::plutus::PlutusError;
        use crate::validation::phase2_admission_error;

        // (true, Ok) → admit
        assert!(phase2_admission_error(true, &Ok(())).is_none());

        // (true, script-eval failure) → ScriptFailed
        let r = Err(PlutusError::EvalFailed("error term".into()));
        assert!(matches!(
            phase2_admission_error(true, &r),
            Some(ValidationError::ScriptFailed(_))
        ));

        // (true, collect error) → Phase2CollectError
        let r = Err(PlutusError::CollectError("past horizon".into()));
        assert!(matches!(
            phase2_admission_error(true, &r),
            Some(ValidationError::Phase2CollectError(_))
        ));

        // (false, Ok) → IsValidTagMismatch (the #522 protection)
        assert!(matches!(
            phase2_admission_error(false, &Ok(())),
            Some(ValidationError::IsValidTagMismatch {
                declared: false,
                evaluated: true
            })
        ));

        // (false, script-eval failure) → admit (collateral consumed at apply)
        let r = Err(PlutusError::EvalFailed("error term".into()));
        assert!(phase2_admission_error(false, &r).is_none());

        // (false, collect error) → Phase2CollectError — THE #734 fix.
        let r = Err(PlutusError::CollectError(
            "time translation past horizon: slot=728 horizon=400".into(),
        ));
        assert!(matches!(
            phase2_admission_error(false, &r),
            Some(ValidationError::Phase2CollectError(_))
        ));

        // Missing-CBOR infrastructure errors are collect-class for BOTH
        // polarities — they must never legitimise is_valid=false.
        let r = Err(PlutusError::MissingTxCbor);
        assert!(matches!(
            phase2_admission_error(false, &r),
            Some(ValidationError::Phase2CollectError(_))
        ));
        let r = Err(PlutusError::MissingOutputCbor("0#0".into()));
        assert!(matches!(
            phase2_admission_error(true, &r),
            Some(ValidationError::Phase2CollectError(_))
        ));

        // (either polarity, CEK panic) → Phase2EvalPanic — rejected at
        // admission (reject-by-default) but a DISTINCT class from
        // CollectError so the APPLY path stays warn-and-trust for panics
        // (#733 correction 3: a Haskell-validated chain can contain
        // scripts that panic dugite's CEK).
        let r = Err(PlutusError::EvalPanic("index out of bounds".into()));
        assert!(matches!(
            phase2_admission_error(true, &r),
            Some(ValidationError::Phase2EvalPanic(_))
        ));
        assert!(matches!(
            phase2_admission_error(false, &r),
            Some(ValidationError::Phase2EvalPanic(_))
        ));
        // And the classification helpers the apply-side fatality keys on:
        let panic_err = PlutusError::EvalPanic("boom".into());
        assert!(!panic_err.is_collect_error(), "panic is NOT collect-class");
        assert!(panic_err.is_eval_panic());
        assert!(PlutusError::CollectError("x".into()).is_collect_error());
        assert!(!PlutusError::CollectError("x".into()).is_eval_panic());
    }

    /// #826 / #860.3: an EXECUTED Plutus language with no cost model is a
    /// `NoCostModel` collection error; a language with a cost model, or one that
    /// is not executed, is not. Per-executed-language scope, deduped and sorted.
    #[test]
    fn missing_cost_model_languages_no_cost_model_826() {
        use crate::validation::missing_cost_model_languages;
        use dugite_primitives::transaction::CostModels;

        let full = CostModels {
            plutus_v1: Some(vec![1]),
            plutus_v2: Some(vec![2]),
            plutus_v3: Some(vec![3]),
            plutus_v4: Some(vec![4]),
            ..Default::default()
        };
        assert!(missing_cost_model_languages([1u8, 2, 3], &full).is_empty());

        let no_v2 = CostModels {
            plutus_v1: Some(vec![1]),
            plutus_v3: Some(vec![3]),
            ..Default::default()
        };
        // V2 executed but absent -> missing.
        assert_eq!(missing_cost_model_languages([2u8], &no_v2), vec![2]);
        // V2 absent but NOT executed -> not missing (per-executed scope).
        assert!(missing_cost_model_languages([1u8, 3], &no_v2).is_empty());

        // Multiple missing dedup + sort; native/unknown tags never count.
        let none = CostModels::default();
        assert_eq!(
            missing_cost_model_languages([3u8, 1, 3, 2], &none),
            vec![1, 2, 3]
        );
        assert!(missing_cost_model_languages([0u8], &none).is_empty());
    }

    /// Haskell reports at most ONE `NoCostModel`: the walk over the purposes in
    /// `getConwayScriptsNeeded` order (spend, reward, cert, mint, vote, propose)
    /// stops at the first failing purpose (`Alonzo/Plutus/Evaluate.hs` L141-183).
    #[test]
    fn no_cost_model_entries_follow_ledger_purpose_order() {
        use crate::validation::no_cost_model_entries;
        use dugite_primitives::transaction::CostModels;
        let mk = |purposes: &[(RedeemerTag, u32)]| {
            let mut tx = make_simple_tx(
                TransactionInput {
                    transaction_id: Hash32::ZERO,
                    index: 0,
                },
                1,
                1,
            );
            for (tag, index) in purposes {
                tx.witness_set.redeemers.push(Redeemer {
                    tag: tag.clone(),
                    index: *index,
                    data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
                    ex_units: ExUnits { mem: 1, steps: 1 },
                });
            }
            tx
        };
        // dugite tags: Spend 0, Mint 1, Cert 2, Reward 3.
        let none = CostModels::default();
        let v3_only = CostModels {
            plutus_v3: Some(vec![3]),
            ..Default::default()
        };

        // Two scripts of the SAME missing language: exactly one entry.
        let tx = mk(&[(RedeemerTag::Spend, 0), (RedeemerTag::Mint, 0)]);
        let same: std::collections::HashMap<(u8, u32), u8> = [((0, 0), 3u8), ((1, 0), 3)].into();
        assert_eq!(no_cost_model_entries(&tx, &same, &none, 10), vec![3]);

        // The FIRST failing purpose in ledger order is reported, not the others:
        // reward(V3) precedes mint(V2) even though the mint has the lower tag.
        let tx = mk(&[(RedeemerTag::Mint, 0), (RedeemerTag::Reward, 0)]);
        let order: std::collections::HashMap<(u8, u32), u8> = [((1, 0), 2u8), ((3, 0), 3)].into();
        assert_eq!(no_cost_model_entries(&tx, &order, &none, 10), vec![3]);
        // A purpose that has its model is skipped; the next failing one is reported.
        assert_eq!(no_cost_model_entries(&tx, &order, &v3_only, 10), vec![2]);

        // An EARLIER purpose without a redeemer (Haskell `NoRedeemer`, cert before
        // mint) turns the accumulator `Left` before `apply` reaches the mint:
        // no `NoCostModel` at all (the tx's `NoRedeemer` is not modelled here).
        let tx = mk(&[(RedeemerTag::Spend, 0), (RedeemerTag::Mint, 0)]);
        let earlier: std::collections::HashMap<(u8, u32), u8> =
            [((0, 0), 3u8), ((2, 0), 1), ((1, 0), 2)].into();
        // spend(V3) has its model; cert has no redeemer -> stop, nothing for mint.
        assert!(no_cost_model_entries(&tx, &earlier, &v3_only, 10).is_empty());
        // A missing model on a purpose BEFORE the redeemer-less one is still reported.
        assert_eq!(no_cost_model_entries(&tx, &earlier, &none, 10), vec![3]);
    }

    /// A real transaction through `validate_transaction`, with Plutus witness
    /// scripts of the given (language, bytes) and redeemers at the given
    /// (tag, index), against `cost_models` at protocol version `pv`.
    fn no_cost_model_probe(
        pv: u64,
        cost_models: CostModels,
        certs: Vec<Certificate>,
        v1: Vec<Vec<u8>>,
        v2: Vec<Vec<u8>>,
        mint_policies: Vec<Hash28>,
        redeemers: &[(RedeemerTag, u32)],
    ) -> Vec<ValidationError> {
        // Shelley key-address input and output, NOT Byron: a Byron output makes the
        // Babbage V1 TxInfo translation fail (`ByronTxOutInContext`,
        // Babbage/TxInfo.hs L112-128), which in Haskell comes BEFORE a later
        // purpose's `NoCostModel` and would turn the expected result into
        // `CollectErrors [BadTranslation ..]`.
        let key_address = Address::Enterprise(dugite_primitives::address::EnterpriseAddress {
            network: dugite_primitives::network::NetworkId::Mainnet,
            payment: dugite_primitives::credentials::Credential::VerificationKey(
                Hash28::from_bytes([0x11; 28]),
            ),
        });
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([1u8; 32]),
            index: 0,
        };
        let mut utxo_set = UtxoSet::new();
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: key_address.clone(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.era = dugite_primitives::era::Era::Babbage;
        tx.body.outputs[0].address = key_address;
        tx.body.certificates = certs;
        for p in mint_policies {
            tx.body
                .mint
                .insert(p, BTreeMap::from([(AssetName(b"t".to_vec()), 1i64)]));
        }
        tx.witness_set.plutus_v1_scripts = v1;
        tx.witness_set.plutus_v2_scripts = v2;
        for (tag, index) in redeemers {
            tx.witness_set.redeemers.push(Redeemer {
                tag: tag.clone(),
                index: *index,
                data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
                ex_units: ExUnits { mem: 1, steps: 1 },
            });
        }
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = pv;
        params.cost_models = cost_models;
        let errors = validate_transaction(&tx, &utxo_set, &params, 100, 300, None)
            .expect_err("a Plutus tx with these defects is rejected");
        // Every purpose has a redeemer and every redeemer a purpose, so Haskell
        // would not report `NoRedeemer` before reaching the cost-model lookup.
        assert!(
            !errors.iter().any(|e| matches!(
                e,
                ValidationError::MissingRedeemer { .. }
                    | ValidationError::MissingSpendRedeemer { .. }
                    | ValidationError::ExtraRedeemer { .. }
                    | ValidationError::RedeemerIndexOutOfRange { .. }
            )),
            "the probe must not have missing or extra redeemers: {errors:?}"
        );
        errors
    }

    /// Babbage (pv 8) repeats a script certificate: Haskell keys the repeat by its
    /// FIRST occurrence (`addUniqueTxCertPurpose`, Alonzo/UTxO.hs L351-361), so the
    /// repeat's raw index 1 has no redeemer and is NOT a `NoRedeemer`. The V2 mint
    /// after it still reports `NoCostModel V2` (V1 has a model, V2 has none).
    #[test]
    fn no_cost_model_is_reported_past_a_repeated_pre_conway_certificate() {
        let s1 = vec![1u8, 2, 3];
        let s2 = vec![4u8, 5, 6];
        let h1 = dugite_primitives::hash::blake2b_224_tagged(1, &s1);
        let h2 = dugite_primitives::hash::blake2b_224_tagged(2, &s2);
        let cert = Certificate::StakeDeregistration(
            dugite_primitives::credentials::Credential::Script(h1),
        );
        let errors = no_cost_model_probe(
            8,
            CostModels {
                plutus_v1: Some(vec![1]),
                ..Default::default()
            },
            vec![cert.clone(), cert],
            vec![s1],
            vec![s2],
            vec![h2],
            &[(RedeemerTag::Cert, 0), (RedeemerTag::Mint, 0)],
        );
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::Phase2NoCostModel { languages } if languages == &vec![2u8]
            )),
            "got: {errors:?}"
        );
    }

    /// Two same-language scripts without a cost model: exactly ONE `NoCostModel`.
    #[test]
    fn two_same_language_scripts_yield_one_no_cost_model() {
        let s1 = vec![1u8, 2, 3];
        let s2 = vec![4u8, 5, 6];
        let h1 = dugite_primitives::hash::blake2b_224_tagged(2, &s1);
        let h2 = dugite_primitives::hash::blake2b_224_tagged(2, &s2);
        let errors = no_cost_model_probe(
            8,
            CostModels::default(),
            vec![],
            vec![],
            vec![s1, s2],
            vec![h1, h2],
            &[(RedeemerTag::Mint, 0), (RedeemerTag::Mint, 1)],
        );
        let found: Vec<&Vec<u8>> = errors
            .iter()
            .filter_map(|e| match e {
                ValidationError::Phase2NoCostModel { languages } => Some(languages),
                _ => None,
            })
            .collect();
        assert_eq!(found, vec![&vec![2u8]], "got: {errors:?}");
    }

    /// `IsValidTagMismatch` is a proper `ValidationError` variant and can be
    /// constructed and matched as expected.  This guards the variant definition
    /// against refactoring that accidentally removes it or changes its fields.
    #[test]
    fn is_valid_tag_mismatch_variant_is_defined() {
        // Verify the variant can be constructed and compared with matches!().
        // This is the error that `validate_transaction_with_context` emits when
        // a tx has `is_valid=false` but its Plutus scripts evaluate to True
        // (DoS class #522 attacker pattern).
        let err = ValidationError::IsValidTagMismatch {
            declared: false,
            evaluated: true,
        };
        assert!(
            matches!(
                err,
                ValidationError::IsValidTagMismatch {
                    declared: false,
                    evaluated: true
                }
            ),
            "IsValidTagMismatch variant did not match: {err:?}"
        );

        // Also verify the reverse (declared true, evaluated false) — this
        // direction is also theoretically possible but currently not emitted
        // by validate_transaction_with_context (scripts fail ⟹ ScriptFailed).
        let err2 = ValidationError::IsValidTagMismatch {
            declared: true,
            evaluated: false,
        };
        assert!(matches!(
            err2,
            ValidationError::IsValidTagMismatch {
                declared: true,
                evaluated: false
            }
        ));
    }

    // ---------------------------------------------------------------------------
    // Intra-tx DELEGS sequencing — Fix #746
    //
    // Haskell applies certificates left-to-right against evolving state.
    // A [dereg(C), reg(C), delegate(C, pool)] sequence is valid when C is
    // pre-registered: the dereg clears the key, the re-reg re-enters it, the
    // delegation sees it as registered.
    //
    // References:
    //   Shelley LEDGER rule: `certState & certDStateL.accountsL %~ drainAccounts`
    //   Conway Certs.hs: sequential cert application with `processCertPreOncChain`
    //   `DelegateeStakePoolNotRegisteredDELEG` / `StakeKeyRegisteredDELEG` /
    //   `StakeKeyNotRegisteredDELEG` all evaluated against the evolving map.
    // ---------------------------------------------------------------------------

    /// Build a transaction with multiple certificates (no deposit adjustments —
    /// caller is responsible for balancing the body value).
    fn make_multi_cert_tx(utxo_set: &mut UtxoSet, certs: Vec<Certificate>) -> Transaction {
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xCCu8; 32]),
            index: 0,
        };
        utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let mut tx = make_simple_tx(input, 9_800_000, 200_000);
        tx.body.certificates = certs;
        tx
    }

    #[test]
    fn test_intra_tx_dereg_rereg_delegate_accepted() {
        // Mainnet pattern: a pre-registered credential is deregistered, re-registered,
        // then delegated in the SAME transaction.
        // Sequence: [StakeDeregistration(C), StakeRegistration(C), StakeDelegation(C, pool)]
        // Expected: no errors — the sequential semantics make C "unregistered" before
        // the re-registration, and "registered" before the delegation.
        //
        // This is the exact pattern that was falsely rejected by the non-sequential
        // "already registered" check in the pre-fix code path.
        let cred_bytes = [0xA1u8; 28];
        let cred = dugite_primitives::credentials::Credential::VerificationKey(Hash28::from_bytes(
            cred_bytes,
        ));
        let pool_id = Hash28::from_bytes([0xA2u8; 28]);
        let mut params = ProtocolParameters::mainnet_defaults();
        // Zero deposits so value-conservation balances in the simple test body.
        params.key_deposit = Lovelace(0);

        let mut utxo_set = UtxoSet::new();
        let tx = make_multi_cert_tx(
            &mut utxo_set,
            vec![
                Certificate::StakeDeregistration(cred.clone()),
                Certificate::StakeRegistration(cred.clone()),
                Certificate::StakeDelegation {
                    credential: cred.clone(),
                    pool_hash: pool_id,
                },
            ],
        );

        // C is pre-registered with zero balance (withdraw drained or never accumulated).
        let reward_accounts = make_reward_accounts(cred_bytes, 0);
        // Pool is registered.
        let mut registered_pools: std::collections::HashSet<Hash28> = HashSet::new();
        registered_pools.insert(pool_id);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            Some(&registered_pools),
            None,
            Some(&reward_accounts),
            None,
            None, // registered_dreps
            None, // registered_vrf_keys
            None, // node_network
            None, // committee_members
            None, // committee_resigned
            None, // stake_key_deposits
            None, // constitution_script_hash
            None, // vote_delegations
        );

        // Must NOT produce StakeKeyAlreadyRegistered (the bug) or
        // StakeKeyNotRegisteredForDelegation. Witness errors are acceptable in
        // a pure-logic test without real vkey witnesses.
        let has_already_reg = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::StakeKeyAlreadyRegistered { .. })
        }));
        let has_not_reg_for_deleg = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::StakeKeyNotRegisteredForDelegation { .. })
        }));
        assert!(
            !has_already_reg,
            "Expected no StakeKeyAlreadyRegistered for [dereg, re-reg, delegate]; got: {result:?}"
        );
        assert!(
            !has_not_reg_for_deleg,
            "Expected no StakeKeyNotRegisteredForDelegation for [dereg, re-reg, delegate]; got: {result:?}"
        );
    }

    #[test]
    fn test_intra_tx_double_reg_rejected() {
        // A transaction containing [reg(C), reg(C)] must be rejected with
        // StakeKeyAlreadyRegistered on the second registration even when C is
        // not pre-registered in the ledger state — the first cert registers it
        // intra-tx and the second sees it as already registered.
        let cred_bytes = [0xA3u8; 28];
        let cred = dugite_primitives::credentials::Credential::VerificationKey(Hash28::from_bytes(
            cred_bytes,
        ));
        let mut params = ProtocolParameters::mainnet_defaults();
        // Zero deposits so value-conservation balances in the simple test body.
        params.key_deposit = Lovelace(0);

        let mut utxo_set = UtxoSet::new();
        let tx = make_multi_cert_tx(
            &mut utxo_set,
            vec![
                Certificate::StakeRegistration(cred.clone()),
                Certificate::StakeRegistration(cred.clone()),
            ],
        );

        // C is NOT pre-registered — empty reward_accounts.
        let reward_accounts: imbl::HashMap<Hash32, dugite_primitives::value::Lovelace> =
            imbl::HashMap::new();

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        assert!(
            result.is_err(),
            "Expected StakeKeyAlreadyRegistered for [reg, reg]; got Ok"
        );
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::StakeKeyAlreadyRegistered { .. })),
            "Expected StakeKeyAlreadyRegistered for intra-tx double-reg; got: {errors:?}"
        );
    }

    #[test]
    fn test_intra_tx_reg_dereg_rereg_accepted() {
        // A transaction with [reg(C), dereg(C), reg(C)] where C is NOT pre-registered:
        // * reg(C)   → C becomes registered intra-tx
        // * dereg(C) → C becomes unregistered intra-tx
        // * reg(C)   → C becomes registered again — no duplicate error
        // Expected: no StakeKeyAlreadyRegistered on the final cert.
        let cred_bytes = [0xA4u8; 28];
        let cred = dugite_primitives::credentials::Credential::VerificationKey(Hash28::from_bytes(
            cred_bytes,
        ));
        let mut params = ProtocolParameters::mainnet_defaults();
        // Zero deposits so value-conservation balances in the simple test body.
        params.key_deposit = Lovelace(0);

        let mut utxo_set = UtxoSet::new();
        let tx = make_multi_cert_tx(
            &mut utxo_set,
            vec![
                Certificate::StakeRegistration(cred.clone()),
                Certificate::StakeDeregistration(cred.clone()),
                Certificate::StakeRegistration(cred.clone()),
            ],
        );

        // C is NOT pre-registered.
        let reward_accounts: imbl::HashMap<Hash32, dugite_primitives::value::Lovelace> =
            imbl::HashMap::new();

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let has_dup_err = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::StakeKeyAlreadyRegistered { .. })
        }));
        assert!(
            !has_dup_err,
            "Expected no StakeKeyAlreadyRegistered for [reg, dereg, reg]; got: {result:?}"
        );
    }

    #[test]
    fn test_intra_tx_delegation_after_intra_tx_dereg_rereg_accepted() {
        // Extended version: [dereg(C), reg(C), delegate(C, pool)] where C IS
        // pre-registered. Checks that the delegation check (`new_stake_keys` overlay)
        // also handles the case where C was deregistered-then-reregistered intra-tx.
        let cred_bytes = [0xA5u8; 28];
        let cred = dugite_primitives::credentials::Credential::VerificationKey(Hash28::from_bytes(
            cred_bytes,
        ));
        let pool_id = Hash28::from_bytes([0xA6u8; 28]);
        let mut params = ProtocolParameters::mainnet_defaults();
        // Zero deposits so value-conservation balances in the simple test body.
        params.key_deposit = Lovelace(0);

        let mut utxo_set = UtxoSet::new();
        let tx = make_multi_cert_tx(
            &mut utxo_set,
            vec![
                Certificate::StakeDeregistration(cred.clone()),
                Certificate::StakeRegistration(cred.clone()),
                Certificate::StakeDelegation {
                    credential: cred.clone(),
                    pool_hash: pool_id,
                },
            ],
        );

        // C is pre-registered, zero balance.
        let reward_accounts = make_reward_accounts(cred_bytes, 0);
        let mut registered_pools: std::collections::HashSet<Hash28> = HashSet::new();
        registered_pools.insert(pool_id);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            Some(&registered_pools),
            None,
            Some(&reward_accounts),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        // Must NOT produce StakeKeyAlreadyRegistered or
        // StakeKeyNotRegisteredForDelegation. Witness errors are acceptable.
        let has_already_reg = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::StakeKeyAlreadyRegistered { .. })
        }));
        let has_not_reg_for_deleg = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::StakeKeyNotRegisteredForDelegation { .. })
        }));
        assert!(
            !has_already_reg,
            "Expected no StakeKeyAlreadyRegistered for [dereg, re-reg, delegate] (pre-registered); got: {result:?}"
        );
        assert!(
            !has_not_reg_for_deleg,
            "Expected no StakeKeyNotRegisteredForDelegation for [dereg, re-reg, delegate] (pre-registered); got: {result:?}"
        );
    }

    // ---------------------------------------------------------------------------
    // Intra-tx DELEGS sequencing — #746 review follow-ups (2026-06-12)
    //
    // The delegation check and the deregistration check must BOTH see the
    // evolving registered-set: a same-tx dereg hides the credential from
    // later delegation certs, and a dereg of a credential that is not
    // registered at that point fires `StakeKeyNotRegisteredDELEG` (#748).
    // ---------------------------------------------------------------------------

    /// [dereg(C), delegate(C, pool)] with C PRE-registered: Haskell applies
    /// certs left-to-right, so the delegation sees C unregistered → rejected.
    /// Pre-fix dugite accepted this (forge-invalid polarity).
    #[test]
    fn test_intra_tx_dereg_then_delegate_rejected() {
        let cred_bytes = [0xB1u8; 28];
        let cred = dugite_primitives::credentials::Credential::VerificationKey(Hash28::from_bytes(
            cred_bytes,
        ));
        let pool_id = Hash28::from_bytes([0xB2u8; 28]);
        let mut params = ProtocolParameters::mainnet_defaults();
        params.key_deposit = Lovelace(0);

        let mut utxo_set = UtxoSet::new();
        let tx = make_multi_cert_tx(
            &mut utxo_set,
            vec![
                Certificate::StakeDeregistration(cred.clone()),
                Certificate::StakeDelegation {
                    credential: cred.clone(),
                    pool_hash: pool_id,
                },
            ],
        );

        let reward_accounts = make_reward_accounts(cred_bytes, 0);
        let mut registered_pools: std::collections::HashSet<Hash28> = HashSet::new();
        registered_pools.insert(pool_id);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            Some(&registered_pools),
            None,
            Some(&reward_accounts),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let rejected = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::StakeKeyNotRegisteredForDelegation { .. })
        }));
        assert!(
            rejected,
            "[dereg(C), delegate(C)] must fire StakeKeyNotRegisteredForDelegation \
             (Haskell left-to-right DELEGS); got: {result:?}"
        );
    }

    /// [reg(C), dereg(C), delegate(C, pool)] with C NOT pre-registered: the
    /// intra-tx registration is cancelled by the dereg before the delegation
    /// → rejected. Pre-fix `new_stake_keys` was never pruned on dereg.
    #[test]
    fn test_intra_tx_reg_dereg_delegate_rejected() {
        let cred_bytes = [0xB3u8; 28];
        let cred = dugite_primitives::credentials::Credential::VerificationKey(Hash28::from_bytes(
            cred_bytes,
        ));
        let pool_id = Hash28::from_bytes([0xB4u8; 28]);
        let mut params = ProtocolParameters::mainnet_defaults();
        params.key_deposit = Lovelace(0);

        let mut utxo_set = UtxoSet::new();
        let tx = make_multi_cert_tx(
            &mut utxo_set,
            vec![
                Certificate::StakeRegistration(cred.clone()),
                Certificate::StakeDeregistration(cred.clone()),
                Certificate::StakeDelegation {
                    credential: cred.clone(),
                    pool_hash: pool_id,
                },
            ],
        );

        // C is NOT pre-registered.
        let reward_accounts = make_reward_accounts([0xEEu8; 28], 0);
        let mut registered_pools: std::collections::HashSet<Hash28> = HashSet::new();
        registered_pools.insert(pool_id);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            Some(&registered_pools),
            None,
            Some(&reward_accounts),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let rejected = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::StakeKeyNotRegisteredForDelegation { .. })
        }));
        assert!(
            rejected,
            "[reg(C), dereg(C), delegate(C)] must fire StakeKeyNotRegisteredForDelegation \
             (the dereg prunes the intra-tx registration); got: {result:?}"
        );
    }

    /// Deregistration of a credential that is not registered (pre-tx or
    /// intra-tx) fires `StakeKeyNotRegisteredDELEG` (#748). Pre-fix dugite
    /// accepted it: a dugite BP could forge a Haskell-invalid block and the
    /// apply path refunded a deposit that was never paid.
    #[test]
    fn test_dereg_of_unregistered_rejected() {
        let cred = dugite_primitives::credentials::Credential::VerificationKey(Hash28::from_bytes(
            [0xB5u8; 28],
        ));
        let mut params = ProtocolParameters::mainnet_defaults();
        params.key_deposit = Lovelace(0);

        let mut utxo_set = UtxoSet::new();
        let tx = make_multi_cert_tx(
            &mut utxo_set,
            vec![Certificate::StakeDeregistration(cred.clone())],
        );

        // Accounts map exists but does NOT contain C.
        let reward_accounts = make_reward_accounts([0xEFu8; 28], 0);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let rejected = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::StakeKeyNotRegisteredForDeregistration { .. })
        }));
        assert!(
            rejected,
            "dereg of an unregistered credential must fire \
             StakeKeyNotRegisteredForDeregistration; got: {result:?}"
        );
    }

    /// [reg(C), dereg(C), dereg(C)]: the SECOND dereg sees C unregistered →
    /// rejected; the first is fine (intra-tx registration).
    #[test]
    fn test_intra_tx_double_dereg_second_rejected() {
        let cred = dugite_primitives::credentials::Credential::VerificationKey(Hash28::from_bytes(
            [0xB6u8; 28],
        ));
        let mut params = ProtocolParameters::mainnet_defaults();
        params.key_deposit = Lovelace(0);

        let mut utxo_set = UtxoSet::new();
        let tx = make_multi_cert_tx(
            &mut utxo_set,
            vec![
                Certificate::StakeRegistration(cred.clone()),
                Certificate::StakeDeregistration(cred.clone()),
                Certificate::StakeDeregistration(cred.clone()),
            ],
        );

        let reward_accounts = make_reward_accounts([0xEDu8; 28], 0);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let rejected = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::StakeKeyNotRegisteredForDeregistration { .. })
        }));
        assert!(
            rejected,
            "[reg, dereg, dereg] must reject the second dereg; got: {result:?}"
        );
    }

    /// Sanity: [dereg(C)] with C pre-registered and zero balance must NOT
    /// fire the new dereg-registered check (no regression on the normal
    /// deregistration path).
    #[test]
    fn test_dereg_of_preregistered_accepted() {
        let cred_bytes = [0xB7u8; 28];
        let cred = dugite_primitives::credentials::Credential::VerificationKey(Hash28::from_bytes(
            cred_bytes,
        ));
        let mut params = ProtocolParameters::mainnet_defaults();
        params.key_deposit = Lovelace(0);

        let mut utxo_set = UtxoSet::new();
        let tx = make_multi_cert_tx(
            &mut utxo_set,
            vec![Certificate::StakeDeregistration(cred.clone())],
        );

        let reward_accounts = make_reward_accounts(cred_bytes, 0);

        let result = validate_transaction_with_pools(
            &tx,
            &utxo_set,
            &params,
            100,
            300,
            None,
            None,
            None,
            Some(&reward_accounts),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let false_fire = matches!(&result, Err(errors) if errors.iter().any(|e| {
            matches!(e, ValidationError::StakeKeyNotRegisteredForDeregistration { .. })
        }));
        assert!(
            !false_fire,
            "dereg of a pre-registered credential must not fire the #748 check; got: {result:?}"
        );
    }

    use super::super::EnactedGovRoots;

    // =====================================================================
    // InvalidPrevGovActionId (Conway GOV tag 8)
    // =====================================================================
    //
    // P0 regression guard. dugite used to WARN-and-drop a proposal whose
    // `prev_action_id` did not chain onto its purpose, on the stated (wrong)
    // assumption that "Haskell also drops such proposals without failing the
    // tx". Haskell fails the transaction:
    //
    //   case proposalsAddAction actionState proposals of
    //     Just updatedProposals -> pure updatedProposals
    //     Nothing -> proposals <$ failBecause (injectFailure $
    //                  InvalidPrevGovActionId proposal)
    //
    // Consequence of the gap, reproduced on the local devnet: dugite's mempool
    // admitted a ParameterChange carrying prev_action_id=None AFTER another
    // ParameterChange had been enacted, the forge minted it into block 894 at
    // slot 1870, and cardano-node 11.0.1 rejected the block with
    // `ConwayGovFailure (InvalidPrevGovActionId …)` and answered ShutdownPeer.
    // The chain split: dugite ran on to block 1106 while cardano-node froze at
    // 892.

    fn pc_proposal(prev: Option<GovActionId>) -> ProposalProcedure {
        ProposalProcedure {
            deposit: Lovelace(100_000_000_000),
            return_addr: vec![0xE0; 29],
            gov_action: GovAction::ParameterChange {
                prev_action_id: prev,
                protocol_param_update: Box::new(ProtocolParamUpdate::default()),
                policy_hash: None,
            },
            anchor: Anchor {
                url: String::new(),
                data_hash: Hash32::ZERO,
            },
        }
    }

    fn gid(byte: u8, idx: u32) -> GovActionId {
        GovActionId {
            transaction_id: Hash32::from_bytes([byte; 32]),
            action_index: idx,
        }
    }

    /// Run Phase-1 and report whether InvalidPrevGovActionId fired.
    fn invalid_prev_fires(
        proposals: Vec<ProposalProcedure>,
        roots: Option<EnactedGovRoots>,
        active: HashMap<GovActionId, ActiveProposal>,
    ) -> bool {
        let params = conway_pparams_pv10();
        let utxo_set = UtxoSet::new();
        let tx = make_gov_tx(proposals, BTreeMap::new());
        let mut context = ValidationContext::new()
            .with_active_proposals(active)
            .with_epoch(5);
        if let Some(r) = roots {
            context = context.with_enacted_gov_roots(r);
        }
        // The tx also fails NoInputs; we only care whether OUR predicate fired.
        match validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context) {
            Ok(_) => false,
            Err(errors) => errors
                .iter()
                .any(|e| matches!(e, ValidationError::InvalidPrevGovActionId { .. })),
        }
    }

    /// THE devnet bug: prev_action_id=None while the purpose already has an
    /// enacted root. Must be rejected, not dropped.
    #[test]
    fn invalid_prev_gov_action_id_rejects_none_when_root_exists() {
        let roots = EnactedGovRoots {
            pparam_update: Some(gid(0x11, 0)),
            ..Default::default()
        };
        assert!(
            invalid_prev_fires(vec![pc_proposal(None)], Some(roots), HashMap::new()),
            "a ParameterChange with prev_action_id=None must be REJECTED once a \
             ParameterChange has been enacted — dropping it splits the chain"
        );
    }

    /// Genuine genesis root: no ParameterChange enacted yet, so None is valid.
    #[test]
    fn invalid_prev_gov_action_id_allows_none_at_genesis_root() {
        assert!(
            !invalid_prev_fires(
                vec![pc_proposal(None)],
                Some(EnactedGovRoots::default()),
                HashMap::new()
            ),
            "prev_action_id=None is the correct genesis root when nothing is enacted"
        );
    }

    /// Chaining onto the enacted root is valid.
    #[test]
    fn invalid_prev_gov_action_id_allows_chaining_onto_enacted_root() {
        let root = gid(0x11, 0);
        let roots = EnactedGovRoots {
            pparam_update: Some(root.clone()),
            ..Default::default()
        };
        assert!(
            !invalid_prev_fires(vec![pc_proposal(Some(root))], Some(roots), HashMap::new()),
            "a proposal naming the enacted root as parent must be accepted"
        );
    }

    /// Chaining onto an active in-flight proposal is valid.
    #[test]
    fn invalid_prev_gov_action_id_allows_chaining_onto_in_flight_proposal() {
        let in_flight = gid(0x22, 0);
        let mut active: HashMap<GovActionId, ActiveProposal> = HashMap::new();
        active.insert(
            in_flight.clone(),
            ActiveProposal {
                gov_action: GovAction::ParameterChange {
                    prev_action_id: None,
                    protocol_param_update: Box::new(ProtocolParamUpdate::default()),
                    policy_hash: None,
                },
                return_addr: vec![0xE0; 29],
                deposit: Lovelace(100_000_000_000),
                expires_after_epoch: EpochNo(50),
                proposed_in_epoch: EpochNo(4),
            },
        );
        assert!(
            !invalid_prev_fires(
                vec![pc_proposal(Some(in_flight))],
                Some(EnactedGovRoots::default()),
                active
            ),
            "an in-flight proposal is a valid parent (Haskell: Map.member parentId graph)"
        );
    }

    /// A prev_action_id that is neither root nor in-flight is rejected.
    #[test]
    fn invalid_prev_gov_action_id_rejects_unknown_parent() {
        let roots = EnactedGovRoots {
            pparam_update: Some(gid(0x11, 0)),
            ..Default::default()
        };
        assert!(
            invalid_prev_fires(
                vec![pc_proposal(Some(gid(0xDE, 7)))],
                Some(roots),
                HashMap::new()
            ),
            "a dangling prev_action_id must be rejected"
        );
    }

    /// Haskell folds processProposal over the tx's proposals in order, so
    /// proposal N may chain onto proposal N-1 of the SAME tx.
    #[test]
    fn invalid_prev_gov_action_id_allows_same_tx_earlier_proposal_as_parent() {
        // make_gov_tx fixes tx.hash to [0xAB; 32]; proposal 1 names proposal 0.
        let parent = GovActionId {
            transaction_id: Hash32::from_bytes([0xAB; 32]),
            action_index: 0,
        };
        assert!(
            !invalid_prev_fires(
                vec![pc_proposal(None), pc_proposal(Some(parent))],
                Some(EnactedGovRoots::default()),
                HashMap::new()
            ),
            "proposal 1 chaining onto proposal 0 of the same tx must be accepted"
        );
    }

    /// ...but a forward/self reference within the same tx is NOT yet in the
    /// proposal set when it is processed, so it must be rejected.
    #[test]
    fn invalid_prev_gov_action_id_rejects_same_tx_forward_reference() {
        let self_ref = GovActionId {
            transaction_id: Hash32::from_bytes([0xAB; 32]),
            action_index: 1,
        };
        assert!(
            invalid_prev_fires(
                vec![pc_proposal(Some(self_ref))],
                Some(EnactedGovRoots::default()),
                HashMap::new()
            ),
            "a proposal may not name itself or a later sibling as parent"
        );
    }

    /// InfoAction has no lineage — never fires regardless of roots.
    #[test]
    fn invalid_prev_gov_action_id_ignores_lineage_free_actions() {
        let info = ProposalProcedure {
            deposit: Lovelace(100_000_000_000),
            return_addr: vec![0xE0; 29],
            gov_action: GovAction::InfoAction,
            anchor: Anchor {
                url: String::new(),
                data_hash: Hash32::ZERO,
            },
        };
        let roots = EnactedGovRoots {
            pparam_update: Some(gid(0x11, 0)),
            hard_fork: Some(gid(0x12, 0)),
            committee: Some(gid(0x13, 0)),
            constitution: Some(gid(0x14, 0)),
        };
        assert!(
            !invalid_prev_fires(vec![info], Some(roots), HashMap::new()),
            "InfoAction carries no prev_action_id and must never trip the predicate"
        );
    }

    /// NoConfidence and UpdateCommittee share ONE committee lineage in Haskell
    /// (`grCommittee`), so an enacted UpdateCommittee roots NoConfidence too.
    #[test]
    fn invalid_prev_gov_action_id_shares_committee_root_across_both_committee_actions() {
        let roots = EnactedGovRoots {
            committee: Some(gid(0x13, 0)),
            ..Default::default()
        };
        let no_conf = ProposalProcedure {
            deposit: Lovelace(100_000_000_000),
            return_addr: vec![0xE0; 29],
            gov_action: GovAction::NoConfidence {
                prev_action_id: None,
            },
            anchor: Anchor {
                url: String::new(),
                data_hash: Hash32::ZERO,
            },
        };
        assert!(
            invalid_prev_fires(vec![no_conf], Some(roots.clone()), HashMap::new()),
            "NoConfidence must chain onto the committee root set by UpdateCommittee"
        );
        let no_conf_ok = ProposalProcedure {
            deposit: Lovelace(100_000_000_000),
            return_addr: vec![0xE0; 29],
            gov_action: GovAction::NoConfidence {
                prev_action_id: Some(gid(0x13, 0)),
            },
            anchor: Anchor {
                url: String::new(),
                data_hash: Hash32::ZERO,
            },
        };
        assert!(
            !invalid_prev_fires(vec![no_conf_ok], Some(roots), HashMap::new()),
            "naming the shared committee root as parent must be accepted"
        );
    }

    /// Lenient default: without enacted roots the predicate is skipped, so
    /// callers with no gov plumbing don't see false positives.
    #[test]
    fn invalid_prev_gov_action_id_skipped_without_roots_context() {
        assert!(
            !invalid_prev_fires(vec![pc_proposal(Some(gid(0xDE, 7)))], None, HashMap::new()),
            "predicate must be skipped when enacted_gov_roots is None"
        );
    }

    // =====================================================================
    // ProposalCantFollow (Conway GOV tag 10) — end-to-end wiring
    // =====================================================================
    //
    // Haskell's `badHardFork` in `processProposal` fails the WHOLE
    // transaction (`failOnJust ... injectFailure`) when a HardForkInitiation
    // proposal's target ProtVer does not `pvCanFollow` its resolved base.
    // Before this fix, `crates/dugite-ledger/src/validation/` had NO check
    // for this predicate at all — dugite's Phase-1 mempool admission would
    // accept a HardForkInitiation proposing an illegal version jump (e.g.
    // skipping a major version), which cardano-node rejects outright. A
    // dugite block-producer forging such a tx would mint a block every
    // Haskell peer rejects and never re-requests successfully — the
    // `#996`-class wedge one purpose earlier.

    fn hf_proposal(prev: Option<GovActionId>, target: (u64, u64)) -> ProposalProcedure {
        ProposalProcedure {
            deposit: Lovelace(100_000_000_000),
            return_addr: vec![0xE0; 29],
            gov_action: GovAction::HardForkInitiation {
                prev_action_id: prev,
                protocol_version: target,
            },
            anchor: Anchor {
                url: String::new(),
                data_hash: Hash32::ZERO,
            },
        }
    }

    /// Run Phase-1 (at PV 10, matching `conway_pparams_pv10`) and report
    /// whether `ProposalCantFollow` fired.
    fn proposal_cant_follow_fires(
        proposals: Vec<ProposalProcedure>,
        roots: Option<EnactedGovRoots>,
    ) -> bool {
        let params = conway_pparams_pv10(); // (10, 0)
        let utxo_set = UtxoSet::new();
        let tx = make_gov_tx(proposals, BTreeMap::new());
        let mut context = ValidationContext::new().with_epoch(5);
        if let Some(r) = roots {
            context = context.with_enacted_gov_roots(r);
        }
        match validate_transaction_with_context(&tx, &utxo_set, &params, 100, 500, None, context) {
            Ok(_) => false,
            Err(errors) => errors
                .iter()
                .any(|e| matches!(e, ValidationError::ProposalCantFollow { .. })),
        }
    }

    /// Genesis-root major bump (10,0) -> (11,0): legal, must NOT fire.
    #[test]
    fn proposal_cant_follow_accepts_legal_major_bump() {
        assert!(
            !proposal_cant_follow_fires(
                vec![hf_proposal(None, (11, 0))],
                Some(EnactedGovRoots::default())
            ),
            "a legal (curMajor+1, 0) HardForkInitiation must be accepted"
        );
    }

    /// Genesis-root double major bump (10,0) -> (12,0): illegal, must fire
    /// and reject the WHOLE transaction (not just drop the proposal).
    #[test]
    fn proposal_cant_follow_rejects_illegal_double_major_bump() {
        assert!(
            proposal_cant_follow_fires(
                vec![hf_proposal(None, (12, 0))],
                Some(EnactedGovRoots::default())
            ),
            "a HardForkInitiation skipping a major version must be rejected at Phase-1 — \
             cardano-node rejects it via ConwayGovFailure (ProposalCantFollow …)"
        );
    }

    /// Genesis-root illegal minor skip (10,0) -> (10,2): must fire.
    #[test]
    fn proposal_cant_follow_rejects_illegal_minor_skip() {
        assert!(
            proposal_cant_follow_fires(
                vec![hf_proposal(None, (10, 2))],
                Some(EnactedGovRoots::default())
            ),
            "a HardForkInitiation skipping a minor version must be rejected"
        );
    }

    /// Legal minor bump (10,0) -> (10,1): must NOT fire.
    #[test]
    fn proposal_cant_follow_accepts_legal_minor_bump() {
        assert!(
            !proposal_cant_follow_fires(
                vec![hf_proposal(None, (10, 1))],
                Some(EnactedGovRoots::default())
            ),
            "a legal (curMajor, curMinor+1) HardForkInitiation must be accepted"
        );
    }

    /// Chaining onto the enacted HardFork root with a legal step is
    /// accepted.
    #[test]
    fn proposal_cant_follow_accepts_chaining_onto_enacted_root() {
        let root = gid(0x21, 0);
        let roots = EnactedGovRoots {
            hard_fork: Some(root.clone()),
            ..Default::default()
        };
        assert!(
            !proposal_cant_follow_fires(vec![hf_proposal(Some(root), (11, 0))], Some(roots)),
            "chaining onto the enacted HardFork root with a legal major bump must be accepted"
        );
    }

    /// Lenient default: skipped entirely when `enacted_gov_roots` is None,
    /// matching every sibling GOV predicate's convention.
    #[test]
    fn proposal_cant_follow_skipped_without_roots_context() {
        assert!(
            !proposal_cant_follow_fires(vec![hf_proposal(None, (12, 0))], None),
            "predicate must be skipped when enacted_gov_roots is None"
        );
    }

    /// Non-HardFork proposals never trip this predicate regardless of PV.
    #[test]
    fn proposal_cant_follow_ignores_non_hardfork_actions() {
        assert!(
            !proposal_cant_follow_fires(vec![pc_proposal(None)], Some(EnactedGovRoots::default())),
            "a ParameterChange proposal must never trip ProposalCantFollow"
        );
    }

    // ---------------------------------------------------------------------------
    // #1193: the phase-2 skip flag must not outlive `apply_block`
    // ---------------------------------------------------------------------------
    //
    // `apply_block` suppresses sequential phase-2 evaluation on its thread for
    // the duration of the tx loop (deferred-parallel strategy). It used to
    // restore the flag by hand at the very end, so every early `return Err` /
    // `?` in between left it set: after a block was rejected, any later
    // `validate_transaction_with_context` on that thread skipped Phase-2 and
    // admitted a tx the Haskell ledger rejects (UTXOS `CollectErrors` /
    // `ValidationTagMismatch`). The verdict then depended on what the thread had
    // done before, so two nodes could disagree on one block.

    /// Minimal Conway block for `apply_block`, carrying `txs`.
    fn block_with_txs(txs: Vec<Transaction>) -> dugite_primitives::block::Block {
        use dugite_primitives::block::{
            Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput,
        };
        use dugite_primitives::time::BlockNo;
        Block {
            header: BlockHeader {
                header_hash: Hash32::from_bytes([0x11; 32]),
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
                slot: SlotNo(1_000),
                epoch_nonce: Hash32::ZERO,
                body_size: 0,
                body_hash: Hash32::ZERO,
                operational_cert: OperationalCert {
                    hot_vkey: vec![],
                    sequence_number: 0,
                    kes_period: 0,
                    sigma: vec![],
                },
                protocol_version: ProtocolVersion { major: 9, minor: 0 },
                kes_signature: vec![],
            },
            transactions: txs,
            era: dugite_primitives::era::Era::Conway,
            raw_cbor: None,
            byron: None,
            dijkstra: None,
        }
    }

    /// The verdict for the Plutus tx must be identical before and after a
    /// rejected `apply_block` on the same thread. The tx has no slot
    /// configuration, which is a Phase-2 precondition (`MissingSlotConfig`)
    /// raised only when Phase-2 runs.
    #[test]
    fn test_failed_apply_block_does_not_leak_phase2_skip_into_validation() {
        use crate::state::{BlockValidationMode, LedgerError, LedgerState};
        use dugite_primitives::transaction::TransactionInput;

        let verdict = || {
            let (utxo_set, mut tx) = make_plutus_utxo_and_tx(Some(vec![0x84, 0x00]));
            // Give the tx a full evaluation context so that the ONLY thing
            // that can reject it is Phase-2 itself: a cost model for the
            // executed language, the matching script-integrity hash, and a
            // slot configuration. The tx's CBOR does not decode as a
            // transaction, so Phase-2 collection fails (`Phase2CollectError`,
            // the class the leak flipped to "ok").
            let mut params = ProtocolParameters::mainnet_defaults();
            params.cost_models.plutus_v1 = Some(vec![100; 166]);
            tx.body.script_data_hash = Some(dugite_serialization::compute_script_data_hash(
                &tx.witness_set.redeemers,
                &[],
                &params.cost_models,
                true,
                false,
                false,
                None,
                None,
                params.protocol_version_major >= 9,
            ));
            let slot_config = crate::plutus::SlotConfig::default();
            validate_transaction_with_context(
                &tx,
                &utxo_set,
                &params,
                100,
                300,
                Some(&slot_config),
                ValidationContext::new(),
            )
        };

        let before = verdict().expect_err("a tx whose Phase-2 collection fails must be rejected");
        assert!(
            before
                .iter()
                .any(|e| matches!(e, ValidationError::Phase2CollectError(_))),
            "baseline must be rejected by Phase-2 evaluation, got: {before:?}"
        );

        // A block that `apply_block(ValidateAll)` rejects AFTER it has set the
        // skip flag: the second copy of a tx re-spends consumed inputs.
        let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0xD0; 32]),
            index: 0,
        };
        state.utxo.utxo_set.insert(
            input.clone(),
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );
        let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([0xD1; 32]));
        tx.body.inputs = vec![input];
        tx.body.outputs = vec![TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![1u8; 32],
            }),
            value: Value::lovelace(4_500_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        }];
        tx.body.fee = Lovelace(500_000);
        let block = block_with_txs(vec![tx.clone(), tx]);
        let applied = state.apply_block(&block, BlockValidationMode::ValidateAll);
        assert!(
            matches!(applied, Err(LedgerError::BlockTxValidationFailed { .. })),
            "the duplicate-tx block must be rejected, got: {applied:?}"
        );

        let after = verdict().expect_err(
            "a rejected apply_block must not make this thread skip Phase-2 for later validation",
        );
        assert!(
            after
                .iter()
                .any(|e| matches!(e, ValidationError::Phase2CollectError(_))),
            "verdict changed after a failed apply_block: before={before:?} after={after:?}"
        );
    }

    /// The guard restores the previous value even when its holder unwinds, and
    /// nested guards restore what each found (not unconditionally `false`).
    #[test]
    fn test_phase2_skip_guard_restores_on_unwind_and_nests() {
        use super::super::Phase2SkipGuard;

        let (utxo_set, tx) = make_plutus_utxo_and_tx(Some(vec![0x84, 0x00]));
        let params = ProtocolParameters::mainnet_defaults();
        let rejected_by_phase2 = || {
            validate_transaction_with_context(
                &tx,
                &utxo_set,
                &params,
                100,
                300,
                None,
                ValidationContext::new(),
            )
            .err()
            .is_some_and(|es| {
                es.iter()
                    .any(|e| matches!(e, ValidationError::MissingSlotConfig))
            })
        };

        assert!(rejected_by_phase2());
        let unwound = std::panic::catch_unwind(|| {
            let _g = Phase2SkipGuard::new();
            panic!("unwind with the guard held");
        });
        assert!(unwound.is_err());
        assert!(
            rejected_by_phase2(),
            "guard must restore the flag on panic unwinding"
        );

        let outer = Phase2SkipGuard::new();
        assert!(!rejected_by_phase2(), "outer guard suppresses Phase-2");
        drop(Phase2SkipGuard::new());
        assert!(
            !rejected_by_phase2(),
            "an inner guard must restore the OUTER guard's value, not false"
        );
        drop(outer);
        assert!(rejected_by_phase2());
    }

    // ---------------------------------------------------------------------------
    // Native scripts supplied by REFERENCE INPUT are evaluated (Rule 13).
    //
    // Haskell `validateFailedBabbageScripts` (`eras/babbage/impl/src/Cardano/
    // Ledger/Babbage/Rules/Utxow.hs:211-229`, cardano-ledger f649f975) filters
    // `scriptsProvided`, and `getBabbageScriptsProvided` (`Babbage/UTxO.hs:136-
    // 146`) puts the reference scripts of spending AND reference inputs into
    // that map. So a needed native script that arrives only by reference is
    // evaluated, and a failing one is `ScriptWitnessNotValidatingUTXOW {h}`.
    // dugite used to evaluate witness-set scripts only, and accepted such a tx.
    //
    // Every purpose is driven through `validate_transaction`. Each case is run
    // twice: with no signature from K (must be rejected with exactly
    // `NativeScriptFailed {h}`), and signed by K (that error must vanish, and
    // NOTHING else may change — the satisfied run's errors are the unsatisfied
    // run's minus the native failure). Spend, mint, withdrawal and certificate
    // are also required to be fully accepted when satisfied.
    // ---------------------------------------------------------------------------
    mod native_reference_scripts {
        use super::*;
        use dugite_primitives::address::EnterpriseAddress;
        use dugite_primitives::credentials::Credential;

        const NATIVE_KEY_SEED: [u8; 32] = [0x79; 32];
        const FUND_ID: [u8; 32] = [0x01; 32];
        const REF_ID: [u8; 32] = [0x03; 32];
        const REF_ID_2: [u8; 32] = [0x04; 32];

        fn native_key() -> dugite_crypto::keys::PaymentSigningKey {
            dugite_crypto::keys::PaymentSigningKey::from_bytes(&NATIVE_KEY_SEED).unwrap()
        }

        /// `ScriptPubkey(K)`: satisfied iff the tx carries a vkey witness of K.
        fn pubkey_script() -> NativeScript {
            NativeScript::ScriptPubkey(native_key().verification_key().hash().to_hash32_padded())
        }

        fn hash_of(script: &NativeScript) -> Hash28 {
            compute_script_ref_hash(&ScriptRef::native(script.clone()))
        }

        fn txin(id: [u8; 32]) -> TransactionInput {
            TransactionInput {
                transaction_id: Hash32::from_bytes(id),
                index: 0,
            }
        }

        fn byron_out(lovelace: u64, script_ref: Option<ScriptRef>) -> TransactionOutput {
            TransactionOutput {
                address: crate::byron_fixture::address(),
                value: Value::lovelace(lovelace),
                datum: OutputDatum::None,
                script_ref,
                is_legacy: false,
                raw_cbor: None,
            }
        }

        fn script_locked_out(h: Hash28, lovelace: u64) -> TransactionOutput {
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: dugite_primitives::network::NetworkId::Testnet,
                    payment: Credential::Script(h),
                }),
                value: Value::lovelace(lovelace),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            }
        }

        /// A UTxO with a 10 ADA funding input and a reference output that
        /// carries `script` as its reference script.
        fn utxo_with_ref(script: &NativeScript) -> UtxoSet {
            let mut utxo = UtxoSet::new();
            utxo.insert(txin(FUND_ID), byron_out(10_000_000, None));
            utxo.insert(
                txin(REF_ID),
                byron_out(2_000_000, Some(ScriptRef::native(script.clone()))),
            );
            utxo
        }

        fn sign_with_native_key(tx: &mut Transaction) {
            let sk = native_key();
            tx.witness_set.vkey_witnesses.push(VKeyWitness {
                vkey: sk.verification_key().to_bytes().to_vec(),
                signature: sk.sign(tx.hash.as_bytes()),
            });
        }

        fn validate(tx: &Transaction, utxo: &UtxoSet) -> Vec<ValidationError> {
            let params = ProtocolParameters::mainnet_defaults();
            match validate_transaction(tx, utxo, &params, 100, 300, None) {
                Ok(()) => vec![],
                Err(errors) => errors,
            }
        }

        /// The hash sets of every `NativeScriptFailed` error, in order.
        fn native_failures(errors: &[ValidationError]) -> Vec<Vec<String>> {
            errors
                .iter()
                .filter_map(|e| match e {
                    ValidationError::NativeScriptFailed { hashes } => Some(hashes.clone()),
                    _ => None,
                })
                .collect()
        }

        fn without_native(errors: &[ValidationError]) -> Vec<String> {
            errors
                .iter()
                .filter(|e| !matches!(e, ValidationError::NativeScriptFailed { .. }))
                .map(|e| format!("{e:?}"))
                .collect()
        }

        /// Run `tx` unsigned and signed by K; check the native verdict both ways.
        /// Returns the satisfied run's errors.
        fn check_both_ways(tx: &Transaction, utxo: &UtxoSet, h: Hash28) -> Vec<ValidationError> {
            let unsatisfied = validate(tx, utxo);
            assert_eq!(
                native_failures(&unsatisfied),
                vec![vec![h.to_hex()]],
                "an unsatisfied reference native script must be evaluated and fail: \
                 {unsatisfied:?}"
            );
            let mut signed = tx.clone();
            sign_with_native_key(&mut signed);
            let satisfied = validate(&signed, utxo);
            assert!(
                native_failures(&satisfied).is_empty(),
                "a satisfied reference native script must pass: {satisfied:?}"
            );
            assert_eq!(
                without_native(&satisfied),
                without_native(&unsatisfied),
                "signing by K may change ONLY the native verdict"
            );
            satisfied
        }

        #[test]
        fn spend_by_reference_native_script() {
            let script = pubkey_script();
            let h = hash_of(&script);
            let mut utxo = utxo_with_ref(&script);
            let locked = txin([0x05; 32]);
            utxo.insert(locked.clone(), script_locked_out(h, 10_000_000));
            let mut tx = make_simple_tx(locked, 9_800_000, 200_000);
            tx.body.reference_inputs.push(txin(REF_ID));
            let satisfied = check_both_ways(&tx, &utxo, h);
            assert!(satisfied.is_empty(), "{satisfied:?}");
        }

        #[test]
        fn mint_by_reference_native_script() {
            let script = pubkey_script();
            let h = hash_of(&script);
            let utxo = utxo_with_ref(&script);
            let asset = AssetName(b"Token".to_vec());
            let mut tx = make_simple_tx(txin(FUND_ID), 9_800_000, 200_000);
            tx.body.reference_inputs.push(txin(REF_ID));
            tx.body.mint.entry(h).or_default().insert(asset.clone(), 10);
            tx.body.outputs[0]
                .value
                .multi_asset
                .entry(h)
                .or_default()
                .insert(asset, 10);
            let satisfied = check_both_ways(&tx, &utxo, h);
            assert!(satisfied.is_empty(), "{satisfied:?}");
        }

        #[test]
        fn withdrawal_by_reference_native_script() {
            let script = pubkey_script();
            let h = hash_of(&script);
            let utxo = utxo_with_ref(&script);
            let mut tx = make_simple_tx(txin(FUND_ID), 10_300_000, 200_000);
            tx.body.reference_inputs.push(txin(REF_ID));
            tx.body
                .withdrawals
                .insert(make_reward_account_script(h), Lovelace(500_000));
            let satisfied = check_both_ways(&tx, &utxo, h);
            assert!(satisfied.is_empty(), "{satisfied:?}");
        }

        #[test]
        fn certificate_by_reference_native_script() {
            let script = pubkey_script();
            let h = hash_of(&script);
            let utxo = utxo_with_ref(&script);
            let key_deposit = ProtocolParameters::mainnet_defaults().key_deposit.0;
            let mut tx = make_simple_tx(txin(FUND_ID), 9_800_000 + key_deposit, 200_000);
            tx.body.reference_inputs.push(txin(REF_ID));
            tx.body
                .certificates
                .push(Certificate::StakeDeregistration(Credential::Script(h)));
            let satisfied = check_both_ways(&tx, &utxo, h);
            assert!(satisfied.is_empty(), "{satisfied:?}");
        }

        #[test]
        fn vote_by_reference_native_script() {
            let script = pubkey_script();
            let h = hash_of(&script);
            let utxo = utxo_with_ref(&script);
            let mut tx = make_simple_tx(txin(FUND_ID), 9_800_000, 200_000);
            tx.body.reference_inputs.push(txin(REF_ID));
            let mut votes = BTreeMap::new();
            votes.insert(
                GovActionId {
                    transaction_id: Hash32::from_bytes([0xB0; 32]),
                    action_index: 0,
                },
                VotingProcedure {
                    vote: Vote::Yes,
                    anchor: None,
                },
            );
            tx.body
                .voting_procedures
                .insert(Voter::DRep(Credential::Script(h)), votes);
            check_both_ways(&tx, &utxo, h);
        }

        #[test]
        fn constitutional_committee_vote_by_reference_native_script() {
            let script = pubkey_script();
            let h = hash_of(&script);
            let utxo = utxo_with_ref(&script);
            let mut tx = make_simple_tx(txin(FUND_ID), 9_800_000, 200_000);
            tx.body.reference_inputs.push(txin(REF_ID));
            let mut votes = BTreeMap::new();
            votes.insert(
                GovActionId {
                    transaction_id: Hash32::from_bytes([0xB1; 32]),
                    action_index: 0,
                },
                VotingProcedure {
                    vote: Vote::No,
                    anchor: None,
                },
            );
            tx.body
                .voting_procedures
                .insert(Voter::ConstitutionalCommittee(Credential::Script(h)), votes);
            check_both_ways(&tx, &utxo, h);
        }

        #[test]
        fn proposal_guardrail_by_reference_native_script() {
            let script = pubkey_script();
            let h = hash_of(&script);
            let utxo = utxo_with_ref(&script);
            let deposit = ProtocolParameters::mainnet_defaults().gov_action_deposit;
            let mut tx = make_simple_tx(txin(FUND_ID), 9_800_000, 200_000);
            tx.body.reference_inputs.push(txin(REF_ID));
            tx.body.proposal_procedures.push(ProposalProcedure {
                deposit,
                return_addr: make_reward_account_vkey(Hash28::from_bytes([0x11; 28])),
                gov_action: GovAction::ParameterChange {
                    prev_action_id: None,
                    protocol_param_update: Box::new(ProtocolParamUpdate::default()),
                    policy_hash: Some(h),
                },
                anchor: Anchor {
                    url: "https://example.com".to_string(),
                    data_hash: Hash32::from_bytes([0xD0; 32]),
                },
            });
            check_both_ways(&tx, &utxo, h);
        }

        /// The vote and proposal purposes are checked by two rules: the
        /// missing-script legs of Rule 9b (#1288) and Rule 13's native
        /// evaluation. Haskell's two are disjoint by construction:
        /// `babbageMissingScripts` reports needed \ provided
        /// (`Babbage/Rules/Utxow.hs:200-208`), and `validateFailedBabbageScripts`
        /// evaluates provided ∩ needed (`Utxow.hs:211-229`). So an unprovided
        /// script is `MissingScriptWitnessesUTXOW` only, and a provided failing
        /// one is `ScriptWitnessNotValidatingUTXOW` only. Both rules must use the
        /// SAME provided set, including the Dijkstra sub-tx rules: a sub-tx
        /// native reference script counts, and so does a sub-tx witness script
        /// (#1289).
        #[test]
        fn vote_and_proposal_scripts_are_missing_xor_failing() {
            #[derive(Clone, Copy, Debug)]
            enum Purpose {
                DRepVote,
                CcVote,
                Guardrail,
            }
            #[derive(Clone, Copy, Debug, PartialEq)]
            enum Source {
                NotProvided,
                Witness,
                Reference,
                SubTxReference,
                SubTxWitness,
            }
            let script = pubkey_script();
            let h = hash_of(&script);
            let hex = h.to_hex();
            for purpose in [Purpose::DRepVote, Purpose::CcVote, Purpose::Guardrail] {
                for source in [
                    Source::NotProvided,
                    Source::Witness,
                    Source::Reference,
                    Source::SubTxReference,
                    Source::SubTxWitness,
                ] {
                    let utxo = utxo_with_ref(&script);
                    let mut tx = make_simple_tx(txin(FUND_ID), 9_800_000, 200_000);
                    if matches!(source, Source::SubTxReference | Source::SubTxWitness) {
                        tx.era = dugite_primitives::era::Era::Dijkstra;
                    }
                    match source {
                        Source::NotProvided => {}
                        Source::Witness => tx.witness_set.native_scripts.push(script.clone()),
                        Source::Reference => tx.body.reference_inputs.push(txin(REF_ID)),
                        Source::SubTxReference => tx.body.sub_transactions.push(SubTransaction {
                            tx_id: Hash32::from_bytes([0x6A; 32]),
                            reference_inputs: vec![txin(REF_ID)],
                            ..Default::default()
                        }),
                        Source::SubTxWitness => tx.body.sub_transactions.push(SubTransaction {
                            tx_id: Hash32::from_bytes([0x6B; 32]),
                            witness_set: TransactionWitnessSet {
                                native_scripts: vec![script.clone()],
                                ..Default::default()
                            },
                            ..Default::default()
                        }),
                    }
                    let action = GovActionId {
                        transaction_id: Hash32::from_bytes([0xB2; 32]),
                        action_index: 0,
                    };
                    let ballot = VotingProcedure {
                        vote: Vote::Yes,
                        anchor: None,
                    };
                    match purpose {
                        Purpose::DRepVote | Purpose::CcVote => {
                            let voter = if matches!(purpose, Purpose::DRepVote) {
                                Voter::DRep(Credential::Script(h))
                            } else {
                                Voter::ConstitutionalCommittee(Credential::Script(h))
                            };
                            tx.body
                                .voting_procedures
                                .insert(voter, BTreeMap::from([(action, ballot)]));
                        }
                        Purpose::Guardrail => {
                            tx.body.proposal_procedures.push(ProposalProcedure {
                                deposit: ProtocolParameters::mainnet_defaults().gov_action_deposit,
                                return_addr: make_reward_account_vkey(Hash28::from_bytes(
                                    [0x11; 28],
                                )),
                                gov_action: GovAction::ParameterChange {
                                    prev_action_id: None,
                                    protocol_param_update: Box::new(ProtocolParamUpdate::default()),
                                    policy_hash: Some(h),
                                },
                                anchor: Anchor {
                                    url: "https://example.com".to_string(),
                                    data_hash: Hash32::from_bytes([0xD0; 32]),
                                },
                            });
                        }
                    }
                    let counts = !matches!(source, Source::NotProvided);
                    for signed in [false, true] {
                        let mut tx = tx.clone();
                        if signed {
                            sign_with_native_key(&mut tx);
                        }
                        let errors = validate(&tx, &utxo);
                        let missing = errors
                            .iter()
                            .filter(|e| {
                                matches!(e, ValidationError::MissingScriptWitness(x) if *x == hex)
                            })
                            .count();
                        let failed = native_failures(&errors);
                        let ctx = format!("{purpose:?} {source:?} signed={signed}: {errors:?}");
                        if counts {
                            assert_eq!(missing, 0, "provided must not be missing: {ctx}");
                            let want: Vec<Vec<String>> = if signed {
                                vec![]
                            } else {
                                vec![vec![hex.clone()]]
                            };
                            assert_eq!(failed, want, "{ctx}");
                        } else {
                            assert_eq!(missing, 1, "unprovided must be missing once: {ctx}");
                            assert!(failed.is_empty(), "unprovided must not be evaluated: {ctx}");
                        }
                    }
                }
            }
        }

        /// Dijkstra: a `RequireGuard` reference script is evaluated against
        /// the tx's DECLARED guards (`validateDijkstraNativeScript`,
        /// `eras/dijkstra/impl/src/Cardano/Ledger/Dijkstra/Tx.hs:327-337`).
        #[test]
        fn dijkstra_require_guard_reference_script_uses_declared_guards() {
            let guard = Credential::VerificationKey(Hash28::from_bytes([0x42; 28]));
            let script = NativeScript::RequireGuard(guard.clone());
            let h = hash_of(&script);
            let utxo = utxo_with_ref(&script);
            let asset = AssetName(b"Token".to_vec());
            let mut tx = make_simple_tx(txin(FUND_ID), 9_800_000, 200_000);
            tx.era = dugite_primitives::era::Era::Dijkstra;
            tx.body.reference_inputs.push(txin(REF_ID));
            tx.body.mint.entry(h).or_default().insert(asset.clone(), 1);
            tx.body.outputs[0]
                .value
                .multi_asset
                .entry(h)
                .or_default()
                .insert(asset, 1);
            let errors = validate(&tx, &utxo);
            assert_eq!(
                native_failures(&errors),
                vec![vec![h.to_hex()]],
                "{errors:?}"
            );
            tx.body.guards.push(guard);
            let errors = validate(&tx, &utxo);
            assert!(native_failures(&errors).is_empty(), "{errors:?}");
        }

        /// A timelock reference script is evaluated against the tx's OWN
        /// validity interval: `RequireTimeStart 50` passes iff the tx's
        /// `invalid_before` is set and >= 50.
        #[test]
        fn timelock_reference_script_uses_the_validity_interval() {
            let script = NativeScript::InvalidBefore(SlotNo(50));
            let h = hash_of(&script);
            let mut utxo = utxo_with_ref(&script);
            let locked = txin([0x05; 32]);
            utxo.insert(locked.clone(), script_locked_out(h, 10_000_000));
            let mut tx = make_simple_tx(locked, 9_800_000, 200_000);
            tx.body.reference_inputs.push(txin(REF_ID));
            // No lower bound: `SNothing` evaluates to False.
            let errors = validate(&tx, &utxo);
            assert_eq!(
                native_failures(&errors),
                vec![vec![h.to_hex()]],
                "{errors:?}"
            );
            // Lower bound 60 >= lock 50 (and <= current slot 100): satisfied.
            tx.body.validity_interval_start = Some(SlotNo(60));
            let errors = validate(&tx, &utxo);
            assert!(errors.is_empty(), "{errors:?}");
        }

        /// A reference script on a SPENDING input is provided too (the
        /// `inputsTxBodyL` half of `getBabbageScriptsProvided`'s union).
        #[test]
        fn reference_script_on_a_spending_input_is_evaluated() {
            let script = pubkey_script();
            let h = hash_of(&script);
            let mut utxo = UtxoSet::new();
            // The funding input itself carries the minting policy.
            utxo.insert(
                txin(FUND_ID),
                byron_out(10_000_000, Some(ScriptRef::native(script.clone()))),
            );
            let asset = AssetName(b"Token".to_vec());
            let mut tx = make_simple_tx(txin(FUND_ID), 9_800_000, 200_000);
            tx.body.mint.entry(h).or_default().insert(asset.clone(), 1);
            tx.body.outputs[0]
                .value
                .multi_asset
                .entry(h)
                .or_default()
                .insert(asset, 1);
            let satisfied = check_both_ways(&tx, &utxo, h);
            assert!(satisfied.is_empty(), "{satisfied:?}");
        }

        /// The same script both in the witness set AND by reference: Haskell's
        /// `Map.union` keys by hash, so it is evaluated ONCE (one hash, one
        /// error). The witness copy is extraneous (`babbageMissingScripts`:
        /// `extra = sReceived \ (sNeeded \ sRefs)`), and stays so when signed.
        #[test]
        fn same_script_in_witness_set_and_by_reference() {
            let script = pubkey_script();
            let h = hash_of(&script);
            let mut utxo = utxo_with_ref(&script);
            let locked = txin([0x05; 32]);
            utxo.insert(locked.clone(), script_locked_out(h, 10_000_000));
            let mut tx = make_simple_tx(locked, 9_800_000, 200_000);
            tx.body.reference_inputs.push(txin(REF_ID));
            tx.witness_set.native_scripts.push(script);
            let satisfied = check_both_ways(&tx, &utxo, h);
            assert_eq!(satisfied.len(), 1, "{satisfied:?}");
            assert!(
                matches!(&satisfied[0], ValidationError::ExtraneousScriptWitness { hashes }
                    if *hashes == vec![h.to_hex()]),
                "{satisfied:?}"
            );
        }

        /// A BOOTSTRAP witness never satisfies `ScriptPubkey`. `validateTimelock`
        /// (`eras/allegra/impl/src/Cardano/Ledger/Allegra/Tx.hs:104-109`) signs
        /// with `Set.map witVKeyHash (tx ^. witsTxL . addrTxWitsL)`, the vkey
        /// witnesses only. The vkey-hash REQUIREMENT set (`keyHashWitnessesTxWits`)
        /// does include bootstrap witnesses (#1268); this pins that the two sets
        /// stay distinct, for both hashes a bootstrap witness could be confused
        /// with: `blake2b_224` of its public key, and its Byron address root.
        #[test]
        fn bootstrap_witness_is_not_a_native_script_signer() {
            let sk = native_key();
            let vk = sk.verification_key().to_bytes().to_vec();
            let chain_code = vec![0u8; 32];
            let attributes = vec![0xa0]; // empty attribute map
            let mut xpub = vk.clone();
            xpub.extend_from_slice(&chain_code);
            let root = Hash28::from_bytes(
                super::super::super::phase1::compute_bootstrap_root(&xpub, &attributes)
                    .expect("bootstrap root"),
            );
            let bootstrap_for = |tx: &Transaction| BootstrapWitness {
                vkey: vk.clone(),
                signature: sk.sign(tx.hash.as_bytes()),
                chain_code: chain_code.clone(),
                attributes: attributes.clone(),
            };

            // (a) `ScriptPubkey(blake2b_224(vk))` by REFERENCE, only a bootstrap
            //     witness for vk: the script fails.
            let script = pubkey_script();
            let h = hash_of(&script);
            let mut utxo = utxo_with_ref(&script);
            let locked = txin([0x05; 32]);
            utxo.insert(locked.clone(), script_locked_out(h, 10_000_000));
            let mut tx = make_simple_tx(locked.clone(), 9_800_000, 200_000);
            tx.body.reference_inputs.push(txin(REF_ID));
            let bw = bootstrap_for(&tx);
            tx.witness_set.bootstrap_witnesses.push(bw);
            let errors = validate(&tx, &utxo);
            assert_eq!(
                native_failures(&errors),
                vec![vec![h.to_hex()]],
                "a bootstrap witness must not sign a native script: {errors:?}"
            );
            // Control: the same key as a VKEY witness satisfies it.
            sign_with_native_key(&mut tx);
            assert!(native_failures(&validate(&tx, &utxo)).is_empty());

            // (b) `ScriptPubkey(bootstrap root)` in the WITNESS SET, only that
            //     bootstrap witness: the script fails too.
            let root_script = NativeScript::ScriptPubkey(root.to_hash32_padded());
            let hr = hash_of(&root_script);
            let mut utxo = utxo_with_ref(&pubkey_script());
            utxo.insert(locked.clone(), script_locked_out(hr, 10_000_000));
            let mut tx = make_simple_tx(locked, 9_800_000, 200_000);
            tx.witness_set.native_scripts.push(root_script);
            let bw = bootstrap_for(&tx);
            tx.witness_set.bootstrap_witnesses.push(bw);
            let errors = validate(&tx, &utxo);
            assert_eq!(
                native_failures(&errors),
                vec![vec![hr.to_hex()]],
                "a bootstrap address root must not sign a native script: {errors:?}"
            );
        }

        /// CBOR for a Dijkstra top-level tx spending `locked` (output `coin_out`,
        /// fee `fee`) with ONE sub-transaction (no outputs; it spends
        /// `sub_input` if given) whose witness set carries the native script
        /// given as raw bytes in `script_cbor`, as a plain array or, with
        /// `tagged`, as a tag-258 set.
        fn dijkstra_tx_with_sub_witness_script(
            locked: [u8; 32],
            sub_input: Option<[u8; 32]>,
            coin_out: u32,
            fee: u32,
            script_cbor: &[u8],
            tagged: bool,
        ) -> Vec<u8> {
            let mut c = vec![0x83]; // [body, wits, aux]
            c.extend([0xa4, 0x00, 0xd9, 0x01, 0x02, 0x81, 0x82, 0x58, 0x20]);
            c.extend(locked);
            c.push(0x00);
            c.extend([0x01, 0x81, 0xa2, 0x00, 0x58, 0x1d, 0x61]);
            c.extend([0x11; 28]);
            c.push(0x01);
            c.push(0x1a);
            c.extend(coin_out.to_be_bytes());
            c.push(0x02);
            c.push(0x1a);
            c.extend(fee.to_be_bytes());
            c.push(0x17); // key 23: [sub]
                          // sub-tx = [ {0: inputs, 1: []}, {1: [script]}, null ]
            c.extend([0x81, 0x83, 0xa2, 0x00]);
            match sub_input {
                Some(id) => {
                    c.extend([0x81, 0x82, 0x58, 0x20]);
                    c.extend(id);
                    c.push(0x00);
                }
                None => c.push(0x80),
            }
            c.extend([0x01, 0x80]);
            c.extend([0xa1, 0x01]);
            if tagged {
                c.extend([0xd9, 0x01, 0x02]);
            }
            c.push(0x81);
            c.extend(script_cbor);
            c.push(0xf6);
            c.push(0xa0); // top-level witness set: {}
            c.push(0xf6); // aux: null
            c
        }

        /// #1289, the real consumer: a Dijkstra transaction DECODED from wire bytes
        /// and run through `validate_transaction`. A sub-tx witness native script
        /// provides the hash of its ORIGINAL bytes, as Haskell's `hashScript`
        /// (`Core.hs:615-619`, cardano-ledger 95b369053fd3) does over the
        /// `MemoBytes`. The canonical `[1, []]` (`82 01 80`) provides the hash
        /// that locks the input; the same script as an indefinite list
        /// (`9f 01 80 ff`) provides a different hash and does not. Before the
        /// fix the second case was hashed over a re-encode, found the canonical
        /// hash, and was accepted.
        #[test]
        fn dijkstra_sub_tx_witness_native_script_hashes_over_original_bytes() {
            let script = NativeScript::ScriptAll(vec![]);
            let h = hash_of(&script);
            let locked = [0x05; 32];
            let mut utxo = UtxoSet::new();
            utxo.insert(txin(locked), script_locked_out(h, 10_000_000));
            let decode = |script_cbor: &[u8]| {
                dugite_serialization::decode_transaction_for_era(
                    dugite_primitives::era::Era::Dijkstra,
                    &dijkstra_tx_with_sub_witness_script(
                        locked,
                        None,
                        9_000_000,
                        1_000_000,
                        script_cbor,
                        false,
                    ),
                )
                .expect("a well-formed Dijkstra tx must decode")
            };
            let missing = |errors: &[ValidationError]| {
                errors.iter().any(
                    |e| matches!(e, ValidationError::MissingScriptWitness(x) if *x == h.to_hex()),
                )
            };

            // Canonical encoding: provides H, evaluates (always true), accepted.
            let canonical = decode(&[0x82, 0x01, 0x80]);
            assert!(canonical.body.sub_transactions[0]
                .raw_witness_cbor
                .is_some());
            let errors = validate(&canonical, &utxo);
            assert!(
                !missing(&errors) && native_failures(&errors).is_empty(),
                "the canonical sub-tx witness script must provide its hash: {errors:?}"
            );

            // Indefinite encoding of the SAME script: a different original-bytes
            // hash, so H is not provided.
            let indefinite = decode(&[0x9f, 0x01, 0x80, 0xff]);
            assert_eq!(
                indefinite.body.sub_transactions[0]
                    .witness_set
                    .native_scripts,
                vec![script.clone()],
                "both encodings decode to the same script"
            );
            let errors = validate(&indefinite, &utxo);
            assert!(
                missing(&errors),
                "a non-canonical sub-tx witness script must NOT provide the canonical hash: {errors:?}"
            );
            // The non-canonical script is also unneeded, hence extraneous.
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::ExtraneousScriptWitness { .. })),
                "{errors:?}"
            );

            // Its OWN original-bytes hash is what it provides: lock an input by
            // that hash and the indefinite script satisfies it.
            let h_indef = crate::validation::scripts::native_script_hash(
                &script,
                Some(&[0x9f, 0x01, 0x80, 0xff]),
            );
            assert_ne!(h_indef, h);
            let mut utxo2 = UtxoSet::new();
            utxo2.insert(txin(locked), script_locked_out(h_indef, 10_000_000));
            let errors = validate(&indefinite, &utxo2);
            assert!(
                !errors.iter().any(|e| matches!(
                    e,
                    ValidationError::MissingScriptWitness(x) if *x == h_indef.to_hex()
                )),
                "the script provides the hash of its own original bytes: {errors:?}"
            );
        }

        /// #1289, wire level: a need ONLY a sub-transaction has (it spends the
        /// script-locked input) is met by a canonical sub-tx witness script, and
        /// NOT by the same script in a non-canonical form. Both with the witness
        /// key 1 as a plain array and as a tag-258 set.
        #[test]
        fn dijkstra_sub_tx_only_need_requires_canonical_witness_script() {
            let script = NativeScript::ScriptAll(vec![]);
            let h = hash_of(&script);
            let sub_locked = [0x09; 32];
            let mut utxo = utxo_with_ref(&pubkey_script());
            utxo.insert(txin(sub_locked), script_locked_out(h, 5_000_000));
            let missing = |errors: &[ValidationError]| {
                errors.iter().any(
                    |e| matches!(e, ValidationError::MissingScriptWitness(x) if *x == h.to_hex()),
                )
            };
            for tagged in [false, true] {
                for (cbor, canonical) in [
                    (&[0x82, 0x01, 0x80][..], true),
                    (&[0x9f, 0x01, 0x80, 0xff][..], false),
                ] {
                    let tx = dugite_serialization::decode_transaction_for_era(
                        dugite_primitives::era::Era::Dijkstra,
                        &dijkstra_tx_with_sub_witness_script(
                            FUND_ID,
                            Some(sub_locked),
                            9_000_000,
                            1_000_000,
                            cbor,
                            tagged,
                        ),
                    )
                    .expect("a well-formed Dijkstra tx must decode");
                    let errors = validate(&tx, &utxo);
                    assert_eq!(
                        missing(&errors),
                        !canonical,
                        "tagged={tagged} canonical={canonical}: {errors:?}"
                    );
                }
            }
        }

        /// #1289: a sub-tx whose kept raw witness CBOR disagrees with its
        /// decoded native scripts is rejected, never hashed over a re-encode.
        #[test]
        fn dijkstra_sub_tx_inconsistent_raw_witness_cbor_is_rejected() {
            let script = NativeScript::ScriptAll(vec![]);
            let h = hash_of(&script);
            let locked = [0x05; 32];
            let mut utxo = UtxoSet::new();
            utxo.insert(txin(locked), script_locked_out(h, 10_000_000));
            let mut tx = dugite_serialization::decode_transaction_for_era(
                dugite_primitives::era::Era::Dijkstra,
                &dijkstra_tx_with_sub_witness_script(
                    locked,
                    None,
                    9_000_000,
                    1_000_000,
                    &[0x82, 0x01, 0x80],
                    false,
                ),
            )
            .expect("decodes");
            let errors = validate(&tx, &utxo);
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::MissingScriptWitness(_))),
                "control: {errors:?}"
            );
            tx.body.sub_transactions[0].raw_witness_cbor = Some(vec![0xa0]);
            let errors = validate(&tx, &utxo);
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::MissingRawCbor)),
                "{errors:?}"
            );
            assert!(
                errors.iter().any(
                    |e| matches!(e, ValidationError::MissingScriptWitness(x) if *x == h.to_hex())
                ),
                "no re-encode fallback: {errors:?}"
            );
        }

        /// A top-level native script witness whose original bytes are missing is
        /// refused and provides no hash: the re-encode would have been the hash that
        /// locks the input. Neither the tag `is_valid = false` nor wire bytes kept
        /// for the body alone change that. A transaction built in memory has no wire
        /// bytes at all, and its script is hashed over its encoding.
        #[test]
        fn native_witness_without_its_original_bytes_is_refused() {
            let script = NativeScript::ScriptAll(vec![]);
            let h = hash_of(&script);
            let locked = txin([0x05; 32]);
            let mut utxo = UtxoSet::new();
            utxo.insert(locked.clone(), script_locked_out(h, 10_000_000));
            let mut tx = make_simple_tx(locked, 9_800_000, 200_000);
            tx.witness_set.native_scripts.push(script);
            let verdict = |tx: &Transaction| {
                let errors = validate(tx, &utxo);
                (
                    errors
                        .iter()
                        .any(|e| matches!(e, ValidationError::MissingRawCbor)),
                    errors.iter().any(|e| {
                        matches!(e, ValidationError::MissingScriptWitness(x) if *x == h.to_hex())
                    }),
                )
            };
            assert_eq!(verdict(&tx), (false, false), "built in memory");
            tx.raw_witness_cbor = Some(vec![0xa1, 0x01, 0x81, 0x82, 0x01, 0x80]);
            assert_eq!(verdict(&tx), (false, false), "with its original bytes");
            let other_form = vec![0xa1, 0x01, 0x81, 0x9f, 0x01, 0x80, 0xff];
            tx.raw_witness_cbor = Some(other_form);
            assert_eq!(verdict(&tx), (false, true), "with bytes of another hash");

            for (what, raw) in [
                ("no script in the bytes", vec![0xa0]),
                (
                    "two scripts in the bytes",
                    vec![0xa1, 0x01, 0x82, 0x82, 0x01, 0x80, 0x82, 0x01, 0x80],
                ),
                ("cut off", vec![0xa1, 0x01, 0x81, 0x82]),
            ] {
                for is_valid in [true, false] {
                    tx.is_valid = is_valid;
                    tx.raw_witness_cbor = Some(raw.clone());
                    assert_eq!(verdict(&tx), (true, true), "{what}, is_valid {is_valid}");
                }
            }
            tx.is_valid = true;
            tx.raw_witness_cbor = None;
            tx.raw_body_cbor = Some(vec![0xa0]);
            assert_eq!(verdict(&tx), (true, true), "only the body's bytes");
        }

        /// A sub-tx witness native script counts at the top level again (#1289,
        /// with #1286), evaluated against the TOP-level signers: unsigned it
        /// fails `NativeScriptFailed`, signed by K it is accepted. An in-memory
        /// sub-tx (no raw witness CBOR) hashes over a re-encode.
        #[test]
        fn dijkstra_top_level_script_provided_by_a_sub_transaction() {
            let script = pubkey_script();
            let h = hash_of(&script);
            let mut utxo = UtxoSet::new();
            let locked = txin([0x05; 32]);
            utxo.insert(locked.clone(), script_locked_out(h, 10_000_000));
            let mut tx = make_simple_tx(locked, 9_800_000, 200_000);
            tx.era = dugite_primitives::era::Era::Dijkstra;
            tx.body.sub_transactions.push(SubTransaction {
                tx_id: Hash32::from_bytes([0x5B; 32]),
                witness_set: TransactionWitnessSet {
                    native_scripts: vec![script],
                    ..Default::default()
                },
                ..Default::default()
            });
            let errors = validate(&tx, &utxo);
            assert_eq!(
                native_failures(&errors),
                vec![vec![h.to_hex()]],
                "{errors:?}"
            );
            assert!(
                !errors
                    .iter()
                    .any(|e| matches!(e, ValidationError::MissingScriptWitness(_))),
                "a sub-tx witness script must count: {errors:?}"
            );
            sign_with_native_key(&mut tx);
            let errors = validate(&tx, &utxo);
            assert!(errors.is_empty(), "{errors:?}");
        }

        /// `validateBatchCollateral` (`Dijkstra/Rules/Utxo.hs:258-275`): a redeemer in ANY
        /// transaction of the batch asks for the top level's collateral. A sub-transaction
        /// without one does not.
        #[test]
        fn dijkstra_a_sub_transactions_redeemer_asks_for_collateral() {
            let collateral_failures = |redeemers: Vec<Redeemer>, collateral: bool| {
                let (mut utxo, input) = make_simple_utxo_set();
                let pledged = txin([0x06; 32]);
                let paid = utxo.lookup(&input).expect("the simple input");
                utxo.insert(pledged.clone(), paid);
                let mut tx = make_simple_tx(input, 9_800_000, 200_000);
                tx.era = dugite_primitives::era::Era::Dijkstra;
                if collateral {
                    tx.body.collateral = vec![pledged];
                }
                tx.body.sub_transactions.push(SubTransaction {
                    tx_id: Hash32::from_bytes([0x5B; 32]),
                    witness_set: TransactionWitnessSet {
                        redeemers,
                        ..Default::default()
                    },
                    ..Default::default()
                });
                let mut errors = validate(&tx, &utxo);
                errors.retain(|e| {
                    matches!(
                        e,
                        ValidationError::NoCollateralInputs
                            | ValidationError::InsufficientCollateral { .. }
                    )
                });
                errors
            };
            let redeemer = || {
                vec![Redeemer {
                    tag: RedeemerTag::Spend,
                    index: 0,
                    data: PlutusData::Integer(num_bigint::BigInt::from(0i64)),
                    ex_units: ExUnits { mem: 1, steps: 1 },
                }]
            };
            let refused = collateral_failures(redeemer(), false);
            assert!(
                matches!(
                    refused[..],
                    [
                        ValidationError::InsufficientCollateral { .. },
                        ValidationError::NoCollateralInputs
                    ]
                ),
                "{refused:?}"
            );
            let paid = collateral_failures(redeemer(), true);
            assert!(paid.is_empty(), "{paid:?}");
            let none = collateral_failures(vec![], false);
            assert!(none.is_empty(), "{none:?}");
        }

        /// The two other sub-tx sources of a native script: a reference script
        /// on a sub-tx's REFERENCE input, and on a sub-tx's SPENDING input
        /// (`getDijkstraScriptsProvided`, `Dijkstra/UTxO.hs:153-172`). Either
        /// one provides a top-level needed script.
        #[test]
        fn dijkstra_top_level_script_by_sub_transaction_reference() {
            for via_spend in [false, true] {
                let script = pubkey_script();
                let h = hash_of(&script);
                let mut utxo = utxo_with_ref(&script);
                let locked = txin([0x05; 32]);
                utxo.insert(locked.clone(), script_locked_out(h, 10_000_000));
                let mut tx = make_simple_tx(locked, 9_800_000, 200_000);
                tx.era = dugite_primitives::era::Era::Dijkstra;
                let mut sub = SubTransaction {
                    tx_id: Hash32::from_bytes([0x5C; 32]),
                    ..Default::default()
                };
                if via_spend {
                    sub.inputs.push(txin(REF_ID));
                    // Dijkstra balances the whole batch (`Dijkstra/Rules/Utxo.hs:
                    // 321-341`): the spent reference-script output's lovelace
                    // must be produced again somewhere in it (#1507).
                    let mut back = utxo.lookup(&txin(REF_ID)).expect("ref utxo").clone();
                    back.script_ref = None;
                    back.raw_cbor = None;
                    sub.outputs.push(back);
                } else {
                    sub.reference_inputs.push(txin(REF_ID));
                }
                tx.body.sub_transactions.push(sub);
                let errors = validate(&tx, &utxo);
                assert_eq!(
                    native_failures(&errors),
                    vec![vec![h.to_hex()]],
                    "via_spend={via_spend}: {errors:?}"
                );
                assert!(
                    !errors
                        .iter()
                        .any(|e| matches!(e, ValidationError::MissingScriptWitness(_))),
                    "via_spend={via_spend}: the sub-tx's reference script must count: {errors:?}"
                );
                sign_with_native_key(&mut tx);
                let errors = validate(&tx, &utxo);
                assert!(errors.is_empty(), "via_spend={via_spend}: {errors:?}");
            }
        }

        /// A sub-transaction's Plutus script counts as provided at the top level, which then
        /// needs a redeemer to run it (cardano-ledger 12.0.1 `Dijkstra/Rules/Utxow.hs:241-338`):
        /// with none, that is the failure, and not a missing script.
        #[test]
        fn dijkstra_sub_transaction_plutus_script_wants_a_redeemer() {
            let plutus: Vec<u8> = vec![0x01, 0x00, 0x00, 0x33, 0x22, 0x22, 0x20, 0x05];
            let hp = compute_script_ref_hash(&ScriptRef::PlutusV3(plutus.clone()));
            for via_reference in [false, true] {
                let mut utxo = UtxoSet::new();
                utxo.insert(
                    txin(REF_ID),
                    byron_out(2_000_000, Some(ScriptRef::PlutusV3(plutus.clone()))),
                );
                let locked = txin([0x05; 32]);
                utxo.insert(locked.clone(), script_locked_out(hp, 10_000_000));
                let mut tx = make_simple_tx(locked, 9_800_000, 200_000);
                tx.era = dugite_primitives::era::Era::Dijkstra;
                let mut sub = SubTransaction {
                    tx_id: Hash32::from_bytes([0x5D; 32]),
                    ..Default::default()
                };
                if via_reference {
                    sub.reference_inputs.push(txin(REF_ID));
                } else {
                    sub.witness_set.plutus_v3_scripts.push(plutus.clone());
                }
                tx.body.sub_transactions.push(sub);
                let errors = validate(&tx, &utxo);
                assert!(
                    matches!(errors[..], [ValidationError::MissingSpendRedeemer { .. }]),
                    "via_reference={via_reference}: {errors:?}"
                );
            }
        }

        /// #1286: every purpose a SUB-transaction can need a script for is
        /// checked against what the whole transaction provides. Haskell's
        /// `dijkstraUtxowTransition` unions every level's needs and every
        /// level's witness and reference scripts into one
        /// `babbageMissingScripts` call (`eras/dijkstra/impl/src/Cardano/
        /// Ledger/Dijkstra/Rules/Utxow.hs:241-266`, cardano-ledger a88b60bd);
        /// the purposes are `getDijkstraScriptsNeeded` (`Dijkstra/UTxO.hs:
        /// 171-181`): spending, rewarding, certifying, minting, voting,
        /// proposing and guarding. Unsupplied: one MissingScriptWitness naming
        /// the hash. Supplied by the sub-tx's witness set: none.
        #[test]
        fn dijkstra_sub_transaction_needs_are_checked_for_every_purpose() {
            #[derive(Clone, Copy, Debug)]
            enum Purpose {
                Spend,
                Withdraw,
                Certify,
                Mint,
                DRepVote,
                Guardrail,
                Guard,
            }
            let script = NativeScript::ScriptAll(vec![]);
            let h = hash_of(&script);
            let hex = h.to_hex();
            for purpose in [
                Purpose::Spend,
                Purpose::Withdraw,
                Purpose::Certify,
                Purpose::Mint,
                Purpose::DRepVote,
                Purpose::Guardrail,
                Purpose::Guard,
            ] {
                for supplied in [false, true] {
                    let mut utxo = utxo_with_ref(&pubkey_script());
                    let locked = txin([0x09; 32]);
                    utxo.insert(locked.clone(), script_locked_out(h, 5_000_000));
                    let mut tx = make_simple_tx(txin(FUND_ID), 9_800_000, 200_000);
                    tx.era = dugite_primitives::era::Era::Dijkstra;
                    let mut sub = SubTransaction {
                        tx_id: Hash32::from_bytes([0x6E; 32]),
                        ..Default::default()
                    };
                    match purpose {
                        Purpose::Spend => sub.inputs.push(locked),
                        Purpose::Withdraw => {
                            sub.withdrawals
                                .insert(make_reward_account_script(h), Lovelace(0));
                        }
                        Purpose::Certify => sub
                            .certificates
                            .push(Certificate::StakeDeregistration(Credential::Script(h))),
                        Purpose::Mint => {
                            sub.mint
                                .entry(h)
                                .or_default()
                                .insert(AssetName(b"T".to_vec()), 1);
                        }
                        Purpose::DRepVote => {
                            sub.voting_procedures.insert(
                                Voter::DRep(Credential::Script(h)),
                                BTreeMap::from([(
                                    GovActionId {
                                        transaction_id: Hash32::from_bytes([0xB3; 32]),
                                        action_index: 0,
                                    },
                                    VotingProcedure {
                                        vote: Vote::Yes,
                                        anchor: None,
                                    },
                                )]),
                            );
                        }
                        Purpose::Guardrail => sub.proposal_procedures.push(ProposalProcedure {
                            deposit: ProtocolParameters::mainnet_defaults().gov_action_deposit,
                            return_addr: make_reward_account_vkey(Hash28::from_bytes([0x11; 28])),
                            gov_action: GovAction::ParameterChange {
                                prev_action_id: None,
                                protocol_param_update: Box::new(ProtocolParamUpdate::default()),
                                policy_hash: Some(h),
                            },
                            anchor: Anchor {
                                url: "https://example.com".to_string(),
                                data_hash: Hash32::from_bytes([0xD0; 32]),
                            },
                        }),
                        Purpose::Guard => sub.guards.push(Credential::Script(h)),
                    }
                    if supplied {
                        sub.witness_set.native_scripts.push(script.clone());
                    }
                    tx.body.sub_transactions.push(sub);
                    let errors = validate(&tx, &utxo);
                    let missing = errors
                        .iter()
                        .filter(
                            |e| matches!(e, ValidationError::MissingScriptWitness(x) if *x == hex),
                        )
                        .count();
                    let extraneous = errors
                        .iter()
                        .any(|e| matches!(e, ValidationError::ExtraneousScriptWitness { .. }));
                    let ctx = format!("{purpose:?} supplied={supplied}: {errors:?}");
                    assert_eq!(missing, usize::from(!supplied), "{ctx}");
                    assert!(
                        !extraneous,
                        "a needed sub-tx script is not extraneous: {ctx}"
                    );
                }
            }
        }

        /// A policy the top level mints under and a sub-transaction too is missing once; one
        /// only the sub-transaction mints under is missing beside it. A sub-transaction's
        /// native script provides the top level's policy as well
        /// (`Dijkstra/Rules/Utxow.hs:241-277`, cardano-ledger 8af7a3a915).
        #[test]
        fn dijkstra_missing_minting_policies_are_one_set_over_all_levels() {
            let script = NativeScript::ScriptAll(vec![]);
            let shared = hash_of(&script);
            let sub_only = Hash28::from_bytes([0x5B; 28]);
            for supplied in [false, true] {
                let utxo = utxo_with_ref(&pubkey_script());
                let mut tx = make_simple_tx(txin(FUND_ID), 9_800_000, 200_000);
                tx.era = dugite_primitives::era::Era::Dijkstra;
                let mut sub = SubTransaction {
                    tx_id: Hash32::from_bytes([0x6D; 32]),
                    ..Default::default()
                };
                let one = BTreeMap::from([(AssetName(b"T".to_vec()), 1)]);
                tx.body.mint.insert(shared, one.clone());
                sub.mint.insert(shared, one.clone());
                sub.mint.insert(sub_only, one);
                if supplied {
                    sub.witness_set.native_scripts.push(script.clone());
                }
                tx.body.sub_transactions.push(sub);
                let errors = validate(&tx, &utxo);
                let mut missing = missing_scripts(&errors);
                missing.sort();
                let mut want = vec![sub_only];
                if !supplied {
                    want.push(shared);
                }
                want.sort();
                assert_eq!(missing, want, "supplied={supplied}: {errors:?}");
            }
        }

        /// #1286 control: before Dijkstra a hand-built transaction's
        /// sub-transactions need nothing and provide nothing, so an
        /// unsupplied sub-tx need raises no error.
        #[test]
        fn sub_transaction_needs_are_not_checked_before_dijkstra() {
            let h = hash_of(&NativeScript::ScriptAll(vec![]));
            let mut utxo = utxo_with_ref(&pubkey_script());
            let locked = txin([0x09; 32]);
            utxo.insert(locked.clone(), script_locked_out(h, 5_000_000));
            let mut tx = make_simple_tx(txin(FUND_ID), 9_800_000, 200_000);
            tx.era = dugite_primitives::era::Era::Conway;
            tx.body.sub_transactions.push(SubTransaction {
                tx_id: Hash32::from_bytes([0x6F; 32]),
                inputs: vec![locked],
                ..Default::default()
            });
            let errors = validate(&tx, &utxo);
            assert!(
                !errors.iter().any(|e| matches!(
                    e,
                    ValidationError::MissingScriptWitness(x) if *x == h.to_hex()
                )),
                "{errors:?}"
            );
        }

        /// Sub-tx scripts count at the top level only from Dijkstra on. A
        /// hand-built Conway tx carrying a sub-tx gets the top-level set alone.
        #[test]
        fn sub_transaction_scripts_do_not_count_before_dijkstra() {
            let script = pubkey_script();
            let h = hash_of(&script);
            // The script reaches the sub-tx by a reference input: the source
            // that does count from Dijkstra on.
            let mut utxo = utxo_with_ref(&script);
            let locked = txin([0x05; 32]);
            utxo.insert(locked.clone(), script_locked_out(h, 10_000_000));
            let mut tx = make_simple_tx(locked, 9_800_000, 200_000);
            tx.era = dugite_primitives::era::Era::Conway;
            tx.body.sub_transactions.push(SubTransaction {
                tx_id: Hash32::from_bytes([0x5E; 32]),
                reference_inputs: vec![txin(REF_ID)],
                ..Default::default()
            });
            sign_with_native_key(&mut tx);
            let errors = validate(&tx, &utxo);
            assert!(
                errors.iter().any(
                    |e| matches!(e, ValidationError::MissingScriptWitness(x) if *x == h.to_hex())
                ),
                "{errors:?}"
            );
            assert!(native_failures(&errors).is_empty(), "{errors:?}");
        }

        /// A reference script that is provided but NOT needed is never
        /// evaluated, and it is not extraneous: Haskell's extraneous set is
        /// drawn from the WITNESS scripts only (`sReceived`).
        #[test]
        fn unneeded_reference_script_is_not_evaluated() {
            let script = pubkey_script();
            let utxo = utxo_with_ref(&script);
            let mut tx = make_simple_tx(txin(FUND_ID), 9_800_000, 200_000);
            tx.body.reference_inputs.push(txin(REF_ID));
            let errors = validate(&tx, &utxo);
            assert!(errors.is_empty(), "{errors:?}");
        }

        /// Several failures are ONE error carrying every failing hash, in
        /// ascending order (Haskell `Set ScriptHash`).
        #[test]
        fn several_failures_are_one_error_in_hash_order() {
            let spend_script = pubkey_script();
            let mint_script = NativeScript::ScriptAll(vec![pubkey_script()]);
            let hs = hash_of(&spend_script);
            let hm = hash_of(&mint_script);
            let mut utxo = utxo_with_ref(&spend_script);
            utxo.insert(
                txin(REF_ID_2),
                byron_out(2_000_000, Some(ScriptRef::native(mint_script))),
            );
            let locked = txin([0x05; 32]);
            utxo.insert(locked.clone(), script_locked_out(hs, 10_000_000));
            let asset = AssetName(b"Token".to_vec());
            let mut tx = make_simple_tx(locked, 9_800_000, 200_000);
            tx.body.reference_inputs.push(txin(REF_ID));
            tx.body.reference_inputs.push(txin(REF_ID_2));
            tx.body.mint.entry(hm).or_default().insert(asset.clone(), 1);
            tx.body.outputs[0]
                .value
                .multi_asset
                .entry(hm)
                .or_default()
                .insert(asset, 1);
            let errors = validate(&tx, &utxo);
            let mut expected = vec![hs.to_hex(), hm.to_hex()];
            expected.sort();
            assert_eq!(native_failures(&errors), vec![expected], "{errors:?}");
            let mut signed = tx.clone();
            sign_with_native_key(&mut signed);
            let errors = validate(&signed, &utxo);
            assert!(errors.is_empty(), "{errors:?}");
        }

        /// Before Babbage, `validateFailedNativeScripts` (`eras/shelley/impl/src/
        /// Cardano/Ledger/Shelley/Rules/Utxow.hs:366-373`) evaluates EVERY
        /// witness native script, needed or not. An unneeded failing witness
        /// script is therefore both `ScriptWitnessNotValidatingUTXOW` and
        /// `ExtraneousScriptWitnessesUTXOW` there. The verdict is unchanged
        /// (rejected either way); only the reported set gains the native error.
        #[test]
        fn pre_babbage_evaluates_every_witness_native_script() {
            for era in [
                dugite_primitives::era::Era::Shelley,
                dugite_primitives::era::Era::Allegra,
                dugite_primitives::era::Era::Mary,
                dugite_primitives::era::Era::Alonzo,
            ] {
                let script = pubkey_script();
                let h = hash_of(&script);
                let (utxo, input) = make_simple_utxo_set();
                let mut tx = make_simple_tx(input, 9_800_000, 200_000);
                tx.era = era;
                tx.witness_set.native_scripts.push(script);
                let errors = validate(&tx, &utxo);
                assert_eq!(
                    native_failures(&errors),
                    vec![vec![h.to_hex()]],
                    "{era:?}: {errors:?}"
                );
                assert!(
                    errors
                        .iter()
                        .any(|e| matches!(e, ValidationError::ExtraneousScriptWitness { .. })),
                    "{era:?}: {errors:?}"
                );
            }
        }

        /// From Babbage on, the same unneeded failing witness script is only
        /// extraneous: `validateFailedBabbageScripts` evaluates needed scripts.
        #[test]
        fn babbage_onwards_skips_an_unneeded_witness_native_script() {
            for era in [
                dugite_primitives::era::Era::Babbage,
                dugite_primitives::era::Era::Conway,
            ] {
                let (utxo, input) = make_simple_utxo_set();
                let mut tx = make_simple_tx(input, 9_800_000, 200_000);
                tx.era = era;
                tx.witness_set.native_scripts.push(pubkey_script());
                let errors = validate(&tx, &utxo);
                assert!(native_failures(&errors).is_empty(), "{era:?}: {errors:?}");
                assert!(
                    errors
                        .iter()
                        .any(|e| matches!(e, ValidationError::ExtraneousScriptWitness { .. })),
                    "{era:?}: {errors:?}"
                );
            }
        }

        /// A reference native script is hashed over its ORIGINAL bytes. An
        /// output whose reference script is encoded non-canonically (an
        /// indefinite-length `ScriptAll` list) has a different hash from the
        /// re-encode; the script locked to that ORIGINAL hash must still be
        /// found, evaluated, and fail when unsigned.
        #[test]
        fn reference_script_hash_uses_original_bytes() {
            let inner = pubkey_script();
            let script = NativeScript::ScriptAll(vec![inner.clone()]);
            // `[1, [_ [0, h] ]]` with an indefinite-length inner list.
            let inner_cbor = dugite_serialization::encode_native_script(&inner);
            let mut original = vec![0x82, 0x01, 0x9f];
            original.extend_from_slice(&inner_cbor);
            original.push(0xff);
            let mut tagged = vec![0x00];
            tagged.extend_from_slice(&original);
            let h_original = dugite_primitives::hash::blake2b_224(&tagged);
            assert_ne!(h_original, hash_of(&script), "the encodings must differ");

            // The memo bytes travel on the script (`ScriptRef::NativeScript::
            // raw_cbor`, #1275), the source the UTxO store and snapshots keep.
            // The output carries no raw CBOR of its own, as after a restart.
            let ref_out = byron_out(
                2_000_000,
                Some(ScriptRef::NativeScript {
                    script,
                    raw_cbor: Some(original),
                }),
            );
            assert!(ref_out.raw_cbor.is_none());

            let mut utxo = UtxoSet::new();
            utxo.insert(txin(FUND_ID), byron_out(10_000_000, None));
            utxo.insert(txin(REF_ID), ref_out);
            let locked = txin([0x05; 32]);
            utxo.insert(locked.clone(), script_locked_out(h_original, 10_000_000));
            let mut tx = make_simple_tx(locked, 9_800_000, 200_000);
            tx.body.reference_inputs.push(txin(REF_ID));
            let satisfied = check_both_ways(&tx, &utxo, h_original);
            assert!(satisfied.is_empty(), "{satisfied:?}");
        }
    }

    /// The one error stands for every purpose a script can be needed for (a spent input, a
    /// minting policy, a certificate, a vote, a proposal's guardrail), as `MissingScriptWitnessesUTXOW` does. Its
    /// text names the script hash and does not claim that an input is the reason.
    #[test]
    fn a_missing_script_witness_is_not_called_an_input_only() {
        let hash = "ab".repeat(28);
        let text = ValidationError::MissingScriptWitness(hash.clone()).to_string();
        assert!(text.contains(&hash), "{text}");
        for purpose in ["input", "minting policy", "certificate", "vote", "proposal"] {
            assert!(text.contains(purpose), "{purpose} is missing: {text}");
        }
        assert!(!text.contains("for script-locked input:"), "{text}");
    }
}
