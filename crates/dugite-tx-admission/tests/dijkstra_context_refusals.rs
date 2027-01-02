//! What a client is told of a transaction that a script context cannot hold, against the replies of
//! cardano-node 12.0.1 to the same transactions on a test network
//! (`fixtures/dijkstra_context_refusals.tsv`: name, transaction, reply of LocalTxSubmission).

use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::validation::{
    ContextError as K, ScriptIntegrityBytes, TxOutSource, ValidationError as VE,
};
use dugite_network::protocol::local_tx_submission::encode::encode_apply_tx_err;
use dugite_primitives::transaction::Transaction;
use dugite_tx_admission::rejection_from_validation_errors;

/// The transactions by name, with the reply without the `[2, ..]` around it.
fn refused(name: &str) -> (Transaction, String) {
    let file = include_str!("fixtures/dijkstra_context_refusals.tsv");
    let line = file
        .lines()
        .find(|line| line.split('\t').next() == Some(name));
    let fields: Vec<&str> = line.unwrap().split('\t').collect();
    let tx = dugite_serialization::decode_transaction(7, &hex::decode(fields[1]).unwrap());
    let reply = fields[2].strip_prefix("8202").unwrap();
    (tx.unwrap(), reply.to_owned())
}

fn reply(tx: &Transaction, errors: Vec<VE>) -> String {
    let rejection = rejection_from_validation_errors(errors, tx, &UtxoSet::new(), 12);
    hex::encode(encode_apply_tx_err(&rejection, 7))
}

#[test]
fn a_context_error_is_told_as_cardano_node_tells_it() {
    for (name, error) in [
        ("v3 direct deposits", K::DirectDepositsNotSupported),
        (
            "v3 balance intervals",
            K::AccountBalanceIntervalsNotSupported,
        ),
        (
            "v3 starting intervals",
            K::StartingAccountBalanceIntervalsNotSupported,
        ),
        ("v3 script guard", K::GuardScriptHashesNotSupported),
        ("v3 required guards", K::RequiredTopLevelGuardsNotSupported),
        (
            "v4 pointer output",
            K::PointerPresentInOutput(TxOutSource::FromOutput { index: 1 }),
        ),
    ] {
        let (tx, expected) = refused(name);
        let ours = reply(&tx, vec![VE::Phase2ContextError(error)]);
        assert_eq!(ours, expected, "{name}");
    }
}

/// The end of the interval is a slot whose time is not known: `OutsideForecast` (UTXO tag 16,
/// cardano-ledger 12.0.1 `Dijkstra/Rules/Utxo.hs` L364) is told before the scripts' own failure
/// (tag 0), whichever our ledger finds first.
#[test]
fn an_end_past_the_forecast_is_told_before_the_collection_error() {
    let (tx, _) = refused("v3 direct deposits");
    let slot = 5_179_691;
    let past = K::TimeTranslationPastHorizon {
        slot,
        horizon: slot,
    };
    let errors = [VE::Phase2ContextError(past), VE::OutsideForecast { slot }];
    let reply = reply(&tx, errors.into());
    let forecast = "82018201820082101a004f092b";
    let collected = "820182018200820082018182";
    let list = reply.strip_prefix("81820782").unwrap();
    let after = list.strip_prefix(forecast).expect("OutsideForecast");
    assert!(after.starts_with(collected), "{reply}");
}

/// Several failures: their order, and the pair of integrity hashes, the declared one first, with the
/// bytes that the other one is the hash of.
#[test]
fn an_extra_redeemer_is_told_with_what_follows_from_it() {
    let (tx, expected) = refused("plain extra redeemer");
    let declared = tx.body.script_data_hash.unwrap().to_hex();
    let (_, after) = expected.split_once(&declared).unwrap();
    let computed = &after["815820".len()..][..64];
    // `[bytes]`, the last item of the last failure.
    let (_, bytes) = after.split_once(computed).unwrap();
    let preimage = hex::decode(bytes.strip_prefix("8152").unwrap()).unwrap();
    assert_eq!(preimage.len(), 0x12);
    let hash = dugite_primitives::hash::blake2b_256(&preimage);
    assert_eq!(hash.to_hex(), computed);
    let script = dugite_primitives::hash::Hash28::from_hex(
        "976f1a9f29dda263980a123ace47ca607c50640c5e89bba75f195c23",
    );
    let ours = reply(
        &tx,
        vec![
            VE::ScriptDataHashMismatch {
                expected: declared.clone(),
                actual: computed.to_owned(),
                preimage: ScriptIntegrityBytes(preimage),
            },
            VE::ExtraRedeemer {
                tag: "Mint".into(),
                index: 0,
            },
            VE::ExtraneousScriptWitness {
                hashes: vec![script.unwrap().to_hex()],
            },
        ],
    );
    assert_eq!(ours, expected);
}

/// The ledger finds these in a sub-transaction; cardano-node reports them for the transaction.
#[test]
fn a_context_error_of_a_sub_transaction_is_one_of_the_transaction() {
    let (tx, expected) = refused("v3 in sub");
    let sub = tx.body.sub_transactions[0].tx_id;
    let in_the_sub = |error| VE::InSubTransaction {
        sub_tx: sub.to_hex(),
        error: Box::new(error),
    };
    let unsupported = || {
        in_the_sub(VE::Phase2ContextError(K::UnsupportedScriptInSubTx {
            language: 3,
            tx_id: sub.to_hex(),
        }))
    };
    assert_eq!(reply(&tx, vec![unsupported()]), expected);
    // One error is told, however many scripts have it.
    assert_eq!(reply(&tx, vec![unsupported(), unsupported()]), expected);

    let (tx, expected) = refused("pointer in sub seen by guard");
    let error = K::InSubTransaction {
        tx_id: tx.body.sub_transactions[0].tx_id.0,
        error: Box::new(K::PointerPresentInOutput(TxOutSource::FromOutput {
            index: 1,
        })),
    };
    assert_eq!(reply(&tx, vec![VE::Phase2ContextError(error)]), expected);

    let (tx, expected) = refused("v4 ref = input in sub");
    let read = &tx.body.sub_transactions[0].reference_inputs[0];
    let error = K::InSubTransaction {
        tx_id: tx.body.sub_transactions[0].tx_id.0,
        error: Box::new(K::ReferenceInputsNotDisjointFromInputs(vec![
            read.to_string()
        ])),
    };
    assert_eq!(reply(&tx, vec![VE::Phase2ContextError(error)]), expected);
}

/// Certificates that cannot be applied, with the replies of cardano-node 12.0.1 to seven
/// transactions on a test network: registered already, not registered (to delegate), no such pool,
/// DRep registered already, deposit one lovelace too high, not registered (to deregister), no such
/// pool to retire.
#[test]
fn a_certificate_is_refused_as_cardano_node_refuses_it() {
    let typed = |hash: &str| format!("{hash}00000000");
    let (tx, _) = refused("v3 direct deposits");
    for (error, expected) in [
        (
            VE::StakeKeyAlreadyRegistered {
                credential_hash: typed("78a1276e1f676519ee0e3301f246cecb742a922fdd0c3aca901f9e65"),
            },
            "8201820282008201820182028200581c78a1276e1f676519ee0e3301f246cecb742a922fdd0c3aca901f9e65",
        ),
        (
            VE::StakeKeyNotRegisteredForDelegation {
                credential_hash: typed("d1b0d6f27a2a7132a27d95c1fdd88faa0922194a5cc9651e0061192a"),
            },
            "8201820282008201820182038200581cd1b0d6f27a2a7132a27d95c1fdd88faa0922194a5cc9651e0061192a",
        ),
        (
            VE::DelegateePoolNotRegistered {
                pool_id: "ab".repeat(28),
            },
            "820182028200820182018206581cabababababababababababababababababababababababababababab",
        ),
        (
            VE::DRepAlreadyRegistered {
                credential_hash: typed("2eb9226f301a09ecb245f75308910cf859af26091a666c8c7350cd5a"),
            },
            "8201820282008201820382008200581c2eb9226f301a09ecb245f75308910cf859af26091a666c8c7350cd5a",
        ),
        (
            VE::StakeRegistrationDepositMismatch {
                declared: 2_000_001,
                expected: 2_000_000,
            },
            "820182028200820182018207821a001e84811a001e8480",
        ),
        (
            VE::StakeKeyNotRegisteredForDeregistration {
                credential_hash: typed("abeb2b52a05a5f6a8b25936499265e2398bb93ef777b4a167516d497"),
            },
            "8201820282008201820182038200581cabeb2b52a05a5f6a8b25936499265e2398bb93ef777b4a167516d497",
        ),
        (
            VE::StakePoolNotRegisteredForRetirement {
                pool_id: "58a333fc3df42e6b2dd24ae83648534bb38a8f06b70eb07c987d760c".into(),
            },
            "820182028200820182028200581c58a333fc3df42e6b2dd24ae83648534bb38a8f06b70eb07c987d760c",
        ),
    ] {
        let case = format!("{error:?}");
        assert_eq!(reply(&tx, vec![error]), format!("81820781{expected}"), "{case}");
    }
}

/// Withdrawals of a whole batch may come to more than a `Word64`; the sum is a `Coin`, which is an
/// `Integer` (`WithdrawalAmountsExceedingOriginalBalance`, cardano-ledger 12.0.1
/// `Dijkstra/Rules/Entities.hs`).
#[test]
fn withdrawals_over_the_balance_are_told_with_their_whole_sum() {
    let (tx, _) = refused("v3 direct deposits");
    let account = "e0".to_string() + &"11".repeat(28);
    let error = VE::WithdrawalsExceedAccountBalance {
        exceeded: vec![(account.clone(), 1 << 64, 7)],
    };
    let expected = format!("81820781820182028205a1581d{account}82c24901000000000000000007");
    assert_eq!(reply(&tx, vec![error]), expected);
}
