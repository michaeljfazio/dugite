//! Maps and sets keyed by `Credential`, `Voter` or a reward account encode in
//! the ledger's key order, not in dugite's container order.
//!
//! cardano-ledger `95b369053fd32422695a81fb7d5289d6dd35eee2`:
//!   * `Credential.hs:98-101`: `ScriptHashObj` is declared before `KeyHashObj`,
//!     so the derived `Ord` puts every script credential first.
//!   * `Procedures.hs:351-355`: `Voter` derives `Ord` over
//!     `CommitteeVoter | DRepVoter | StakePoolVoter`.
//!   * `Address.hs:183-187`: `AccountAddress` derives `Ord` over
//!     `(aaNetworkId, aaId)`; `BaseTypes.hs:885-888`: `Testnet | Mainnet`.
//!
//! These drive the REAL consumer: `encode_transaction_body`, whose output a
//! second implementation decodes and re-encodes (the node-diversity
//! cbor-decoding dataset says so for the same shapes).

use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::credentials::Credential;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::transaction::*;
use dugite_primitives::value::{Lovelace, Value};
use dugite_serialization::encode::encode_transaction_body;
use std::collections::BTreeMap;

fn body() -> TransactionBody {
    TransactionBody {
        inputs: vec![TransactionInput {
            transaction_id: Hash32::ZERO,
            index: 0,
        }],
        outputs: vec![TransactionOutput {
            address: Address::Enterprise(EnterpriseAddress {
                network: NetworkId::Testnet,
                payment: Credential::VerificationKey(Hash28::from_bytes([1; 28])),
            }),
            value: Value::lovelace(1_000_000),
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
        direct_deposits: BTreeMap::new(),
        guards: Vec::new(),
    }
}

fn acct(header: u8, fill: u8) -> Vec<u8> {
    let mut v = vec![header];
    v.extend_from_slice(&[fill; 28]);
    v
}

fn key(fill: u8) -> Credential {
    Credential::VerificationKey(Hash28::from_bytes([fill; 28]))
}

fn script(fill: u8) -> Credential {
    Credential::Script(Hash28::from_bytes([fill; 28]))
}

/// Walk a body map and hand the decoder positioned at the value of `want`.
fn at_key<'a>(bytes: &'a [u8], want: u64) -> minicbor::Decoder<'a> {
    let mut d = minicbor::Decoder::new(bytes);
    let n = d.map().unwrap().unwrap();
    for _ in 0..n {
        let k = d.u64().unwrap();
        if k == want {
            return d;
        }
        d.skip().unwrap();
    }
    panic!("body key {want} absent");
}

#[test]
fn withdrawals_encode_in_account_address_order() {
    // Raw bytes order: e0.. < e1.. < f0.. < f1.. (type nibble, then network).
    // Ledger order: network first, then Script < Key, then hash:
    //   testnet script, testnet key, mainnet script, mainnet key.
    let mut b = body();
    for (a, c) in [
        (acct(0xe1, 0x01), 1),
        (acct(0xf1, 0x02), 2),
        (acct(0xe0, 0x03), 3),
        (acct(0xf0, 0x04), 4),
        (acct(0xe0, 0x02), 5),
    ] {
        b.withdrawals.insert(a, Lovelace(c));
    }
    let enc = encode_transaction_body(&b);
    let mut d = at_key(&enc, 5);
    let n = d.map().unwrap().unwrap();
    let got: Vec<Vec<u8>> = (0..n)
        .map(|_| {
            let k = d.bytes().unwrap().to_vec();
            d.u64().unwrap();
            k
        })
        .collect();
    assert_eq!(
        got,
        vec![
            acct(0xf0, 0x04),
            acct(0xe0, 0x02),
            acct(0xe0, 0x03),
            acct(0xf1, 0x02),
            acct(0xe1, 0x01),
        ]
    );
}

#[test]
fn voting_procedures_encode_in_voter_order() {
    let action = GovActionId {
        transaction_id: Hash32::ZERO,
        action_index: 0,
    };
    let vp = || {
        let mut m = BTreeMap::new();
        m.insert(
            action.clone(),
            VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            },
        );
        m
    };
    let mut b = body();
    for v in [
        Voter::StakePool(Hash28::from_bytes([9; 28]).to_hash32_padded()),
        Voter::DRep(key(0x01)),
        Voter::DRep(script(0x02)),
        Voter::ConstitutionalCommittee(key(0x03)),
        Voter::ConstitutionalCommittee(script(0x04)),
    ] {
        b.voting_procedures.insert(v, vp());
    }
    let enc = encode_transaction_body(&b);
    let mut d = at_key(&enc, 19);
    let n = d.map().unwrap().unwrap();
    let mut tags = vec![];
    for _ in 0..n {
        d.array().unwrap();
        tags.push(d.u64().unwrap());
        d.skip().unwrap();
        d.skip().unwrap();
    }
    // CommitteeVoter script (1), key (0); DRepVoter script (3), key (2); pool (4).
    assert_eq!(tags, vec![1, 0, 3, 2, 4]);
}

fn proposal(action: GovAction) -> ProposalProcedure {
    ProposalProcedure {
        deposit: Lovelace(1),
        return_addr: acct(0xe0, 0xaa),
        gov_action: action,
        anchor: Anchor {
            url: "x".into(),
            data_hash: Hash32::ZERO,
        },
    }
}

#[test]
fn treasury_withdrawals_gov_action_encodes_in_account_address_order() {
    let mut w = BTreeMap::new();
    w.insert(acct(0xe0, 0x01), Lovelace(1));
    w.insert(acct(0xf0, 0x02), Lovelace(2));
    let mut b = body();
    b.proposal_procedures = vec![proposal(GovAction::TreasuryWithdrawals {
        withdrawals: w,
        policy_hash: None,
    })];
    let enc = encode_transaction_body(&b);
    let mut d = at_key(&enc, 20);
    d.tag().unwrap();
    d.array().unwrap();
    d.array().unwrap();
    d.skip().unwrap();
    d.skip().unwrap();
    d.array().unwrap();
    assert_eq!(d.u64().unwrap(), 2);
    let n = d.map().unwrap().unwrap();
    let got: Vec<u8> = (0..n)
        .map(|_| {
            let k = d.bytes().unwrap()[0];
            d.u64().unwrap();
            k
        })
        .collect();
    assert_eq!(got, vec![0xf0, 0xe0]);
}

#[test]
fn update_committee_gov_action_orders_both_collections() {
    let mut add = BTreeMap::new();
    add.insert(key(0x01), 10);
    add.insert(script(0x02), 11);
    let mut b = body();
    b.proposal_procedures = vec![proposal(GovAction::UpdateCommittee {
        prev_action_id: None,
        members_to_remove: vec![key(0x05), script(0x06), key(0x05)],
        members_to_add: add,
        threshold: Rational {
            numerator: 1,
            denominator: 2,
        },
    })];
    let enc = encode_transaction_body(&b);
    let mut d = at_key(&enc, 20);
    d.tag().unwrap();
    d.array().unwrap();
    d.array().unwrap();
    d.skip().unwrap();
    d.skip().unwrap();
    d.array().unwrap();
    assert_eq!(d.u64().unwrap(), 4);
    d.skip().unwrap(); // prev id
                       // `Set`: tag 258, script first, a repeated element once.
    assert_eq!(d.tag().unwrap().as_u64(), 258);
    let n = d.array().unwrap().unwrap();
    let removed: Vec<(u64, u8)> = (0..n)
        .map(|_| {
            d.array().unwrap();
            let t = d.u64().unwrap();
            (t, d.bytes().unwrap()[0])
        })
        .collect();
    assert_eq!(removed, vec![(1, 0x06), (0, 0x05)]);
    let n = d.map().unwrap().unwrap();
    let added: Vec<(u64, u8)> = (0..n)
        .map(|_| {
            d.array().unwrap();
            let t = d.u64().unwrap();
            let h = d.bytes().unwrap()[0];
            d.u64().unwrap();
            (t, h)
        })
        .collect();
    assert_eq!(added, vec![(1, 0x02), (0, 0x01)]);
}
