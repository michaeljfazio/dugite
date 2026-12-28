//! #1507: Dijkstra value conservation is checked over the whole batch (the top-level
//! transaction and every sub-transaction), through `apply_block(ValidateAll)`.
//!
//! cardano-ledger a88b60bdcf32 (the conformance pin), `eras/dijkstra/impl/src/Cardano/
//! Ledger/Dijkstra/Rules/Utxo.hs:321-341, 406-407`:
//!
//! ```haskell
//! -- | Ensure that value consumed and produced matches up exactly,  aggregated across the entire batch
//! -- (top-level transaction and all its sub-transactions).
//! validateValueNotConservedUTxO pp utxo pState txBody =
//!   failureUnless (consumedValue == producedValue) $
//!     Shelley.ValueNotConservedUTxO
//!       Mismatch { mismatchSupplied = consumedValue, mismatchExpected = producedValue }
//!   where
//!     consumedValue = dijkstraConsumed pp utxo txBody
//!     producedValue = produced pp pState txBody
//! ...
//!   {- consumed pp utxo₀ txb = produced pp certState txb -}
//!   runTest $ validateValueNotConservedUTxO pp originalUtxo originalPState txBody
//! ```
//!
//! `dijkstraConsumed` and `produced` sum every level (`UTxO.hs:88-129`); only the top
//! level has a fee. SUBUTXO has no balance check of its own (`Rules/SubUtxo.hs:333`).
//!
//! Every transaction is built in memory, encoded with the production encoder and
//! decoded with the production decoder, then applied as a one-transaction block.

use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    Certificate, NativeScript, OutputDatum, SubTransaction, Transaction, TransactionBody,
    TransactionInput, TransactionOutput, TransactionWitnessSet,
};
use dugite_primitives::value::{AssetName, Lovelace, Value};
use dugite_serialization::{decode_transaction, encode_native_script, encode_transaction};
use std::collections::BTreeMap;

const DIJKSTRA_ERA_ID: u16 = 7;
const CONWAY_ERA_ID: u16 = 6;
const TOP_INPUT: [u8; 32] = [0x91; 32];
const A_INPUT: [u8; 32] = [0x92; 32];
const B_INPUT: [u8; 32] = [0x93; 32];
const FEE: u64 = 2_000_000;
const KEY_DEPOSIT: u64 = 2_000_000;
const DREP_DEPOSIT: u64 = 3_000_000;
const REWARD_BALANCE: u64 = 3_000_000;

fn txin(id: [u8; 32]) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes(id),
        index: 0,
    }
}

/// Always true; supplied in the top level's witness set. It locks every original
/// input, is the minting policy, and is the stake and DRep credential.
fn lock() -> NativeScript {
    NativeScript::ScriptAll(vec![])
}

fn lock_hash() -> Hash28 {
    let mut tagged = vec![0x00u8];
    tagged.extend_from_slice(&encode_native_script(&lock()));
    blake2b_224(&tagged)
}

fn script_cred() -> Credential {
    Credential::Script(lock_hash())
}

/// Mainnet script reward address of `script_cred()`.
fn reward_addr() -> Vec<u8> {
    let mut a = vec![0xf1];
    a.extend_from_slice(lock_hash().as_bytes());
    a
}

fn out_to(payment: Credential, lovelace: u64) -> TransactionOutput {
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

fn locked(lovelace: u64) -> TransactionOutput {
    out_to(script_cred(), lovelace)
}

fn recipient(lovelace: u64) -> TransactionOutput {
    out_to(
        Credential::VerificationKey(Hash28::from_bytes([0xBB; 28])),
        lovelace,
    )
}

fn token() -> AssetName {
    AssetName::new(b"batch".to_vec()).unwrap()
}

fn original_utxo() -> Vec<(TransactionInput, TransactionOutput)> {
    vec![
        (txin(TOP_INPUT), locked(10_000_000)),
        (txin(A_INPUT), locked(5_000_000)),
        (txin(B_INPUT), locked(4_000_000)),
    ]
}

fn sub(inputs: Vec<TransactionInput>, outputs: Vec<TransactionOutput>) -> SubTransaction {
    SubTransaction {
        tx_id: Hash32::ZERO,
        inputs,
        outputs,
        ..Default::default()
    }
}

fn build(era: Era, body: TransactionBody) -> Transaction {
    let era_id = if era == Era::Dijkstra {
        DIJKSTRA_ERA_ID
    } else {
        CONWAY_ERA_ID
    };
    let n = body.sub_transactions.len();
    let tx = Transaction {
        hash: Hash32::ZERO,
        era,
        body,
        witness_set: TransactionWitnessSet {
            native_scripts: vec![lock()],
            ..Default::default()
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };
    let bytes = encode_transaction(&tx);
    // A withdrawal key that is not an account address is a DECODE failure in cardano-ledger
    // (`decodeAccountAddressT`), and dugite's decoder now refuses it too. These tests exercise
    // the ledger's own refusal of such a key for a transaction that never went through the
    // decoder (one built locally), so the transaction is handed over undecoded.
    let is_account = |k: &Vec<u8>| k.len() == 29 && k[0] & 0b1110_1110 == 0b1110_0000;
    let malformed_key = tx
        .body
        .withdrawals
        .keys()
        .chain(
            tx.body
                .sub_transactions
                .iter()
                .flat_map(|s| s.withdrawals.keys()),
        )
        .any(|k| !is_account(k));
    if malformed_key {
        assert!(
            decode_transaction(era_id, &bytes).is_err(),
            "the decoder refuses a withdrawal key that is not an account address"
        );
        return tx;
    }
    let decoded = decode_transaction(era_id, &bytes).expect("the transaction decodes");
    assert_eq!(decoded.era, era);
    assert_eq!(decoded.body.sub_transactions.len(), n);
    decoded
}

/// A Dijkstra transaction: the top level spends TOP_INPUT into `top_out`, pays FEE.
fn dijkstra(top_out: Vec<TransactionOutput>, subs: Vec<SubTransaction>) -> Transaction {
    build(
        Era::Dijkstra,
        TransactionBody {
            inputs: vec![txin(TOP_INPUT)],
            outputs: top_out,
            fee: Lovelace(FEE),
            sub_transactions: subs,
            ..Default::default()
        },
    )
}

fn block_of(era: Era, pv: u64, tx: Transaction) -> Block {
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

/// Apply `tx` as a one-tx block over the original UTxO, with `script_cred()`
/// registered as a stake account holding REWARD_BALANCE. A refused block must
/// leave every original input unspent.
fn apply(era: Era, tx: Transaction) -> Result<LedgerState, String> {
    let _drafts = dugite_ledger::eras::dijkstra_unjudged::drafts::JudgeWithDrafts::new();
    let pv = if era == Era::Dijkstra { 12 } else { 10 };
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = pv;
    params.key_deposit = Lovelace(KEY_DEPOSIT);
    params.drep_deposit = Lovelace(DREP_DEPOSIT);
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.dijkstra_genesis =
        Some(dugite_primitives::genesis::DijkstraGenesis::shipped_for_tests().into());
    ledger.epoch_length = 100;
    for (input, output) in original_utxo() {
        ledger.utxo.utxo_set.insert(input, output);
    }
    let key = script_cred().to_typed_hash32();
    ledger
        .certs
        .reward_accounts
        .insert(key, Lovelace(REWARD_BALANCE));
    ledger.certs.stake_key_deposits.insert(key, KEY_DEPOSIT);
    match ledger.apply_block(&block_of(era, pv, tx), BlockValidationMode::ValidateAll) {
        Ok(_) => Ok(ledger),
        Err(e) => {
            for (input, _) in original_utxo() {
                assert!(
                    ledger.utxo.utxo_set.contains(&input),
                    "a refused block must leave {input} unspent"
                );
            }
            Err(format!("{e:?}"))
        }
    }
}

/// The refusal `apply` returns, without printing the whole ledger on an accept.
fn refused(era: Era, tx: Transaction, why: &str) -> String {
    match apply(era, tx) {
        Ok(_) => panic!("{why}, but the block applied"),
        Err(e) => e,
    }
}

fn total_lovelace(ledger: &LedgerState) -> u128 {
    ledger
        .utxo
        .utxo_set
        .iter()
        .into_iter()
        .map(|(_, o)| o.value.coin.0 as u128)
        .sum()
}

/// A sub-transaction spends 5 ADA and outputs 500 ADA; the top level balances on its
/// own. The batch consumes 15 ADA and produces 510 ADA: `ValueNotConservedUTxO`,
/// reporting the whole batch's consumed and produced.
#[test]
fn a_sub_tx_creating_ada_is_refused() {
    let a = sub(vec![txin(A_INPUT)], vec![recipient(500_000_000)]);
    let tx = dijkstra(vec![recipient(8_000_000)], vec![a]);
    let err = refused(
        Era::Dijkstra,
        tx,
        "a batch that creates ADA must be refused",
    );
    eprintln!("ADA-creating sub-tx refused with: {err}");
    // consumed 10 + 5 ADA; produced 8 + 500 + 2 (fee) ADA, reported as outputs + fee.
    assert!(
        err.contains("Value not conserved: inputs=15000000, outputs=508000000, fee=2000000"),
        "want the batch's consumed and produced, got: {err}"
    );
}

/// The top level spends 10 and outputs 4 plus a 2 fee; the sub-transaction spends 5
/// and outputs 9. Neither level balances alone, the batch does (15 = 4 + 2 + 9), and
/// Haskell checks only the batch: it applies.
#[test]
fn a_batch_balanced_only_in_aggregate_applies() {
    let a = sub(vec![txin(A_INPUT)], vec![recipient(9_000_000)]);
    let tx = dijkstra(vec![recipient(4_000_000)], vec![a]);
    let ledger = apply(Era::Dijkstra, tx).unwrap_or_else(|e| panic!("must apply, got: {e}"));
    assert!(!ledger.utxo.utxo_set.contains(&txin(TOP_INPUT)));
    assert!(!ledger.utxo.utxo_set.contains(&txin(A_INPUT)));
    // 19 ADA before; 15 spent, 13 created (the fee leaves the UTxO).
    assert_eq!(total_lovelace(&ledger), 17_000_000);
}

/// A token batch: the top level mints `minted` tokens and a sub-transaction's output
/// holds `held` of them. A sub-transaction's own mint is still refused by the Dijkstra
/// apply path (`SubEntitiesNotYetApplied`), so the mint here is the top level's.
fn top_level_mint(
    top_out: Vec<TransactionOutput>,
    subs: Vec<SubTransaction>,
    minted: i64,
) -> Transaction {
    build(
        Era::Dijkstra,
        TransactionBody {
            inputs: vec![txin(TOP_INPUT)],
            outputs: top_out,
            fee: Lovelace(FEE),
            mint: BTreeMap::from([(lock_hash(), BTreeMap::from([(token(), minted)]))]),
            sub_transactions: subs,
            ..Default::default()
        },
    )
}

fn holding(lovelace: u64, tokens: u64) -> TransactionOutput {
    let mut out = recipient(lovelace);
    out.value.multi_asset = BTreeMap::from([(lock_hash(), BTreeMap::from([(token(), tokens)]))]);
    out
}

/// Two sub-transactions with a DRep deposit, a withdrawal and a mint, none of which
/// balances on its own level:
///   sub A: spends 5, registers a DRep (3 deposit), outputs 1.5     (+0.5 ADA)
///   sub B: spends 4, withdraws 3, outputs 7.5 + 100 tokens         (-0.5 ADA, -100)
///   top:   spends 10, mints 100 tokens, outputs 8, fee 2           (+100)
/// consumed 10 + 5 + 4 + 3 = 22 ADA + 100 minted;
/// produced 8 + 1.5 + 7.5 + 2 + 3 = 22 ADA + 100 in sub B's output.
#[test]
fn a_balanced_multi_sub_tx_batch_with_withdrawal_deposit_and_mint_applies() {
    let mut a = sub(vec![txin(A_INPUT)], vec![recipient(1_500_000)]);
    a.certificates = vec![Certificate::RegDRep {
        credential: script_cred(),
        deposit: Lovelace(DREP_DEPOSIT),
        anchor: None,
    }];
    let mut b = sub(vec![txin(B_INPUT)], vec![holding(7_500_000, 100)]);
    b.withdrawals = BTreeMap::from([(reward_addr(), Lovelace(REWARD_BALANCE))]);
    let tx = top_level_mint(vec![recipient(8_000_000)], vec![a, b], 100);
    let ledger = apply(Era::Dijkstra, tx).unwrap_or_else(|e| panic!("must apply, got: {e}"));
    for spent in [TOP_INPUT, A_INPUT, B_INPUT] {
        assert!(!ledger.utxo.utxo_set.contains(&txin(spent)));
    }
    let tokens: u64 = ledger
        .utxo
        .utxo_set
        .iter()
        .into_iter()
        .filter_map(|(_, o)| o.value.multi_asset.get(&lock_hash()).cloned())
        .filter_map(|names| names.get(&token()).copied())
        .sum();
    assert_eq!(tokens, 100, "the minted tokens sit in sub B's output");
    // 19 ADA before; 19 spent; 17 created (fee 2 leaves; the DRep deposit's 3 is
    // paid for by the 3 withdrawn).
    assert_eq!(total_lovelace(&ledger), 17_000_000);
    assert_eq!(
        ledger
            .certs
            .reward_accounts
            .get(&script_cred().to_typed_hash32()),
        Some(&Lovelace(0)),
        "the withdrawal drained the account"
    );
}

/// The top level mints 101 tokens and a sub-transaction outputs 100: the batch's
/// multi-asset side does not balance.
#[test]
fn a_batch_minting_more_tokens_than_it_outputs_is_refused() {
    let a = sub(vec![txin(A_INPUT)], vec![holding(5_000_000, 100)]);
    let tx = top_level_mint(vec![recipient(8_000_000)], vec![a], 101);
    let err = refused(
        Era::Dijkstra,
        tx,
        "an unbalanced token batch must be refused",
    );
    eprintln!("unbalanced token batch refused with: {err}");
    assert!(
        err.contains("Multi-asset not conserved") && err.contains("inputs+mint=1, outputs=0"),
        "got: {err}"
    );
}

fn conway(out: u64) -> Transaction {
    build(
        Era::Conway,
        TransactionBody {
            inputs: vec![txin(TOP_INPUT)],
            outputs: vec![recipient(out)],
            fee: Lovelace(FEE),
            ..Default::default()
        },
    )
}

/// Conway control: a balanced transaction applies, and one short by a lovelace is
/// refused with the same payload as before the Dijkstra change.
#[test]
fn conway_value_conservation_is_unchanged() {
    apply(Era::Conway, conway(8_000_000)).unwrap_or_else(|e| panic!("must apply, got: {e}"));
    let err = refused(
        Era::Conway,
        conway(7_999_999),
        "an unbalanced tx is refused",
    );
    assert!(
        err.contains("Value not conserved: inputs=10000000, outputs=7999999, fee=2000000"),
        "got: {err}"
    );
}

// ---------------------------------------------------------------------------
// Batch withdrawals (`validateBatchWithdrawals`, `Rules/Utxo.hs:252-283, 404`)
// ---------------------------------------------------------------------------

/// The account holds 3 ADA. A sub-transaction spends 5, withdraws 1000 and outputs
/// 1005; the top level balances alone. The batch balances, but its withdrawals exceed
/// the account's original balance: `WithdrawalsExceedAccountBalance`. Before the fix
/// this minted 997 ADA.
#[test]
fn a_sub_tx_withdrawing_more_than_the_account_holds_is_refused() {
    let mut a = sub(vec![txin(A_INPUT)], vec![recipient(1_005_000_000)]);
    a.withdrawals = BTreeMap::from([(reward_addr(), Lovelace(1_000_000_000))]);
    let tx = dijkstra(vec![recipient(8_000_000)], vec![a]);
    let err = refused(Era::Dijkstra, tx, "an over-withdrawal must be refused");
    eprintln!("over-withdrawal refused with: {err}");
    let addr_hex: String = reward_addr().iter().map(|b| format!("{b:02x}")).collect();
    assert!(
        err.contains("WithdrawalsExceedAccountBalance")
            && err.contains(&format!("{addr_hex}\\\", 1000000000, 3000000)")),
        "want the account, 1000 ADA withdrawn and its 3 ADA balance, got: {err}"
    );
}

/// The batch's withdrawals are summed per account: the top level and a sub-tx each
/// withdraw 2 ADA from the 3 ADA account. Each is within the balance, the sum is not.
#[test]
fn withdrawals_summed_across_levels_exceeding_the_balance_are_refused() {
    let mut a = sub(vec![txin(A_INPUT)], vec![recipient(7_000_000)]);
    a.withdrawals = BTreeMap::from([(reward_addr(), Lovelace(2_000_000))]);
    let tx = build(
        Era::Dijkstra,
        TransactionBody {
            inputs: vec![txin(TOP_INPUT)],
            outputs: vec![recipient(10_000_000)],
            fee: Lovelace(FEE),
            withdrawals: BTreeMap::from([(reward_addr(), Lovelace(2_000_000))]),
            sub_transactions: vec![a],
            ..Default::default()
        },
    );
    let err = refused(Era::Dijkstra, tx, "a batch over-withdrawal must be refused");
    assert!(
        err.contains("WithdrawalsExceedAccountBalance") && err.contains("4000000, 3000000"),
        "got: {err}"
    );
}

/// A sub-transaction withdraws 1 ADA of the account's 3. Haskell's SUBENTITIES
/// subtracts the amount (`applyWithdrawals`, `State/Account.hs:288-291`): 2 ADA stay.
#[test]
fn a_partial_sub_tx_withdrawal_leaves_the_rest_in_the_account() {
    let mut a = sub(vec![txin(A_INPUT)], vec![recipient(6_000_000)]);
    a.withdrawals = BTreeMap::from([(reward_addr(), Lovelace(1_000_000))]);
    let tx = dijkstra(vec![recipient(8_000_000)], vec![a]);
    let ledger = apply(Era::Dijkstra, tx).unwrap_or_else(|e| panic!("must apply, got: {e}"));
    assert_eq!(
        ledger
            .certs
            .reward_accounts
            .get(&script_cred().to_typed_hash32()),
        Some(&Lovelace(2_000_000))
    );
}

// ---------------------------------------------------------------------------
// Phase 1 alone (mempool admission is Phase 1 only)
// ---------------------------------------------------------------------------

fn phase1(tx: &Transaction) -> Result<(), String> {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 12;
    params.key_deposit = Lovelace(KEY_DEPOSIT);
    params.drep_deposit = Lovelace(DREP_DEPOSIT);
    let mut utxo = dugite_ledger::utxo::UtxoSet::new();
    for (input, output) in original_utxo() {
        utxo.insert(input, output);
    }
    dugite_ledger::validation::validate_transaction(tx, &utxo, &params, 1, 600, None)
        .map_err(|errors| format!("{errors:?}"))
}

/// The top level spends 10 ADA and outputs 1000; the sub-transaction's only input
/// is not in the UTxO. Phase 1 must refuse it: the top level's imbalance is still
/// counted, and the sub-tx input is `SubBadInputsUTxO`.
#[test]
fn phase1_refuses_an_unbalanced_top_level_with_a_missing_sub_tx_input() {
    let a = sub(vec![txin([0x99; 32])], vec![recipient(1_000_000)]);
    let tx = dijkstra(vec![recipient(1_000_000_000)], vec![a]);
    let err = phase1(&tx).expect_err("Phase 1 must refuse");
    eprintln!("missing sub-tx input: {err}");
    assert!(err.contains("ValueNotConserved"), "got: {err}");
    assert!(
        err.contains("rule: \"SubBadInputsUTxO\"") && err.contains("the original UTxO"),
        "got: {err}"
    );
}

/// The sub-transaction spends the top level's own input; the top level outputs
/// 1000 ADA from 10. Refused: the top level's input was spent by the sub-tx, and
/// the batch does not balance.
#[test]
fn phase1_refuses_an_unbalanced_top_level_sharing_its_input_with_a_sub_tx() {
    let a = sub(vec![txin(TOP_INPUT)], vec![recipient(1_000_000)]);
    let tx = dijkstra(vec![recipient(1_000_000_000)], vec![a]);
    let err = phase1(&tx).expect_err("Phase 1 must refuse");
    eprintln!("shared input: {err}");
    assert!(err.contains("ValueNotConserved"), "got: {err}");
    assert!(err.contains("rule: \"BadInputsUTxO\""), "got: {err}");
}

/// A double spend that balances when the input is counted at both levels (as
/// `txInsFilter` does): still refused, by the top level's double-spend test.
#[test]
fn phase1_refuses_a_balanced_double_spend() {
    let a = sub(vec![txin(TOP_INPUT)], vec![recipient(10_000_000)]);
    let tx = dijkstra(vec![recipient(8_000_000)], vec![a]);
    let err = phase1(&tx).expect_err("Phase 1 must refuse");
    assert!(!err.contains("ValueNotConserved"), "got: {err}");
    assert!(
        err.contains("rule: \"BadInputsUTxO\"")
            && err.contains("the UTxO after the sub-transactions"),
        "got: {err}"
    );
}

// ---------------------------------------------------------------------------
// Two reward addresses of one credential (network nibble aliasing)
// ---------------------------------------------------------------------------

/// The testnet reward address of `script_cred()`: same credential, other network.
fn reward_addr_testnet() -> Vec<u8> {
    let mut a = vec![0xf0];
    a.extend_from_slice(lock_hash().as_bytes());
    a
}

/// The account holds 3 ADA. One sub-transaction withdraws 3 ADA from `f1‖h` and 3
/// from `f0‖h` (the same credential) and outputs the 6 plus its 5 ADA input. Haskell
/// refuses the testnet address (`SubWrongNetworkWithdrawal`, `Rules/SubUtxo.hs:261`);
/// with no network configured here, the per-credential batch cap refuses it. Before
/// the fix the apply path subtracted 6 from 3 (a debug-build panic, a wrap to ~2^64
/// lovelace in release).
fn aliased_withdrawals() -> Transaction {
    let mut a = sub(vec![txin(A_INPUT)], vec![recipient(11_000_000)]);
    a.withdrawals = BTreeMap::from([
        (reward_addr(), Lovelace(REWARD_BALANCE)),
        (reward_addr_testnet(), Lovelace(REWARD_BALANCE)),
    ]);
    dijkstra(vec![recipient(8_000_000)], vec![a])
}

#[test]
fn aliased_reward_addresses_cannot_withdraw_a_balance_twice_through_apply() {
    let err = refused(
        Era::Dijkstra,
        aliased_withdrawals(),
        "an aliased double withdrawal must be refused",
    );
    eprintln!("aliased withdrawals refused with: {err}");
    assert!(
        err.contains("WithdrawalsExceedAccountBalance") && err.contains("6000000, 3000000"),
        "got: {err}"
    );
}

fn phase1_with_state(tx: &Transaction) -> Result<(), String> {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 12;
    params.key_deposit = Lovelace(KEY_DEPOSIT);
    params.drep_deposit = Lovelace(DREP_DEPOSIT);
    let mut utxo = dugite_ledger::utxo::UtxoSet::new();
    for (input, output) in original_utxo() {
        utxo.insert(input, output);
    }
    let accounts = std::collections::HashMap::from([(
        script_cred().to_typed_hash32(),
        Lovelace(REWARD_BALANCE),
    )]);
    let ctx = dugite_ledger::validation::ValidationContext::new()
        .with_reward_accounts(accounts)
        .with_network(NetworkId::Mainnet);
    dugite_ledger::validation::validate_transaction_with_context(
        tx, &utxo, &params, 1, 600, None, ctx,
    )
    .map_err(|errors| format!("{errors:?}"))
}

/// The same probe through Phase 1 alone (mempool admission), with the node's
/// network and the account state: `SubWrongNetworkWithdrawal` naming the testnet
/// address. The batch cap is silent: an account on another network has no balance to exceed
/// (`categorizeWithdrawals`, cardano-ledger-core 12.0.1 `State/Account.hs:219-252`).
#[test]
fn phase1_refuses_aliased_reward_addresses() {
    let err = phase1_with_state(&aliased_withdrawals()).expect_err("Phase 1 must refuse");
    eprintln!("aliased withdrawals in Phase 1: {err}");
    let testnet_hex: String = reward_addr_testnet()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert!(
        err.contains("rule: \"SubWrongNetworkWithdrawal\"") && err.contains(&testnet_hex),
        "got: {err}"
    );
    assert!(
        !err.contains("WithdrawalsExceedAccountBalance"),
        "got: {err}"
    );
}

/// Under `is_valid = false`, SUBUTXO leaves the UTxO untouched
/// (`Rules/SubUtxo.hs:266-279`), so a sub-tx spending the top level's input is not
/// a double spend: no `BadInputsUTxO` / `SubBadInputsUTxO`.
#[test]
fn phase1_is_valid_false_has_no_cross_level_double_spend() {
    let a = sub(vec![txin(TOP_INPUT)], vec![recipient(10_000_000)]);
    let mut tx = dijkstra(vec![recipient(8_000_000)], vec![a]);
    let valid = phase1(&tx).expect_err("is_valid = true: the top level double-spends");
    assert!(valid.contains("rule: \"BadInputsUTxO\""), "got: {valid}");
    tx.is_valid = false;
    if let Err(err) = phase1(&tx) {
        assert!(
            !err.contains("BadInputsUTxO"),
            "is_valid = false spends nothing: {err}"
        );
    }
}

// ---------------------------------------------------------------------------
// Withdrawal keys that are not account addresses
// ---------------------------------------------------------------------------

/// `0x11‖h`: 29 bytes, mainnet low nibble, but header type 1 is not an account
/// address (only E/F are). It survives encode/decode.
fn non_account_addr() -> Vec<u8> {
    let mut a = vec![0x11];
    a.extend_from_slice(lock_hash().as_bytes());
    a
}

fn withdrawing(withdrawals: Vec<(Vec<u8>, u64)>, out: u64) -> Transaction {
    let mut a = sub(vec![txin(A_INPUT)], vec![recipient(out)]);
    a.withdrawals = withdrawals
        .into_iter()
        .map(|(k, v)| (k, Lovelace(v)))
        .collect();
    let tx = dijkstra(vec![recipient(8_000_000)], vec![a]);
    assert!(
        tx.body.sub_transactions[0]
            .withdrawals
            .contains_key(&non_account_addr()),
        "the 0x11 key survives encode/decode"
    );
    tx
}

/// A sub-tx withdraws 1000 ADA from `0x11‖h`. Not an account address: Phase 1
/// (mempool admission) must refuse the key, not skip it.
#[test]
fn phase1_refuses_a_withdrawal_from_a_non_account_address() {
    let tx = withdrawing(vec![(non_account_addr(), 1_000_000_000)], 1_005_000_000);
    let err = phase1_with_state(&tx).expect_err("Phase 1 must refuse");
    eprintln!("0x11 withdrawal in Phase 1: {err}");
    assert!(
        err.contains("WithdrawalKeyNotAnAccount") && err.contains("11d441227553"),
        "the key itself is refused: {err}"
    );
    let err = refused(Era::Dijkstra, tx, "apply must refuse it too");
    assert!(err.contains("is not an account address"), "got: {err}");
}

/// `f1‖h` and `0x11‖h` each withdraw the 3 ADA balance. `0x11‖h` is not an alias of
/// the account: the key itself is refused.
#[test]
fn phase1_refuses_an_account_paired_with_a_non_account_alias() {
    let tx = withdrawing(
        vec![
            (reward_addr(), REWARD_BALANCE),
            (non_account_addr(), REWARD_BALANCE),
        ],
        11_000_000,
    );
    let err = phase1_with_state(&tx).expect_err("Phase 1 must refuse");
    eprintln!("f1 + 11 pair in Phase 1: {err}");
    assert!(err.contains("WithdrawalKeyNotAnAccount"), "got: {err}");
    refused(Era::Dijkstra, tx, "apply must refuse it too");
}

/// A ZERO withdrawal from a key that is not an account address (`0x11‖h`, `0x31‖h`):
/// no cap can catch it, so the key itself is refused.
#[test]
fn phase1_refuses_a_zero_withdrawal_from_a_non_account_address() {
    for header in [0x11u8, 0x31] {
        let mut key = vec![header];
        key.extend_from_slice(lock_hash().as_bytes());
        let mut a = sub(vec![txin(A_INPUT)], vec![recipient(5_000_000)]);
        a.withdrawals = BTreeMap::from([(key.clone(), Lovelace(0))]);
        let tx = dijkstra(vec![recipient(8_000_000)], vec![a]);
        assert!(tx.body.sub_transactions[0].withdrawals.contains_key(&key));
        let err = phase1_with_state(&tx).expect_err("Phase 1 must refuse");
        eprintln!("zero withdrawal from {header:02x}‖h: {err}");
        assert!(
            err.contains("WithdrawalKeyNotAnAccount"),
            "header {header:02x}: {err}"
        );
    }
}

/// The 32-byte key `h‖01000000` is byte-identical to the script credential's
/// `reward_accounts` map key. The top level withdraws 1 ADA from `f1‖h`, a sub-tx 2
/// ADA from that 32-byte key, against the 3 ADA account. It must be refused as a
/// non-account key, not merged into the real account's entry.
#[test]
fn phase1_refuses_a_withdrawal_key_shaped_like_a_map_key() {
    let mut key = lock_hash().as_bytes().to_vec();
    key.extend_from_slice(&[0x01, 0, 0, 0]);
    assert_eq!(key.len(), 32);
    let mut a = sub(vec![txin(A_INPUT)], vec![recipient(7_000_000)]);
    a.withdrawals = BTreeMap::from([(key.clone(), Lovelace(2_000_000))]);
    let tx = build(
        Era::Dijkstra,
        TransactionBody {
            inputs: vec![txin(TOP_INPUT)],
            outputs: vec![recipient(9_000_000)],
            fee: Lovelace(FEE),
            withdrawals: BTreeMap::from([(reward_addr(), Lovelace(1_000_000))]),
            sub_transactions: vec![a],
            ..Default::default()
        },
    );
    assert!(tx.body.sub_transactions[0].withdrawals.contains_key(&key));
    let err = phase1_with_state(&tx).expect_err("Phase 1 must refuse");
    eprintln!("map-key-shaped withdrawal: {err}");
    assert!(err.contains("WithdrawalKeyNotAnAccount"), "got: {err}");
}
