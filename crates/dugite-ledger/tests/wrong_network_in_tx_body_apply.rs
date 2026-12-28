//! `WrongNetworkInTxBody` through `apply_block(ValidateAll)`.
//!
//! cardano-ledger rev 95b369053fd3:
//!
//! * `eras/alonzo/impl/src/Cardano/Ledger/Alonzo/Rules/Utxo.hs` L446-459:
//!   `validateWrongNetworkInTxBody netId txBody` passes when the body's
//!   `networkIdTxBodyL` is `SNothing`, and otherwise fails unless it equals
//!   the ledger's `netId` (`Globals.networkId`), with
//!   `WrongNetworkInTxBody Mismatch {mismatchSupplied = bid, mismatchExpected = netId}`.
//! * Alonzo `Utxo.hs` L572-573, Babbage `Utxo.hs` L417-418: the UTXO rule runs
//!   it (`runTestOnSignal`) after `WrongNetwork` and `WrongNetworkWithdrawal`
//!   and before `MaxTxSizeUTxO`. Conway runs `Babbage.babbageUtxoValidation`
//!   (`Conway/Rules/Utxo.hs` L253).
//! * UTXO is not gated on `isValid`, so an `is_valid = false` tx is refused too.
//!
//! The ledger's network is the one the node is configured for. A node learns
//! it at startup from `LedgerState::set_shelley_transition`, which every
//! startup path calls with the chain's network magic; these tests configure
//! the ledger the same way, for preprod (magic 1) and mainnet.

use dugite_crypto::keys::PaymentSigningKey;
use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_primitives::address::byron::{ByronAddrType, ByronAddressPayload};
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    OutputDatum, Transaction, TransactionBody, TransactionInput, TransactionOutput,
    TransactionWitnessSet, VKeyWitness,
};
use dugite_primitives::value::{Lovelace, Value};
use std::collections::BTreeMap;

/// Preprod's network magic (`networkMagic` in its Shelley genesis).
const PREPROD_MAGIC: u64 = 1;
/// Mainnet's network magic.
const MAINNET_MAGIC: u64 = 764_824_073;

/// The eras whose tx body can carry a network id: `(era, protocol major)`.
const ERAS: [(Era, u64); 4] = [
    (Era::Alonzo, 5),
    (Era::Babbage, 7),
    (Era::Conway, 9),
    (Era::Conway, 10),
];

const INPUT_VALUE: u64 = 10_000_000;
const FEE: u64 = 400_000;
const RULE: &str = "WrongNetworkInTxBody";

fn output(address: Address, lovelace: u64) -> TransactionOutput {
    TransactionOutput {
        address,
        value: Value::lovelace(lovelace),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

fn enterprise(network: NetworkId, hash: Hash28) -> Address {
    Address::Enterprise(EnterpriseAddress {
        network,
        payment: Credential::VerificationKey(hash),
    })
}

/// A Byron address carrying the network magic attribute (key 2) for `magic`,
/// or no attribute for mainnet. cardano-ledger's `getNetwork` reads a
/// bootstrap address's network from that attribute (`Address.hs` L173-178),
/// so for Haskell's `WrongNetwork` this output is on the ledger's network.
fn byron(magic: Option<u64>) -> Address {
    let mut attributes = Vec::new();
    let mut e = minicbor::Encoder::new(&mut attributes);
    match magic {
        Some(m) => {
            let mut v = Vec::new();
            minicbor::Encoder::new(&mut v).u64(m).unwrap();
            e.map(1).unwrap();
            e.u8(2).unwrap();
            e.bytes(&v).unwrap();
        }
        None => {
            e.map(0).unwrap();
        }
    }
    let payload = ByronAddressPayload {
        addr_type: ByronAddrType::PubKey,
        root: [0x44; 28],
        attributes,
    }
    .to_wire_bytes();
    let a = Address::from_bytes(&payload).expect("synthetic Byron address decodes");
    assert!(matches!(a, Address::Byron(_)));
    a
}

fn input() -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([0xA1; 32]),
        index: 0,
    }
}

fn sk() -> PaymentSigningKey {
    PaymentSigningKey::from_bytes(&[0x5C; 32]).unwrap()
}

fn tx(era: Era, outputs: Vec<TransactionOutput>, network_id: Option<u8>) -> Transaction {
    let key = sk();
    let hash = Hash32::from_bytes([0xB2; 32]);
    let signed = VKeyWitness {
        vkey: key.verification_key().to_bytes().to_vec(),
        signature: key.sign(hash.as_bytes()),
    };
    Transaction {
        era,
        hash,
        body: TransactionBody {
            inputs: vec![input()],
            outputs,
            fee: Lovelace(FEE),
            ttl: Some(SlotNo(1_000_000)),
            certificates: vec![],
            withdrawals: BTreeMap::new(),
            auxiliary_data_hash: None,
            validity_interval_start: None,
            mint: BTreeMap::new(),
            script_data_hash: None,
            collateral: vec![],
            required_signers: vec![],
            network_id,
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
            vkey_witnesses: vec![signed],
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

fn block(tx: Transaction, era: Era, pv: u64) -> Block {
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

/// A ledger at `pv`, configured as a node on the network of `magic` is at
/// startup, holding one UTxO, `input()`, owned by `sk()` on that network.
fn ledger(pv: u64, magic: u64, network: NetworkId) -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = pv;
    let mut ledger = LedgerState::new(params);
    // The startup call every node path makes (main.rs, the snapshot-load
    // path, the Mithril path and the Haskell-snapshot import). Transition
    // epoch 0 keeps the block's slot inside the Shelley-based eras.
    ledger.set_shelley_transition(0, 21_600, magic);
    let owner = enterprise(network, sk().verification_key().hash());
    ledger
        .utxo
        .utxo_set
        .insert(input(), output(owner, INPUT_VALUE));
    ledger
}

fn apply(
    era: Era,
    pv: u64,
    magic: u64,
    network: NetworkId,
    address: Address,
    network_id: Option<u8>,
    is_valid: bool,
) -> Result<(), String> {
    let mut l = ledger(pv, magic, network);
    let mut t = tx(era, vec![output(address, INPUT_VALUE - FEE)], network_id);
    t.is_valid = is_valid;
    l.apply_block(&block(t, era, pv), BlockValidationMode::ValidateAll)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn preprod(era: Era, pv: u64, address: Address, network_id: Option<u8>) -> Result<(), String> {
    apply(
        era,
        pv,
        PREPROD_MAGIC,
        NetworkId::Testnet,
        address,
        network_id,
        true,
    )
}

/// The issue's case: a preprod tx declaring mainnet (1) whose only output is a
/// Byron address on preprod's network. `WrongNetwork` has nothing to say about
/// the output, so the body's network id is the only thing wrong with it, and
/// Haskell refuses it with `WrongNetworkInTxBody`.
#[test]
fn preprod_tx_declaring_mainnet_with_byron_outputs_is_refused() {
    for (era, pv) in ERAS {
        let err = preprod(era, pv, byron(Some(PREPROD_MAGIC)), Some(1)).expect_err(&format!(
            "{era:?}/pv{pv}: network_id=1 on preprod must be refused"
        ));
        assert!(
            err.contains(RULE),
            "{era:?}/pv{pv}: expected {RULE}, got: {err}"
        );
    }
}

/// Same, with a Shelley output on preprod's network: `WrongNetwork` passes
/// and the only failure Haskell reports is the body's network id.
#[test]
fn preprod_tx_declaring_mainnet_with_testnet_outputs_is_refused_with_the_rule_only() {
    for (era, pv) in ERAS {
        let out = enterprise(NetworkId::Testnet, Hash28::from_bytes([0x33; 28]));
        let err = preprod(era, pv, out, Some(1)).expect_err(&format!(
            "{era:?}/pv{pv}: network_id=1 on preprod must be refused"
        ));
        assert!(
            err.contains(RULE),
            "{era:?}/pv{pv}: expected {RULE}, got: {err}"
        );
        // The non-Haskell output-vs-body comparison must not add a failure.
        assert!(
            !err.contains("Output address network mismatch"),
            "{era:?}/pv{pv}: no non-Haskell NetworkMismatch expected, got: {err}"
        );
    }
}

/// A mainnet ledger refuses a body declaring testnet (0).
#[test]
fn mainnet_tx_declaring_testnet_is_refused() {
    for (era, pv) in ERAS {
        let err = apply(
            era,
            pv,
            MAINNET_MAGIC,
            NetworkId::Mainnet,
            byron(None),
            Some(0),
            true,
        )
        .expect_err(&format!(
            "{era:?}/pv{pv}: network_id=0 on mainnet must be refused"
        ));
        assert!(
            err.contains(RULE),
            "{era:?}/pv{pv}: expected {RULE}, got: {err}"
        );
    }
}

/// A body declaring the ledger's own network is accepted.
#[test]
fn matching_network_id_is_accepted() {
    for (era, pv) in ERAS {
        let r = preprod(era, pv, byron(Some(PREPROD_MAGIC)), Some(0));
        assert!(
            r.is_ok(),
            "{era:?}/pv{pv}: network_id=0 on preprod must apply, got {r:?}"
        );
        let r = apply(
            era,
            pv,
            MAINNET_MAGIC,
            NetworkId::Mainnet,
            byron(None),
            Some(1),
            true,
        );
        assert!(
            r.is_ok(),
            "{era:?}/pv{pv}: network_id=1 on mainnet must apply, got {r:?}"
        );
    }
}

/// A body with no network id (`SNothing`) is accepted.
#[test]
fn absent_network_id_is_accepted() {
    for (era, pv) in ERAS {
        let r = preprod(era, pv, byron(Some(PREPROD_MAGIC)), None);
        assert!(
            r.is_ok(),
            "{era:?}/pv{pv}: no network_id must apply, got {r:?}"
        );
    }
}

// ── `is_valid = false` ──────────────────────────────────────────────────────
//
// Block apply runs Phase-1 for an `is_valid = false` tx. These fixtures carry
// no redeemers, so such a block is ALSO refused for the tag mismatch; the
// assertions are on the presence or absence of this rule's own error.

fn preprod_invalid(era: Era, pv: u64, network_id: Option<u8>) -> Result<(), String> {
    apply(
        era,
        pv,
        PREPROD_MAGIC,
        NetworkId::Testnet,
        byron(Some(PREPROD_MAGIC)),
        network_id,
        false,
    )
}

#[test]
fn invalid_tagged_tx_with_wrong_network_id_is_still_refused_with_the_rule() {
    for (era, pv) in ERAS {
        let err = preprod_invalid(era, pv, Some(1))
            .expect_err(&format!("{era:?}/pv{pv}: is_valid=false must be refused"));
        assert!(
            err.contains(RULE),
            "{era:?}/pv{pv}: is_valid=false must carry {RULE}, got: {err}"
        );
    }
}

#[test]
fn invalid_tagged_tx_with_matching_or_absent_network_id_does_not_carry_the_rule() {
    for (era, pv) in ERAS {
        for network_id in [Some(0), None] {
            let r = preprod_invalid(era, pv, network_id);
            assert!(
                !r.as_ref().err().is_some_and(|e| e.contains(RULE)),
                "{era:?}/pv{pv}/{network_id:?}: must not raise {RULE}, got {r:?}"
            );
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// The other block-apply rules that read the ledger's network.
//
// Before the ledger's network was set at startup, every rule below was skipped
// in block apply on a node that had not imported a Haskell snapshot. They are
// tested here through `apply_block(ValidateAll)` on a preprod ledger.
// ═══════════════════════════════════════════════════════════════════════════

/// Every Shelley-based era with a protocol major in it.
const ALL_ERAS: [(Era, u64); 7] = [
    (Era::Shelley, 2),
    (Era::Allegra, 3),
    (Era::Mary, 4),
    (Era::Alonzo, 5),
    (Era::Babbage, 7),
    (Era::Conway, 9),
    (Era::Conway, 10),
];

/// `apply_block(ValidateAll)` of `t` on `l`, the error rendered as text.
fn apply_tx(mut l: LedgerState, t: Transaction, era: Era, pv: u64) -> Result<(), String> {
    l.apply_block(&block(t, era, pv), BlockValidationMode::ValidateAll)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The owner's reward account on `network` (header 0xE0 testnet, 0xE1 mainnet).
fn owner_reward_account(network: NetworkId) -> Vec<u8> {
    let mut a = vec![0xE0 | network.to_u8()];
    a.extend_from_slice(sk().verification_key().hash().as_bytes());
    a
}

/// A preprod ledger at `pv` on which the owner's stake credential is
/// registered with `balance` in its reward account (and, from PV10, delegated
/// to a DRep, which Conway requires of a key-hash account that withdraws).
fn preprod_with_reward_balance(pv: u64, balance: u64) -> LedgerState {
    let mut l = ledger(pv, PREPROD_MAGIC, NetworkId::Testnet);
    let key = sk().verification_key().hash().to_hash32_padded();
    l.certs.reward_accounts.insert(key, Lovelace(balance));
    std::sync::Arc::make_mut(&mut l.gov.governance)
        .vote_delegations
        .insert(key, dugite_primitives::transaction::DRep::Abstain);
    l
}

/// A preprod tx withdrawing `amount` from the owner's (testnet) reward
/// account, its output balanced for the withdrawal.
fn withdrawal_tx(era: Era, amount: u64, is_valid: bool) -> Transaction {
    let out = output(byron(Some(PREPROD_MAGIC)), INPUT_VALUE - FEE + amount);
    let mut t = tx(era, vec![out], None);
    t.body
        .withdrawals
        .insert(owner_reward_account(NetworkId::Testnet), Lovelace(amount));
    t.is_valid = is_valid;
    t
}

// ── Withdrawal amount must drain the account ────────────────────────────────
//
// cardano-ledger 95b369053fd3:
// * `libs/cardano-ledger-core/src/Cardano/Ledger/State/Account.hs` L203-265:
//   `withdrawalsThatDoNotDrainAccounts` — a withdrawal is good iff its account
//   address is on `networkId` AND the account is registered AND
//   `withdrawalAmount == balance`.
// * `eras/shelley/impl/src/Cardano/Ledger/Shelley/Rules/Ledger.hs` L338 (and
//   L356-374): Shelley-Mary LEDGER runs it on the certState BEFORE DELEGS.
// * `Alonzo/Rules/Ledger.hs` L123-126 and `Conway/Rules/Ledger.hs` L376-398:
//   from Alonzo, only `if tx ^. isPhase2ValidTxL == Phase2Valid`.

/// The pinned ledger (cardano-ledger 95b369053f, `Conway/Rules/Ledger.hs:397-398`) reports the
/// withdrawal failures through `testIncompleteAndMissingWithdrawals` at every protocol
/// version: a missing account is `ConwayWithdrawalsMissingAccounts` (LEDGER tag 8) and a wrong
/// amount `ConwayIncompleteWithdrawals` (tag 9), two different failures.
const MISSING_RULE: &str = "ConwayWithdrawalsMissingAccounts";
const INCOMPLETE_RULE: &str = "ConwayIncompleteWithdrawals";

#[test]
fn withdrawal_from_an_unregistered_account_is_refused() {
    for (era, pv) in ALL_ERAS {
        let l = ledger(pv, PREPROD_MAGIC, NetworkId::Testnet);
        let err = apply_tx(l, withdrawal_tx(era, 5_000_000, true), era, pv).expect_err(&format!(
            "{era:?}/pv{pv}: unregistered withdrawal must be refused"
        ));
        assert!(
            err.contains(MISSING_RULE),
            "{era:?}/pv{pv}: expected {MISSING_RULE}, got: {err}"
        );
    }
}

#[test]
fn withdrawal_of_the_wrong_amount_is_refused() {
    for (era, pv) in ALL_ERAS {
        let l = preprod_with_reward_balance(pv, 7_000_000);
        let err = apply_tx(l, withdrawal_tx(era, 5_000_000, true), era, pv).expect_err(&format!(
            "{era:?}/pv{pv}: partial withdrawal must be refused"
        ));
        assert!(
            err.contains(INCOMPLETE_RULE),
            "{era:?}/pv{pv}: expected {INCOMPLETE_RULE}, got: {err}"
        );
    }
}

#[test]
fn withdrawal_of_the_whole_balance_is_accepted() {
    for (era, pv) in ALL_ERAS {
        let l = preprod_with_reward_balance(pv, 5_000_000);
        let r = apply_tx(l, withdrawal_tx(era, 5_000_000, true), era, pv);
        assert!(
            r.is_ok(),
            "{era:?}/pv{pv}: exact withdrawal must apply, got {r:?}"
        );
    }
}

/// From Alonzo, LEDGER skips the withdrawal rule for an `is_valid = false`
/// tx. The block is still refused here (no redeemers: tag mismatch), so the
/// assertion is on the ABSENCE of BOTH of the rule's errors.
#[test]
fn invalid_tagged_wrong_withdrawal_does_not_carry_the_rule() {
    for (era, pv) in ERAS {
        let l = preprod_with_reward_balance(pv, 7_000_000);
        let r = apply_tx(l, withdrawal_tx(era, 5_000_000, false), era, pv);
        assert!(
            !r.as_ref()
                .err()
                .is_some_and(|e| e.contains(MISSING_RULE) || e.contains(INCOMPLETE_RULE)),
            "{era:?}/pv{pv}: is_valid=false must not raise a withdrawal failure, got {r:?}"
        );
        assert!(
            r.is_err(),
            "{era:?}/pv{pv}: still refused for the tag mismatch"
        );
    }
}

/// The failure is split (`Shelley/Rules/Ledger.hs` L366-374,
/// `testIncompleteAndMissingWithdrawals`): an unregistered account is
/// `ConwayWithdrawalsMissingAccounts`, a partial one `ConwayIncompleteWithdrawals`,
/// at PV 11 exactly as at PV 10 (the pinned ledger has no protocol-version gate here).
#[test]
fn pv11_reports_missing_and_incomplete_withdrawals_separately() {
    let (era, pv) = (Era::Conway, 11);
    let l = ledger(pv, PREPROD_MAGIC, NetworkId::Testnet);
    let err = apply_tx(l, withdrawal_tx(era, 5_000_000, true), era, pv)
        .expect_err("unregistered withdrawal at PV11 must be refused");
    assert!(
        err.contains("ConwayWithdrawalsMissingAccounts")
            && !err.contains("ConwayIncompleteWithdrawals"),
        "expected ConwayWithdrawalsMissingAccounts only, got: {err}"
    );

    let l = preprod_with_reward_balance(pv, 7_000_000);
    let err = apply_tx(l, withdrawal_tx(era, 5_000_000, true), era, pv)
        .expect_err("partial withdrawal at PV11 must be refused");
    assert!(
        err.contains("ConwayIncompleteWithdrawals")
            && !err.contains("ConwayWithdrawalsMissingAccounts"),
        "expected ConwayIncompleteWithdrawals only, got: {err}"
    );

    let l = preprod_with_reward_balance(pv, 5_000_000);
    let r = apply_tx(l, withdrawal_tx(era, 5_000_000, true), era, pv);
    assert!(r.is_ok(), "exact withdrawal at PV11 must apply, got {r:?}");
}

// ── UTXO: `WrongNetwork` and `WrongNetworkWithdrawal` ───────────────────────
//
// `Shelley/Rules/Utxo.hs` L481-511 (`validateWrongNetwork`,
// `validateWrongNetworkWithdrawal`); run by every era's UTXO rule
// (Alonzo `Utxo.hs` L566-570, Babbage L411-415), both `is_valid` tags.

#[test]
fn output_on_the_other_network_is_refused() {
    for (era, pv) in ALL_ERAS {
        let l = ledger(pv, PREPROD_MAGIC, NetworkId::Testnet);
        let out = enterprise(NetworkId::Mainnet, Hash28::from_bytes([0x33; 28]));
        let t = tx(era, vec![output(out, INPUT_VALUE - FEE)], None);
        let err = apply_tx(l, t, era, pv)
            .expect_err(&format!("{era:?}/pv{pv}: mainnet output on preprod"));
        assert!(
            err.contains("(WrongNetworkInOutput)"),
            "{era:?}/pv{pv}: expected WrongNetwork, got: {err}"
        );
    }
}

#[test]
fn withdrawal_from_the_other_network_is_refused() {
    for (era, pv) in ALL_ERAS {
        let l = preprod_with_reward_balance(pv, 5_000_000);
        let mut t = tx(
            era,
            vec![output(
                byron(Some(PREPROD_MAGIC)),
                INPUT_VALUE - FEE + 5_000_000,
            )],
            None,
        );
        t.body.withdrawals.insert(
            owner_reward_account(NetworkId::Mainnet),
            Lovelace(5_000_000),
        );
        let err = apply_tx(l, t, era, pv)
            .expect_err(&format!("{era:?}/pv{pv}: mainnet withdrawal on preprod"));
        assert!(
            err.contains("(WrongNetworkWithdrawal)"),
            "{era:?}/pv{pv}: expected WrongNetworkWithdrawal, got: {err}"
        );
    }
}

// ── POOL: `WrongNetworkPOOL`, from PV5 ──────────────────────────────────────
//
// `Shelley/Rules/Pool.hs` L230-241:
//   when (hardforkAlonzoValidatePoolAccountAddressNetID pv) $ do
//     actualNetID <- liftSTS $ asks networkId
//     ... actualNetID == suppliedNetID ?! WrongNetworkPOOL ...
// `hardforkAlonzoValidatePoolAccountAddressNetID pv = pvMajor pv > eraProtVerLow @MaryEra`,
// i.e. PV >= 5. POOL runs only for an `is_valid = true` tx.

/// Pool deposit used by the POOL tests, small enough for `INPUT_VALUE`.
const POOL_DEPOSIT: u64 = 1_000_000;

/// A preprod ledger at `pv` whose pool deposit is `POOL_DEPOSIT`.
fn pool_ledger(pv: u64) -> LedgerState {
    let mut l = ledger(pv, PREPROD_MAGIC, NetworkId::Testnet);
    l.epochs.protocol_params.pool_deposit = Lovelace(POOL_DEPOSIT);
    l
}

/// A balanced pool registration whose operator is `sk()` (so the tx's one
/// signature witnesses it) and whose reward account is on `reward_network`.
fn pool_registration_tx(era: Era, reward_network: NetworkId) -> Transaction {
    use dugite_primitives::transaction::{Certificate, PoolParams, Rational};
    let mut t = tx(
        era,
        vec![output(
            byron(Some(PREPROD_MAGIC)),
            INPUT_VALUE - FEE - POOL_DEPOSIT,
        )],
        None,
    );
    let mut reward_account = vec![0xE0 | reward_network.to_u8()];
    reward_account.extend_from_slice(&[0xAA; 28]);
    t.body
        .certificates
        .push(Certificate::PoolRegistration(PoolParams {
            operator: sk().verification_key().hash(),
            vrf_keyhash: Hash32::from_bytes([0x99; 32]),
            pledge: Lovelace(0),
            cost: Lovelace(340_000_000),
            margin: Rational {
                numerator: 1,
                denominator: 100,
            },
            reward_account,
            pool_owners: vec![],
            relays: vec![],
            pool_metadata: None,
            bls_key: None,
        }));
    t
}

const POOL_RULE: &str = "(WrongNetworkPOOL)";

#[test]
fn pool_reward_account_on_the_other_network_is_refused_from_pv5() {
    for (era, pv) in [
        (Era::Alonzo, 5),
        (Era::Babbage, 7),
        (Era::Conway, 9),
        (Era::Conway, 10),
    ] {
        let l = pool_ledger(pv);
        let err = apply_tx(l, pool_registration_tx(era, NetworkId::Mainnet), era, pv)
            .expect_err(&format!("{era:?}/pv{pv}: must be refused"));
        assert!(
            err.contains(POOL_RULE),
            "{era:?}/pv{pv}: expected {POOL_RULE}, got: {err}"
        );
    }
}

/// Below PV5 Haskell does not check the pool reward account's network (the
/// mainnet pools registered with testnet reward accounts in Shelley-Mary are
/// why the hard-fork gate exists).
#[test]
fn pool_reward_account_network_is_not_checked_below_pv5() {
    for (era, pv) in [(Era::Shelley, 2), (Era::Allegra, 3), (Era::Mary, 4)] {
        let l = pool_ledger(pv);
        let r = apply_tx(l, pool_registration_tx(era, NetworkId::Mainnet), era, pv);
        assert!(
            r.is_ok(),
            "{era:?}/pv{pv}: the registration must apply, got {r:?}"
        );
    }
}

// ── Conway GOV: proposal return address / treasury withdrawal networks ─────
//
// `Conway/Rules/Gov.hs` L476 (`expectedNetworkId <- liftSTS $ asks networkId`)
// and L532-544:
//   aaNetworkId pProcReturnAddr == expectedNetworkId
//     ?! ProposalProcedureNetworkIdMismatch pProcReturnAddr expectedNetworkId
//   TreasuryWithdrawals wdrls _ -> failOnNonEmptySet
//     (Set.filter ((/= expectedNetworkId) . aaNetworkId) $ Map.keysSet wdrls)
//     TreasuryWithdrawalsNetworkIdMismatch ...
// GOV runs only for an `is_valid = true` tx.

const PROPOSAL_DEPOSIT: u64 = 1_000_000;

fn proposal_tx(
    pv: u64,
    return_network: NetworkId,
    action: dugite_primitives::transaction::GovAction,
) -> (LedgerState, Transaction) {
    use dugite_primitives::transaction::{Anchor, ProposalProcedure};
    let mut l = ledger(pv, PREPROD_MAGIC, NetworkId::Testnet);
    l.epochs.protocol_params.gov_action_deposit = Lovelace(PROPOSAL_DEPOSIT);
    let mut t = tx(
        Era::Conway,
        vec![output(
            byron(Some(PREPROD_MAGIC)),
            INPUT_VALUE - FEE - PROPOSAL_DEPOSIT,
        )],
        None,
    );
    t.body.proposal_procedures.push(ProposalProcedure {
        deposit: Lovelace(PROPOSAL_DEPOSIT),
        return_addr: owner_reward_account(return_network),
        gov_action: action,
        anchor: Anchor {
            url: "https://example.invalid/a.json".to_string(),
            data_hash: Hash32::from_bytes([0x5A; 32]),
        },
    });
    (l, t)
}

#[test]
fn proposal_return_address_on_the_other_network_is_refused() {
    for pv in [9, 10] {
        let (l, t) = proposal_tx(
            pv,
            NetworkId::Mainnet,
            dugite_primitives::transaction::GovAction::InfoAction,
        );
        let err = apply_tx(l, t, Era::Conway, pv).expect_err("must be refused");
        assert!(
            err.contains("ProposalProcedureNetworkIdMismatch"),
            "pv{pv}: expected ProposalProcedureNetworkIdMismatch, got: {err}"
        );
    }
}

#[test]
fn treasury_withdrawal_to_the_other_network_is_refused() {
    for pv in [9, 10] {
        let mut wdrls = BTreeMap::new();
        wdrls.insert(
            owner_reward_account(NetworkId::Mainnet),
            Lovelace(1_000_000),
        );
        let (l, t) = proposal_tx(
            pv,
            NetworkId::Testnet,
            dugite_primitives::transaction::GovAction::TreasuryWithdrawals {
                withdrawals: wdrls,
                policy_hash: None,
            },
        );
        let err = apply_tx(l, t, Era::Conway, pv).expect_err("must be refused");
        assert!(
            err.contains("TreasuryWithdrawalsNetworkIdMismatch"),
            "pv{pv}: expected TreasuryWithdrawalsNetworkIdMismatch, got: {err}"
        );
        assert!(
            !err.contains("ProposalProcedureNetworkIdMismatch"),
            "pv{pv}: the return address is on preprod, got: {err}"
        );
    }
}

// ── A snapshot rollback keeps the ledger's network ──────────────────────────
//
// The rollback slow path loads a snapshot and adopts it
// (`adopt_snapshot_with_utxo_store` → `adopt_snapshot_state`). The network and
// the magic are config, not snapshot content.

#[test]
fn the_network_survives_a_snapshot_rollback() {
    let (era, pv) = (Era::Conway, 10);
    let mut l = ledger(pv, PREPROD_MAGIC, NetworkId::Testnet);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rollback.snapshot");
    l.save_snapshot(&path).expect("save snapshot");
    let loaded = LedgerState::load_snapshot(&path).expect("load snapshot");
    assert_eq!(
        loaded.node_network, None,
        "the network is not snapshot content"
    );

    l.adopt_snapshot_state(loaded);
    assert_eq!(l.node_network, Some(NetworkId::Testnet));
    assert_eq!(l.network_magic, PREPROD_MAGIC);

    // The adopted ledger still refuses the issue's tx.
    let owner = enterprise(NetworkId::Testnet, sk().verification_key().hash());
    l.utxo.utxo_set.insert(input(), output(owner, INPUT_VALUE));
    let t = tx(
        era,
        vec![output(byron(Some(PREPROD_MAGIC)), INPUT_VALUE - FEE)],
        Some(1),
    );
    let err = apply_tx(l, t, era, pv).expect_err("network_id=1 after a rollback");
    assert!(err.contains(RULE), "expected {RULE}, got: {err}");
}
