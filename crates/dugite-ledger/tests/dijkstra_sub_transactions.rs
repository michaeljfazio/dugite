//! Sub-transactions (body key 23), judged as cardano-ledger 12.0.1 does. The cases are those of its
//! own tests (`eras/dijkstra/impl/testlib/Test/Cardano/Ledger/Dijkstra/Imp`, named where they come
//! from) with their verdicts, each as the mempool and as a block sees it. Conway has no
//! transaction to compare them with: its decoder refuses the field.

#[path = "common/dijkstra_world.rs"]
mod world;

use dugite_ledger::state::{BlockValidationMode, DRepRegistration, LedgerState};
use dugite_ledger::utxo::UtxoLookup;
use dugite_ledger::validation::ValidationError;
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::network::NetworkId;
use dugite_primitives::time::{EpochNo, SlotNo};
use dugite_primitives::transaction::*;
use dugite_primitives::value::Lovelace;
use std::collections::BTreeMap;
use std::sync::Arc;
use world::*;

/// Every lovelace the ledger holds.
fn total(ledger: &LedgerState) -> u64 {
    let certs = &ledger.certs;
    let gov = &ledger.gov.governance;
    let outputs = ledger.utxo.utxo_set.iter();
    outputs.iter().map(|(_, o)| o.value.coin.0).sum::<u64>()
        + certs.reward_accounts.values().map(|b| b.0).sum::<u64>()
        + certs.stake_key_deposits.values().sum::<u64>()
        + certs.pool_deposits.values().sum::<u64>()
        + gov.dreps.values().map(|d| d.deposit.0).sum::<u64>()
        + gov
            .proposals
            .values()
            .map(|p| p.procedure.deposit.0)
            .sum::<u64>()
        + u64::try_from(ledger.utxo.epoch_fees.0 + ledger.utxo.pending_donations.0).unwrap()
}

/// Both ways accept it, no lovelace appears or goes, and a node that replays the block without
/// judging it gets the same state.
fn accepted(case: &str, edit: impl Fn(&mut World)) -> World {
    let mut before = World::new(Era::Dijkstra);
    edit(&mut before);
    before.finish();
    let after = judge_new(case, OK, &edit);
    assert_eq!(total(&before.ledger), total(&after.ledger), "{case}");
    let block = block_of(vec![before.tx.clone()]);
    let mode = BlockValidationMode::ApplyOnly;
    before.ledger.apply_block(&block, mode).unwrap();
    let state = |w: &World| {
        let mut utxo = w.ledger.utxo.utxo_set.iter();
        utxo.sort_by(|a, b| a.0.cmp(&b.0));
        let certs = &w.ledger.certs;
        let accounts: BTreeMap<_, _> = certs.reward_accounts.iter().collect();
        format!("{utxo:?} {accounts:?} {:?}", w.ledger.utxo.epoch_fees)
    };
    assert_eq!(state(&before), state(&after), "{case}");
    after
}

/// Both ways refuse it with `why` as a failure of a sub-transaction, and nothing of it is left. The
/// top level may fail with it, for it is judged too.
fn refused_in_sub(case: &str, why: &str, edit: impl Fn(&mut World)) {
    let world = refused(case, why, &edit);
    let error = world.mempool().unwrap_err();
    let of_sub = |f: &str| f.contains("in sub-transaction") && f.contains(why);
    assert!(error.split("; ").any(of_sub), "{case}: {error}");
}

fn refused(case: &str, why: &str, edit: impl Fn(&mut World)) -> World {
    let mut before = World::new(Era::Dijkstra);
    edit(&mut before);
    before.finish();
    let after = judge_new(case, why, &edit);
    let state = |w: &World| {
        let mut utxo = w.ledger.utxo.utxo_set.iter();
        utxo.sort_by(|a, b| a.0.cmp(&b.0));
        let certs = &w.ledger.certs;
        let accounts: BTreeMap<_, _> = certs.reward_accounts.iter().collect();
        let gov = &w.ledger.gov.governance;
        format!("{utxo:?} {accounts:?} {:?} {:?}", gov.dreps, gov.proposals)
    };
    assert_eq!(state(&before), state(&after), "{case}");
    after
}

fn native_ref(script: NativeScript) -> ScriptRef {
    ScriptRef::NativeScript {
        script,
        raw_cbor: None,
    }
}

fn nothing(_: &mut SubTransaction) {}

fn drep(seed: u8) -> impl Fn(&mut World) {
    move |w| {
        let registered = DRepRegistration {
            credential: key_cred(seed),
            deposit: Lovelace(2 * ADA),
            anchor: None,
            registered_epoch: EpochNo(0),
            drep_expiry: EpochNo(20),
            active: true,
            delegs: Default::default(),
        };
        let gov = Arc::make_mut(&mut w.ledger.gov.governance);
        gov.dreps
            .insert(key_cred(seed).to_typed_hash32(), registered);
    }
}

fn info(deposit: u64) -> ProposalProcedure {
    propose(GovAction::InfoAction, deposit)
}

fn propose(gov_action: GovAction, deposit: u64) -> ProposalProcedure {
    ProposalProcedure {
        deposit: Lovelace(deposit),
        return_addr: account(STAKER, 1),
        gov_action,
        anchor: Anchor {
            url: String::new(),
            data_hash: Hash32::ZERO,
        },
    }
}

const GOV_DEPOSIT: u64 = 3 * ADA;

/// STAKER has an account and is a DRep, and a proposal costs [`GOV_DEPOSIT`].
fn governed(w: &mut World) {
    w.staker(false);
    drep(STAKER)(w);
    w.params().gov_action_deposit = Lovelace(GOV_DEPOSIT);
    w.params().drep_deposit = Lovelace(2 * ADA);
}

fn proposed_by(sub: u8, index: u32) -> GovActionId {
    GovActionId {
        transaction_id: Hash32::from_bytes([0xE0 + sub; 32]),
        action_index: index,
    }
}

fn yes_on(id: GovActionId) -> BTreeMap<Voter, BTreeMap<GovActionId, VotingProcedure>> {
    vote(Vote::Yes, id)
}

fn vote(vote: Vote, id: GovActionId) -> BTreeMap<Voter, BTreeMap<GovActionId, VotingProcedure>> {
    let ballot = VotingProcedure { vote, anchor: None };
    BTreeMap::from([(
        Voter::DRep(key_cred(STAKER)),
        BTreeMap::from([(id, ballot)]),
    )])
}

fn withdraw_staker(sub: &mut SubTransaction, amount: u64) {
    sub.withdrawals.insert(account(STAKER, 1), Lovelace(amount));
}

fn deposit_staker(sub: &mut SubTransaction, amount: u64) {
    sub.direct_deposits
        .insert(account(STAKER, 1), Lovelace(amount));
}

fn deregister() -> Certificate {
    Certificate::ConwayStakeDeregistration {
        credential: key_cred(STAKER),
        refund: Lovelace(2 * ADA),
    }
}

fn register() -> Certificate {
    Certificate::ConwayStakeRegistration {
        credential: key_cred(STAKER),
        deposit: Lovelace(2 * ADA),
    }
}

fn input_of(sub: u8) -> TransactionInput {
    txin(OF_SUB + sub)
}

// ---- The UTxO (SubUtxoSpec, LedgerSpec L30-107) ---------------------------------------------

#[test]
fn sub_transactions_spend_and_create_under_their_own_ids() {
    let after = accepted("two and the top level", |w| {
        w.sub(&[], nothing);
        w.sub(&[], nothing);
    });
    let utxo = &after.ledger.utxo.utxo_set;
    for i in 0..2 {
        assert!(utxo.lookup(&input_of(i)).is_none());
        let id = Hash32::from_bytes([0xE0 + i; 32]);
        let created = utxo.lookup(&TransactionInput {
            transaction_id: id,
            index: 0,
        });
        assert_eq!(created.unwrap().value.coin.0, SUB_FUNDS);
    }
    assert!(utxo.lookup(&txin(FUND)).is_none());
}

#[test]
fn no_level_can_use_what_another_level_creates() {
    let created = TransactionInput {
        transaction_id: Hash32::from_bytes([0xE0; 32]),
        index: 0,
    };
    let spent = |sub: &mut SubTransaction| sub.inputs.push(created.clone());
    let read = |sub: &mut SubTransaction| sub.reference_inputs.push(created.clone());
    // It is in the UTxO that SUBUTXO asks (`Dijkstra/Rules/SubUtxo.hs` L247-248), and not in the
    // original one that UTXO asks for the inputs of every level (`Rules/Utxo.hs` L369-375).
    let after = refused("a sub spends it", "BadInputsUTxO", |w| {
        w.sub(&[], nothing);
        w.sub(&[], spent);
    });
    let error = after.mempool().unwrap_err();
    assert!(!error.contains("in sub-transaction"), "{error}");
    refused("a sub reads it", "BadInputsUTxO", |w| {
        w.sub(&[], nothing);
        w.sub(&[], read);
    });
    refused_in_sub("a sub spends it before", "BadInputsUTxO", |w| {
        w.sub(&[], |sub| {
            sub.inputs.push(TransactionInput {
                transaction_id: Hash32::from_bytes([0xE1; 32]),
                index: 0,
            })
        });
        w.sub(&[], nothing);
    });
    refused("the top level spends it", "BadInputsUTxO", |w| {
        w.sub(&[], nothing);
        w.body().inputs.push(created.clone());
    });
    refused_in_sub("also when phase 2 fails", "BadInputsUTxO", |w| {
        w.sub(&[], nothing);
        w.sub(&[], spent);
        w.phase_2_invalid();
    });
}

#[test]
fn an_input_is_spent_once() {
    refused_in_sub("two subs", "SubBadInputsUTxO", |w| {
        w.sub(&[], nothing);
        w.sub(&[], |sub| sub.inputs.push(input_of(0)));
    });
    refused("a sub and the top level", "BadInputsUTxO", |w| {
        w.sub(&[], nothing);
        w.body().inputs.push(input_of(0));
    });
    let after = accepted("one spends it, others read it", |w| {
        w.sub(&[], |sub| sub.reference_inputs = vec![input_of(0)]);
        w.sub(&[], |sub| sub.reference_inputs = vec![input_of(0)]);
        w.body().reference_inputs = vec![input_of(0)];
    });
    assert!(after.ledger.utxo.utxo_set.lookup(&input_of(0)).is_none());
    // `SubUtxoSpec`, "spending a collateral input in a sub-tx".
    accepted("a sub spends a collateral input", |w| {
        w.sub(&[], |sub| sub.inputs = vec![txin(COLLATERAL)]);
        w.legacy();
    });
}

#[test]
fn a_phase_2_invalid_transaction_leaves_nothing_of_its_sub_transactions() {
    let after = judge_new("two subs name one input", OK, |w| {
        governed(w);
        w.sub(&[STAKER], |sub| {
            withdraw_staker(sub, 7);
            sub.certificates = vec![deregister()];
            // `SubGovSpec`, "raises no SUBGOV failure"; nor does SUBENTITIES run.
            sub.proposal_procedures = vec![info(1)];
        });
        w.sub(&[], |sub| sub.inputs.push(input_of(0)));
        w.phase_2_invalid();
    });
    let utxo = &after.ledger.utxo.utxo_set;
    for kept in [input_of(0), input_of(1), txin(FUND)] {
        assert!(utxo.lookup(&kept).is_some());
    }
    assert!(utxo.lookup(&txin(COLLATERAL)).is_none());
    assert_eq!(after.balance(), Some(BALANCE));
    assert!(after.ledger.gov.governance.proposals.is_empty());

    accepted_spends_the_collateral_of_a_sub();
}

/// UTXO asks for the inputs of every level in the UTxO before the transaction, and for those the
/// top level spends in the one the sub-transactions leave (cardano-ledger 12.0.1
/// `Dijkstra/Rules/Utxo.hs` L369-378), each with a failure of its own.
#[test]
fn the_top_level_names_bad_inputs_twice() {
    let created = TransactionInput {
        transaction_id: Hash32::from_bytes([0xE0; 32]),
        index: 0,
    };
    let (gone, other) = (txin(0x77), txin(0x78));
    let told = |edit: &dyn Fn(&mut World)| {
        let world = refused("bad inputs", "BadInputsUTxO", |w| {
            w.sub(&[], nothing);
            edit(w);
        });
        let error = world.mempool().unwrap_err();
        let failures = error.split("; ");
        failures
            .filter_map(|f| f.strip_prefix("BadInputsUTxO: inputs not found in UTxO set: "))
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let named = |inputs: &[&TransactionInput]| {
        let names: Vec<_> = inputs.iter().map(|i| i.to_string()).collect();
        names.join(", ")
    };
    let spends = |input: &TransactionInput| {
        let input = input.clone();
        move |w: &mut World| w.body().inputs.push(input.clone())
    };
    // Not there at all: twice. Spent by the sub-transaction: after it. Created by it: before.
    assert_eq!(told(&spends(&gone)), [named(&[&gone]), named(&[&gone])]);
    assert_eq!(told(&spends(&input_of(0))), [named(&[&input_of(0)])]);
    assert_eq!(told(&spends(&created)), [named(&[&created])]);
    // What a level only reads, and what a sub-transaction spends, is asked for before.
    let all = told(&|w| {
        w.body().reference_inputs.push(gone.clone());
        w.sub(&[], |sub| sub.inputs.push(other.clone()));
    });
    assert_eq!(all, [named(&[&gone, &other])]);
    // What a sub-transaction only reads is asked for there alone: SUBUTXO has no such check
    // (`Dijkstra/Rules/SubUtxo.hs` L247-248), whatever the tag says.
    for valid in [true, false] {
        let read = refused("a sub reads what is not there", "BadInputsUTxO", |w| {
            w.sub(&[], |sub| sub.reference_inputs.push(gone.clone()));
            if !valid {
                w.phase_2_invalid();
            }
        });
        let error = read.mempool().unwrap_err();
        assert!(error.contains(&named(&[&gone])), "{error}");
        assert!(!error.contains("in sub-transaction"), "{error}");
    }
}

/// `SubUtxoSpec`, "spending a collateral input in a sub-tx in a phase-2 invalid transaction".
fn accepted_spends_the_collateral_of_a_sub() {
    judge_new("a sub names the collateral input", OK, |w| {
        w.sub(&[], |sub| sub.inputs = vec![txin(COLLATERAL)]);
        w.phase_2_invalid();
    });
}

#[test]
fn the_rules_for_one_body_hold_for_each() {
    type Edit = fn(&mut SubTransaction);
    let cases: [(&str, &str, Edit); 11] = [
        ("starts later", "not yet valid", |s| {
            s.validity_interval_start = Some(SlotNo(2))
        }),
        ("has ended", "TTL expired", |s| s.ttl = Some(SlotNo(1))),
        ("spends nothing", "No inputs", |s| s.inputs.clear()),
        ("spends what is not there", "BadInputsUTxO", |s| {
            s.inputs.push(txin(0x99))
        }),
        ("creates too little", "Output too small", |s| {
            s.outputs.push(output(key_cred(PAYER), 1))
        }),
        ("pays to another network", "network", |s| {
            let mut other = output(key_cred(PAYER), 2 * ADA);
            if let dugite_primitives::address::Address::Enterprise(a) = &mut other.address {
                a.network = NetworkId::Testnet;
            }
            s.outputs.push(other)
        }),
        ("names another network", "network", |s| {
            s.network_id = Some(0)
        }),
        ("names data it has not", "Auxiliary data hash", |s| {
            s.auxiliary_data_hash = Some(Hash32::ZERO)
        }),
        ("has data it does not name", "no auxiliary data hash", |s| {
            s.auxiliary_data = Some(data())
        }),
        ("names other data", "uxiliary", |s| {
            s.auxiliary_data = Some(AuxiliaryData {
                raw_cbor: Some(vec![0xa1, 1, 1]),
                ..data()
            });
            s.auxiliary_data_hash = Some(Hash32::ZERO)
        }),
        (
            "has an integrity hash for nothing",
            "Script data hash",
            |s| s.script_data_hash = Some(Hash32::ZERO),
        ),
    ];
    for (case, why, edit) in cases {
        // In the first or the last, and whatever the tag says.
        refused_in_sub(case, why, |w| {
            w.sub(&[], edit);
            w.sub(&[], nothing);
        });
        refused_in_sub(case, why, |w| {
            w.sub(&[], nothing);
            w.sub(&[], edit);
            w.phase_2_invalid();
        });
    }
    accepted("from this slot to the next", |w| {
        w.sub(&[], |sub| {
            sub.validity_interval_start = Some(SlotNo(1));
            sub.ttl = Some(SlotNo(2));
        });
    });
    // `SubUtxoSpec`, "one input listed as both a spend and a reference input".
    accepted("one input spent and read", |w| {
        w.sub(&[], |sub| sub.reference_inputs = sub.inputs.clone());
    });
}

fn data() -> AuxiliaryData {
    AuxiliaryData {
        metadata: BTreeMap::from([(1, TransactionMetadatum::Int(1))]),
        native_scripts: vec![],
        plutus_v1_scripts: vec![],
        plutus_v2_scripts: vec![],
        plutus_v3_scripts: vec![],
        plutus_v4_scripts: vec![],
        raw_cbor: None,
    }
}

/// `validateMetadata` (`Rules/SubUtxow.hs` L260) asks each sub-transaction for a hash that is that
/// of its auxiliary data, and for well-formed scripts in there.
#[test]
fn the_auxiliary_data_of_a_sub_transaction_is_judged() {
    let with = |scripts: [Vec<Vec<u8>>; 3]| {
        let [plutus_v1_scripts, plutus_v2_scripts, plutus_v3_scripts] = scripts;
        AuxiliaryData {
            plutus_v1_scripts,
            plutus_v2_scripts,
            plutus_v3_scripts,
            ..data()
        }
    };
    let received = |data: AuxiliaryData| AuxiliaryData {
        raw_cbor: Some(dugite_serialization::encode_auxiliary_data(&data)),
        ..data
    };
    let carries = |sub: &mut SubTransaction, data: AuxiliaryData| {
        let data = received(data);
        let hash = dugite_primitives::hash::blake2b_256(data.raw_cbor.as_ref().unwrap());
        sub.auxiliary_data_hash = Some(hash);
        sub.auxiliary_data = Some(data);
    };
    let good = || with([vec![v3(true)], vec![v3(true)], vec![v3(true)]]);
    accepted("metadata", |w| w.sub(&[], |sub| carries(sub, data())));
    accepted("scripts", |w| w.sub(&[], |sub| carries(sub, good())));
    refused_in_sub("the hash of other data", "uxiliary data hash", |w| {
        w.sub(&[], |sub| {
            carries(sub, good());
            sub.auxiliary_data = Some(received(data()));
        })
    });
    let bad = || vec![vec![1]];
    // PlutusV3 takes no bytes behind the script, the older two do.
    let long = || vec![[v3(true), vec![0]].concat()];
    accepted("bytes behind PlutusV1 and V2", |w| {
        w.sub(&[], |sub| carries(sub, with([long(), long(), vec![]])))
    });
    for scripts in [
        [bad(), vec![], vec![]],
        [vec![], bad(), vec![]],
        [vec![], vec![], bad()],
        [vec![], vec![], long()],
    ] {
        refused("a malformed script", "InvalidMetadata", |w| {
            w.sub(&[], |sub| carries(sub, with(scripts.clone())));
        });
        refused("a malformed script, in the last", "InvalidMetadata", |w| {
            w.sub(&[], nothing);
            w.sub(&[], |sub| carries(sub, with(scripts.clone())));
            w.phase_2_invalid();
        });
    }
}

/// `SubUtxoSpec`, "a sub-transaction larger than maxTxSize is rejected only by the top level rule".
#[test]
fn the_size_is_that_of_the_whole() {
    let size_with = |subs: usize| {
        let mut w = World::new(Era::Dijkstra);
        (0..subs).for_each(|_| w.sub(&[], nothing));
        w.finish();
        dugite_serialization::encode_transaction(&w.tx).len() as u64
    };
    let size = size_with(2);
    assert!(size > size_with(0) + 200);
    for (limit, verdict) in [(size, OK), (size - 1, "Transaction too large")] {
        let mut w = World::new(Era::Dijkstra);
        w.params().max_tx_size = limit;
        w.sub(&[], nothing);
        w.sub(&[], nothing);
        w.finish();
        w.tx.raw_cbor = Some(dugite_serialization::encode_transaction(&w.tx));
        for found in [w.mempool(), w.block().map_err(|e| format!("{e:?}"))] {
            match found {
                Ok(()) => assert_eq!(verdict, OK),
                Err(e) => assert!(verdict != OK && e.contains(verdict), "{e}"),
            }
        }
    }
}

// ---- Witnesses (SubUtxowSpec) ----------------------------------------------------------------

#[test]
fn a_sub_transaction_is_signed_over_its_own_id() {
    let mut w = World::new(Era::Dijkstra);
    w.sub(&[], nothing);
    w.finish();
    let sub = &mut w.tx.body.sub_transactions[0];
    sub.witness_set.vkey_witnesses = w.tx.witness_set.vkey_witnesses.clone();
    let error = w.mempool().unwrap_err();
    assert!(
        error.contains("in sub-transaction") && error.contains("signature verification failed"),
        "{error}"
    );
    // Another level's signature does not serve it either.
    w.tx.body.sub_transactions[0]
        .witness_set
        .vkey_witnesses
        .clear();
    let error = w.mempool().unwrap_err();
    assert!(error.contains("Missing VKey witness for input"), "{error}");
}

#[test]
fn a_sub_transaction_has_the_signatures_it_needs() {
    type Edit = fn(&mut SubTransaction);
    let cases: [(&str, u8, Edit); 6] = [
        ("deregistering", STAKER, |s| {
            withdraw_staker(s, BALANCE);
            s.certificates = vec![deregister()]
        }),
        ("withdrawing", STAKER, |s| withdraw_staker(s, 0)),
        ("a key guard", STAKER, |s| s.guards = vec![key_cred(STAKER)]),
        ("voting", STAKER, |s| {
            s.voting_procedures = yes_on(LIVE());
        }),
        ("a pool", OPERATOR, |s| {
            s.certificates = vec![Certificate::PoolRegistration(PoolParams {
                pool_owners: vec![],
                ..pool()
            })]
        }),
        ("a pool's owner", OWNER, |s| {
            s.certificates = vec![Certificate::PoolRegistration(PoolParams {
                operator: key_hash(PAYER),
                ..pool()
            })]
        }),
    ];
    for (case, signer, edit) in cases {
        let with = |signers: &'static [u8]| {
            move |w: &mut World| {
                governed(w);
                live(w);
                w.params().pool_deposit = Lovelace(5 * ADA);
                w.sub(signers, edit);
            }
        };
        refused_in_sub(case, "issing", with(&[]));
        match signer {
            STAKER => accepted(case, with(&[STAKER])),
            OPERATOR => accepted(case, with(&[OPERATOR])),
            _ => accepted(case, with(&[OWNER])),
        };
    }
}

/// An action that was there before.
#[allow(non_snake_case)]
fn LIVE() -> GovActionId {
    GovActionId {
        transaction_id: Hash32::from_bytes([0x99; 32]),
        action_index: 0,
    }
}

fn live(w: &mut World) {
    let gov = Arc::make_mut(&mut w.ledger.gov.governance);
    let state = dugite_ledger::state::ProposalState {
        procedure: info(GOV_DEPOSIT),
        proposed_epoch: EpochNo(0),
        expires_epoch: EpochNo(20),
        yes_votes: 0,
        no_votes: 0,
        abstain_votes: 0,
        submission_index: 0,
    };
    gov.proposals.insert(LIVE(), state);
}

// ---- Scripts (SubUtxowSpec, UtxowSpec L310-440) ----------------------------------------------

fn locked_in_sub(w: &mut World, script: &NativeScript) {
    let locked = output(Credential::Script(hash_of(script)), 5 * ADA);
    w.ledger.utxo.utxo_set.insert(txin(LOCKED), locked);
    w.sub(&[], |sub| sub.inputs.push(txin(LOCKED)));
}

fn spends_locked(w: &mut World, script: &NativeScript) {
    let locked = output(Credential::Script(hash_of(script)), 5 * ADA);
    w.ledger.utxo.utxo_set.insert(txin(LOCKED), locked);
    w.body().inputs.push(txin(LOCKED));
}

fn first_sub(w: &mut World) -> &mut SubTransaction {
    &mut w.body().sub_transactions[0]
}

#[test]
fn any_level_provides_a_native_script_to_any_other() {
    let script = native(true);
    type Provide = fn(&mut World, NativeScript);
    let by: [(&str, Provide); 6] = [
        ("its own witness", |w, s| {
            first_sub(w).witness_set.native_scripts.push(s)
        }),
        ("the top level's witness", |w, s| {
            w.tx.witness_set.native_scripts.push(s)
        }),
        ("a later sibling's witness", |w, s| {
            w.sub(&[], |sub| sub.witness_set.native_scripts.push(s))
        }),
        ("a sibling's output", |w, s| {
            let holder = output(key_cred(PAYER), 5 * ADA);
            let holder = with_script(holder, native_ref(s));
            w.sub(&[], |sub| sub.outputs.push(holder))
        }),
        ("the top level's output", |w, s| {
            w.create_with(native_ref(s))
        }),
        ("what the top level reads", |w, s| w.read(native_ref(s))),
    ];
    for (case, provide) in by {
        accepted(case, |w| {
            locked_in_sub(w, &script);
            provide(w, script.clone());
        });
        let failing = native(false);
        refused_in_sub(case, "Native script validation failed", |w| {
            locked_in_sub(w, &failing);
            provide(w, failing.clone());
        });
    }
    refused("nobody", "Missing script witness", |w| {
        locked_in_sub(w, &script);
    });
    accepted("a sub to the top level, by its witness", |w| {
        w.sub(&[], |s| s.witness_set.native_scripts.push(native(true)));
        spends_locked(w, &script);
    });
    accepted("a sub to the top level, by its output", |w| {
        let holder = output(key_cred(PAYER), 5 * ADA);
        let holder = with_script(holder, native_ref(native(true)));
        w.sub(&[], |sub| sub.outputs.push(holder));
        spends_locked(w, &script);
    });
}

#[test]
fn a_witness_script_is_needed_and_is_nowhere_else() {
    refused("nobody needs a sub's", "Extraneous script", |w| {
        w.sub(&[], |s| s.witness_set.native_scripts.push(native(true)));
    });
    // `UtxowSpec`, "witnessed by a sub-transaction".
    refused("an output has it too", "Extraneous script", |w| {
        locked_in_sub(w, &native(true));
        first_sub(w).witness_set.native_scripts.push(native(true));
        w.create_with(native_ref(native(true)));
    });
}

#[test]
fn a_script_is_evaluated_on_the_level_that_needs_it() {
    let after_1 = NativeScript::InvalidBefore(SlotNo(1));
    refused_in_sub("the bound is the top level's", "Native script", |w| {
        locked_in_sub(w, &after_1);
        first_sub(w)
            .witness_set
            .native_scripts
            .push(after_1.clone());
        w.body().validity_interval_start = Some(SlotNo(1));
    });
    accepted("the bound is its own", |w| {
        locked_in_sub(w, &after_1);
        let sub = first_sub(w);
        sub.witness_set.native_scripts.push(after_1.clone());
        sub.validity_interval_start = Some(SlotNo(1));
    });
    let signed = NativeScript::ScriptPubkey(key_cred(STAKER).to_hash().to_hash32_padded());
    refused_in_sub("the top level signs", "Native script", |w| {
        locked_in_sub(w, &signed);
        first_sub(w).witness_set.native_scripts.push(signed.clone());
        w.signers.push(STAKER);
    });
    let guarded = NativeScript::RequireGuard(key_cred(STAKER));
    refused_in_sub("the top level has the guard", "Native script", |w| {
        locked_in_sub(w, &guarded);
        first_sub(w)
            .witness_set
            .native_scripts
            .push(guarded.clone());
        w.body().guards = vec![key_cred(STAKER)];
        w.signers.push(STAKER);
    });
    accepted("it has the guard", |w| {
        let locked = output(Credential::Script(hash_of(&guarded)), 5 * ADA);
        w.ledger.utxo.utxo_set.insert(txin(LOCKED), locked);
        w.sub(&[STAKER], |sub| {
            sub.inputs.push(txin(LOCKED));
            sub.witness_set.native_scripts.push(guarded.clone());
            sub.guards = vec![key_cred(STAKER)];
        });
    });
}

#[test]
fn plutus_before_v4_runs_at_the_top_level_only() {
    let locked = |w: &mut World| {
        let mut locked = output(Credential::Script(v3_hash(true)), 5 * ADA);
        locked.datum = OutputDatum::InlineDatum {
            data: PlutusData::Integer(0.into()),
            raw_cbor: None,
        };
        w.ledger.utxo.utxo_set.insert(txin(LOCKED), locked);
    };
    let of_v3 = "needs a script of PlutusV3";
    refused_in_sub("without a redeemer", of_v3, |w| {
        locked(w);
        w.sub(&[], |s| s.inputs.push(txin(LOCKED)));
        first_sub(w).witness_set.plutus_v3_scripts.push(v3(true));
    });
    refused_in_sub("from another level", of_v3, |w| {
        locked(w);
        w.sub(&[], |s| s.inputs.push(txin(LOCKED)));
        w.read(ScriptRef::PlutusV3(v3(true)));
    });
    refused_in_sub("whatever the tag says", of_v3, |w| {
        locked(w);
        w.sub(&[], |s| s.inputs.push(txin(LOCKED)));
        first_sub(w).witness_set.plutus_v3_scripts.push(v3(true));
        w.phase_2_invalid();
    });
    refused_in_sub("a redeemer for nothing", "Extra redeemer", |w| {
        w.sub(&[], |s| {
            s.witness_set.plutus_v3_scripts.push(v3(true));
            s.witness_set.redeemers.push(Redeemer {
                tag: RedeemerTag::Spend,
                index: 9,
                data: PlutusData::Integer(0.into()),
                ex_units: ExUnits { mem: 0, steps: 0 },
            })
        });
        w.body().collateral = vec![txin(COLLATERAL)];
    });
    // It can hold the script that the top level runs.
    accepted("a sub's witness for the top level", |w| {
        w.sub(&[], |s| s.witness_set.plutus_v3_scripts.push(v3(true)));
        w.mint(v3_hash(true));
        w.redeem(RedeemerTag::Mint);
    });
    accepted("what a sub reads, for the top level", |w| {
        w.read(ScriptRef::PlutusV3(v3(true)));
        w.body().reference_inputs.clear();
        w.sub(&[], |s| s.reference_inputs = vec![txin(READ)]);
        w.mint(v3_hash(true));
        w.redeem(RedeemerTag::Mint);
    });
    accepted("what a sub creates, for the top level", |w| {
        let holder = output(key_cred(PAYER), 5 * ADA);
        let holder = with_script(holder, ScriptRef::PlutusV3(v3(true)));
        w.sub(&[], |s| s.outputs.push(holder));
        w.mint(v3_hash(true));
        w.redeem(RedeemerTag::Mint);
    });
}

#[test]
fn a_sub_transaction_requires_guards_of_the_top_level() {
    let datum = || Some(PlutusData::Integer(0.into()));
    let requires = |guard: Credential, datum: Option<PlutusData>| {
        move |w: &mut World| {
            let entry = (guard.clone(), datum.clone());
            w.sub(&[], |s| s.required_top_level_guards = vec![entry]);
        }
    };
    let key = key_cred(STAKER);
    refused(
        "not there",
        "MissingRequiredGuards",
        requires(key.clone(), None),
    );
    refused("the sub's own", "MissingRequiredGuards", |w| {
        w.sub(&[STAKER], |s| {
            s.required_top_level_guards = vec![(key_cred(STAKER), None)];
            s.guards = vec![key_cred(STAKER)];
        });
    });
    accepted("there", |w| {
        requires(key.clone(), None)(w);
        w.body().guards = vec![key.clone()];
        w.signers.push(STAKER);
    });
    refused_in_sub("a key with a datum", "MalformedGuardDatums", |w| {
        requires(key.clone(), datum())(w);
        w.body().guards = vec![key.clone()];
        w.signers.push(STAKER);
    });
    let script = Credential::Script(native_hash(true));
    refused_in_sub("a native script with one", "MalformedGuardDatums", |w| {
        requires(script.clone(), datum())(w);
        w.body().guards = vec![script.clone()];
        w.tx.witness_set.native_scripts.push(native(true));
    });
    accepted("a native script", |w| {
        requires(script.clone(), None)(w);
        w.body().guards = vec![script.clone()];
        w.tx.witness_set.native_scripts.push(native(true));
    });
}

/// The set of what is unspent, that counts how often one output is asked for.
struct Counting<'a> {
    utxo: &'a dyn UtxoLookup,
    counted: TransactionInput,
    lookups: std::cell::Cell<usize>,
}

impl UtxoLookup for Counting<'_> {
    fn lookup(&self, input: &TransactionInput) -> Option<TransactionOutput> {
        if *input == self.counted {
            self.lookups.set(self.lookups.get() + 1);
        }
        self.utxo.lookup(input)
    }
}

/// The scripts of all levels are collected for a transaction and not again for each
/// sub-transaction (`scriptsProvided`, `UTxO.hs:180-187`): what the top level reads is asked for as
/// often with one sub-transaction as with twelve, each of which requires a guard.
#[test]
fn the_scripts_of_all_levels_are_collected_once() {
    let lookups = |subs: usize| {
        let mut w = World::new(Era::Dijkstra);
        let guard = Credential::Script(native_hash(true));
        for _ in 0..subs {
            w.sub(&[], |s| {
                s.required_top_level_guards = vec![(guard.clone(), None)]
            });
        }
        w.body().guards = vec![guard];
        w.read(native_ref(native(true)));
        w.finish();
        assert_eq!(w.mempool(), Ok(()));
        let counting = Counting {
            utxo: &w.ledger.utxo.utxo_set,
            counted: w.tx.body.reference_inputs[0].clone(),
            lookups: Default::default(),
        };
        dugite_ledger::validation::validate_transaction_with_context(
            &w.tx,
            &counting,
            &w.ledger.epochs.protocol_params,
            1,
            600,
            Some(&w.ledger.slot_config),
            w.ledger.mempool_validation_context(),
        )
        .unwrap();
        counting.lookups.get()
    };
    let with_one = lookups(1);
    assert!(with_one > 0);
    assert_eq!(lookups(12), with_one);
}

// ---- Datums (UtxowSpec L225-309, SubUtxowSpec) -----------------------------------------------

#[test]
fn the_top_level_may_carry_the_datums_of_all_levels() {
    let of = |n: i32| PlutusData::Integer(n.into());
    let hash =
        |n| dugite_primitives::hash::blake2b_256(&dugite_serialization::encode_plutus_data(&of(n)));
    let holding = |n| {
        let mut holder = output(key_cred(PAYER), 5 * ADA);
        holder.datum = OutputDatum::DatumHash(hash(n));
        holder
    };
    let carries = |w: &mut World| {
        w.v3_runs = true;
        w.tx.witness_set.plutus_data = vec![of(1)];
    };
    let extra = "Extra (unreferenced) datum";
    // A script that needs none of them makes it legacy mode.
    for legacy in [false, true] {
        let case = |w: &mut World| {
            if legacy {
                w.legacy();
            } else {
                // No script runs, so the integrity hash covers no cost model.
                w.v3_runs = false;
                let datums = &w.tx.witness_set.plutus_data;
                let models = &w.ledger.epochs.protocol_params.cost_models;
                let hash = dugite_serialization::compute_script_data_hash(
                    &[],
                    datums,
                    models,
                    false,
                    false,
                    false,
                    None,
                    None,
                    true,
                );
                w.tx.body.script_data_hash = Some(hash);
            }
        };
        let output_of_a_sub = |w: &mut World| {
            w.sub(&[], |s| s.outputs.push(holding(1)));
            carries(w);
            case(w);
        };
        let read_by_a_sub = |w: &mut World| {
            w.ledger.utxo.utxo_set.insert(txin(READ), holding(1));
            w.sub(&[], |s| s.reference_inputs = vec![txin(READ)]);
            carries(w);
            case(w);
        };
        if legacy {
            refused("an output, legacy mode", extra, output_of_a_sub);
            refused("a reference, legacy mode", extra, read_by_a_sub);
        } else {
            accepted("an output", output_of_a_sub);
            accepted("a reference", read_by_a_sub);
        }
        refused("of an input a sub spends", extra, |w| {
            w.ledger.utxo.utxo_set.insert(txin(READ), holding(1));
            w.sub(&[], |s| s.inputs.push(txin(READ)));
            carries(w);
            case(w);
        });
        accepted("its own", |w| {
            w.sub(&[], nothing);
            w.body().outputs.push(holding(1));
            carries(w);
            case(w);
        });
    }
}

#[test]
fn a_sub_transaction_carries_its_own_datums_only() {
    let datum = PlutusData::Integer(1.into());
    let hash =
        dugite_primitives::hash::blake2b_256(&dugite_serialization::encode_plutus_data(&datum));
    let mut holder = output(key_cred(PAYER), 5 * ADA);
    holder.datum = OutputDatum::DatumHash(hash);
    let carries = |w: &mut World, sub: &mut SubTransaction| {
        let models = &w.ledger.epochs.protocol_params.cost_models;
        let datums = std::slice::from_ref(&datum);
        sub.witness_set.plutus_data = datums.to_vec();
        sub.script_data_hash = Some(dugite_serialization::compute_script_data_hash(
            &[],
            datums,
            models,
            false,
            false,
            false,
            None,
            None,
            true,
        ));
    };
    accepted("its own output's", |w| {
        w.sub(&[], |s| s.outputs.push(holder.clone()));
        let mut sub = w.body().sub_transactions.remove(0);
        carries(w, &mut sub);
        w.body().sub_transactions.push(sub);
    });
    refused_in_sub("the top level's", "Extra (unreferenced) datum", |w| {
        w.sub(&[], nothing);
        w.body().outputs.push(holder.clone());
        let mut sub = w.body().sub_transactions.remove(0);
        carries(w, &mut sub);
        w.body().sub_transactions.push(sub);
    });
}

// ---- Accounts (EntitiesSpec) -----------------------------------------------------------------

/// Balance the top level against STAKER's account, as `sub` left it.
fn with_top(top: Option<u64>, legacy: bool, subs: &[u64]) -> impl Fn(&mut World) + '_ {
    move |w| {
        w.staker(false);
        for amount in subs {
            w.sub(&[STAKER], |s| withdraw_staker(s, *amount));
        }
        if let Some(amount) = top {
            w.withdraw(amount);
        }
        if legacy {
            w.legacy();
        }
    }
}

#[test]
fn withdrawals_of_one_account_at_several_levels() {
    let exceeds = "WithdrawalsExceedAccountBalance";
    let not_drained = "IncompleteWithdrawals";
    let b = BALANCE;
    // The top level's, the subs', and the verdict without and with legacy mode.
    type Case<'a> = (&'a str, Option<u64>, &'a [u64], &'a str, &'a str);
    let cases: [Case; 11] = [
        ("exactly what is left", Some(b - 7), &[7], OK, OK),
        ("less than what is left", Some(b - 8), &[7], OK, not_drained),
        ("zero", Some(0), &[7], OK, OK),
        ("a sub takes all", None, &[b], OK, OK),
        ("three levels", Some(5), &[6, 7], OK, not_drained),
        (
            "one more than what is left",
            Some(b - 6),
            &[7],
            exceeds,
            not_drained,
        ),
        ("two subs too much", Some(0), &[b, 1], exceeds, exceeds),
        ("two subs too much, alone", None, &[b, 1], exceeds, exceeds),
        ("one sub too much", Some(1), &[b + 1], exceeds, exceeds),
        (
            "the top level too much",
            Some(b + 1),
            &[1],
            exceeds,
            not_drained,
        ),
        (
            "the top level alone too much",
            Some(b + 1),
            &[],
            exceeds,
            not_drained,
        ),
    ];
    for (case, top, subs, normal, in_legacy_mode) in cases {
        for (legacy, verdict) in [(false, normal), (true, in_legacy_mode)] {
            let edit = with_top(top, legacy, subs);
            if verdict == OK {
                let after = accepted(case, edit);
                let taken = top.unwrap_or(0) + subs.iter().sum::<u64>();
                assert_eq!(after.balance(), Some(b - taken), "{case}");
            } else {
                refused(case, verdict, edit);
            }
        }
    }
}

#[test]
fn an_account_must_be_there_before_the_transaction_and_when_its_turn_comes() {
    let missing = "WithdrawalsMissingAccounts";
    refused_in_sub("a sub, of an unregistered account", missing, |w| {
        w.sub(&[STAKER], |s| withdraw_staker(s, 0));
    });
    for legacy in [false, true] {
        let mode = |w: &mut World| {
            if legacy {
                w.legacy()
            }
        };
        refused_in_sub("a sub, after one deregistered it", missing, |w| {
            w.staker(false);
            w.sub(&[STAKER], |s| {
                withdraw_staker(s, BALANCE);
                s.certificates = vec![deregister()];
            });
            w.sub(&[STAKER], |s| withdraw_staker(s, 0));
            mode(w);
        });
        refused("the top level, after a sub deregistered it", missing, |w| {
            w.staker(false);
            w.sub(&[STAKER], |s| {
                withdraw_staker(s, BALANCE);
                s.certificates = vec![deregister()];
            });
            w.withdraw(0);
            mode(w);
        });
        // Registered and funded by the transaction itself.
        refused_in_sub("a sub, of an account a sub registered", missing, |w| {
            w.sub(&[STAKER], |s| {
                s.certificates = vec![register()];
                deposit_staker(s, 5);
            });
            w.sub(&[STAKER], |s| withdraw_staker(s, 5));
            mode(w);
        });
        let of_top = |w: &mut World| {
            w.sub(&[STAKER], |s| {
                s.certificates = vec![register()];
                deposit_staker(s, 5);
            });
            w.withdraw(5);
            mode(w);
        };
        if legacy {
            let after = accepted("the top level, in legacy mode", of_top);
            assert_eq!(after.balance(), Some(0));
        } else {
            let never_there = "WithdrawalAccountsMissingFromOriginal";
            refused("the top level", never_there, of_top);
        }
    }
}

#[test]
fn a_direct_deposit_does_not_pay_for_a_withdrawal() {
    let exceeds = "WithdrawalsExceedAccountBalance";
    refused("of a later sub", exceeds, |w| {
        w.staker(false);
        w.sub(&[], |s| deposit_staker(s, 5));
        w.sub(&[STAKER], |s| withdraw_staker(s, BALANCE + 5));
    });
    let of_top = |legacy: bool| {
        move |w: &mut World| {
            w.staker(false);
            w.sub(&[], |s| deposit_staker(s, 5));
            w.withdraw(BALANCE + 5);
            if legacy {
                w.legacy();
            }
        }
    };
    refused("of the top level", exceeds, of_top(false));
    let after = accepted("of the top level, in legacy mode", of_top(true));
    assert_eq!(after.balance(), Some(0));
}

#[test]
fn deposits_of_all_levels_arrive() {
    let after = accepted("three levels", |w| {
        w.staker(false);
        w.sub(&[STAKER], |s| {
            withdraw_staker(s, 10);
            deposit_staker(s, 3);
        });
        w.sub(&[], |s| deposit_staker(s, 4));
        w.body()
            .direct_deposits
            .insert(account(STAKER, 1), Lovelace(5));
    });
    assert_eq!(after.balance(), Some(BALANCE - 10 + 3 + 4 + 5));
    refused_in_sub("to an account that is not there", "DirectDeposit", |w| {
        w.sub(&[], |s| deposit_staker(s, 4));
    });
    // `EntitiesSpec` L454: the network of both.
    refused_in_sub("to another network", "WrongNetwork", |w| {
        w.staker(false);
        w.sub(&[], |s| {
            s.direct_deposits.insert(account(STAKER, 0), Lovelace(4));
        });
    });
    refused_in_sub("from another network", "etwork", |w| {
        w.staker(false);
        w.sub(&[STAKER], |s| {
            s.withdrawals.insert(account(STAKER, 0), Lovelace(0));
        });
    });
}

#[test]
fn each_level_sees_the_balance_the_ones_before_it_left() {
    let exactly = |amount| {
        let interval = AccountBalanceInterval::exactly(Lovelace(amount));
        vec![(account(STAKER, 1), interval)]
    };
    let with = |first: u64, second: u64, top: u64, starting: u64| {
        move |w: &mut World| {
            w.staker(false);
            w.sub(&[STAKER], |s| {
                withdraw_staker(s, 10);
                deposit_staker(s, 3);
                s.account_balance_intervals = exactly(first);
            });
            w.sub(&[STAKER], |s| {
                withdraw_staker(s, 20);
                s.account_balance_intervals = exactly(second);
            });
            w.withdraw(1);
            let body = w.body();
            body.account_balance_intervals = exactly(top);
            body.starting_account_balance_intervals = exactly(starting);
        }
    };
    let b = BALANCE;
    let outside = "BalancesOutside";
    accepted("all", with(b, b - 7, b - 27, b));
    refused_in_sub("the first", outside, with(b - 7, b - 7, b - 27, b));
    refused_in_sub("the second", outside, with(b, b, b - 27, b));
    refused("the top level", outside, with(b, b - 7, b, b));
    refused("the start", outside, with(b, b - 7, b - 27, b - 27));
}

// ---- Certificates (SubDelegSpec, SubPoolSpec, SubGovCertSpec, PoolSpec L924-938) --------------

#[test]
fn certificates_of_one_account_at_several_levels() {
    let registered = |c: Vec<Certificate>| move |s: &mut SubTransaction| s.certificates = c.clone();
    refused_in_sub("registered already", "lready registered", |w| {
        w.staker(false);
        w.sub(&[STAKER], registered(vec![register()]));
    });
    refused_in_sub("registered by two subs", "lready registered", |w| {
        w.sub(&[STAKER], registered(vec![register()]));
        w.sub(&[STAKER], registered(vec![register()]));
    });
    refused(
        "registered by a sub and the top level",
        "lready registered",
        |w| {
            w.sub(&[STAKER], registered(vec![register()]));
            w.body().certificates = vec![register()];
            w.signers.push(STAKER);
        },
    );
    refused_in_sub("not registered", "not registered", |w| {
        w.sub(&[STAKER], registered(vec![deregister()]));
    });
    refused_in_sub("deregistered by two subs", "not registered", |w| {
        w.staker(false);
        w.sub(&[STAKER], |s| {
            withdraw_staker(s, BALANCE);
            s.certificates = vec![deregister()];
        });
        w.sub(&[STAKER], registered(vec![deregister()]));
    });
    refused_in_sub("with a balance", "alance", |w| {
        w.staker(false);
        w.sub(&[STAKER], registered(vec![deregister()]));
    });
    refused_in_sub("a wrong deposit", "eposit", |w| {
        w.sub(&[STAKER], |s| {
            s.certificates = vec![Certificate::ConwayStakeRegistration {
                credential: key_cred(STAKER),
                deposit: Lovelace(3 * ADA),
            }]
        });
    });
    refused_in_sub("a wrong refund", "efund", |w| {
        w.staker(false);
        w.sub(&[STAKER], |s| {
            withdraw_staker(s, BALANCE);
            s.certificates = vec![Certificate::ConwayStakeDeregistration {
                credential: key_cred(STAKER),
                refund: Lovelace(3 * ADA),
            }]
        });
    });
    refused("a deposit after the withdrawal", "alance", |w| {
        w.staker(false);
        w.sub(&[STAKER], |s| {
            withdraw_staker(s, BALANCE);
            deposit_staker(s, 1);
        });
        w.deregister();
    });
    // `UtxoSpec` L318, "refunds deposits that are paid earlier in the same batch".
    let after = accepted("registered, gone, back and gone", |w| {
        w.sub(&[STAKER], registered(vec![register()]));
        w.sub(&[STAKER], registered(vec![deregister(), register()]));
        w.deregister();
    });
    assert_eq!(after.balance(), None);
    refused_in_sub("to a pool that is not there", "pool", |w| {
        w.staker(false);
        w.sub(&[STAKER], |s| {
            s.certificates = vec![Certificate::StakeDelegation {
                credential: key_cred(STAKER),
                pool_hash: key_hash(OPERATOR),
            }]
        });
    });
}

fn registers(params: PoolParams) -> impl Fn(&mut SubTransaction) {
    move |s| s.certificates = vec![Certificate::PoolRegistration(params.clone())]
}

#[test]
fn pools_of_sub_transactions() {
    let same_vrf = PoolParams {
        operator: key_hash(PAYER),
        ..pool()
    };
    let cheap = |w: &mut World| w.params().pool_deposit = Lovelace(5 * ADA);
    let all: &[u8] = &[OPERATOR, OWNER];
    // `UtxoSpec` L77-115: one deposit for each new pool, whoever registers it.
    let after = accepted("one pool at three levels", |w| {
        cheap(w);
        w.sub(all, registers(pool()));
        w.sub(all, registers(costlier()));
        w.register(pool());
        w.signers.push(OWNER);
    });
    let certs = &after.ledger.certs;
    assert_eq!(certs.pool_deposits[&key_hash(OPERATOR)], 5 * ADA);
    assert_eq!(certs.pool_params[&key_hash(OPERATOR)].cost, pool().cost);
    assert_eq!(
        certs.future_pool_params[&key_hash(OPERATOR)].cost,
        pool().cost
    );

    refused_in_sub("the VRF key of another sub's pool", "VRF", |w| {
        cheap(w);
        w.sub(all, registers(pool()));
        w.sub(all, registers(same_vrf.clone()));
    });
    refused("the VRF key of a sub's pool", "VRF", |w| {
        cheap(w);
        w.sub(all, registers(pool()));
        w.register(same_vrf.clone());
        w.signers.push(OWNER);
    });
    // `SubPoolSpec` L212: a second re-registration releases the key of the first.
    let with_vrf = |operator: u8, vrf: u8| PoolParams {
        operator: key_hash(operator),
        vrf_keyhash: Hash32::from_bytes([vrf; 32]),
        ..pool()
    };
    accepted("a key that a sub claimed and another gave up", |w| {
        cheap(w);
        w.registered_pool();
        w.sub(all, registers(with_vrf(OPERATOR, 0x71)));
        w.sub(all, registers(with_vrf(OPERATOR, 0x72)));
        w.register(with_vrf(PAYER, 0x71));
        w.signers.push(OWNER);
    });
    refused("a key that waits", "VRF", |w| {
        cheap(w);
        w.registered_pool();
        w.sub(all, registers(with_vrf(OPERATOR, 0x71)));
        w.register(with_vrf(PAYER, 0x71));
        w.signers.push(OWNER);
    });
    refused_in_sub("retires a pool that is not there", "ool", |w| {
        w.sub(&[OPERATOR], |s| {
            s.certificates = vec![Certificate::PoolRetirement {
                pool_hash: key_hash(OPERATOR),
                epoch: 1,
            }]
        });
    });
    // `PoolSpec` L924 and L938: owners sign what discards an update of a sub before.
    let owner = "VKey witness for certificate";
    let discards = |w: &mut World| {
        w.registered_pool();
        w.sub(&[OPERATOR, OWNER], registers(costlier()));
    };
    refused("the top level discards it", owner, |w| {
        discards(w);
        w.register(pool());
    });
    accepted("the top level discards it, signed", |w| {
        discards(w);
        w.register(pool());
        w.signers.push(OWNER);
    });
    refused_in_sub("a later sub discards it", owner, |w| {
        discards(w);
        w.sub(&[OPERATOR], registers(pool()));
    });
}

/// `operator`'s pool with the VRF key and the BLS key of `seed`, and the proof of `proof_of`'s.
fn bls_pool(operator: u8, seed: u8, proof_of: u8) -> PoolParams {
    let key = |seed: u8| dugite_crypto::leios::key_with_proof(&[seed; 32]);
    PoolParams {
        operator: key_hash(operator),
        vrf_keyhash: Hash32::from_bytes([operator; 32]),
        bls_key: Some(PoolBlsKey {
            public_key: key(seed).0,
            possession_proof: key(proof_of).1,
        }),
        ..pool()
    }
}

/// `Dijkstra/Rules/Pool.hs` L230-335, which SUBPOOL runs too (`SubPool.hs` L83): a pool proves that
/// it has its BLS key, and no other pool has it, at any level.
#[test]
fn bls_keys_of_pools_at_every_level() {
    use dugite_ledger::state::RegisteredBlsKey;
    const TAKEN: &str = "BlsKeyAlreadyRegistered";
    const NO_PROOF: &str = "BlsKeyInvalidProofOfPossession";
    let all: &[u8] = &[OPERATOR, OWNER];
    let cheap = |w: &mut World| w.params().pool_deposit = Lovelace(5 * ADA);
    let top = |w: &mut World, params: PoolParams| {
        w.register(params);
        w.signers.push(OWNER);
    };
    let key_of = |params: &PoolParams| params.bls_key.as_ref().unwrap().public_key.clone();
    let hash =
        |seed| dugite_crypto::leios::hash_public_key(&key_of(&bls_pool(OPERATOR, seed, seed)));
    let known = |w: &World, seeds: &[u8]| {
        let want: std::collections::HashSet<Hash32> = seeds.iter().map(|s| hash(*s)).collect();
        let held: std::collections::HashSet<Hash32> =
            w.ledger.certs.bls_key_hashes.iter().copied().collect();
        assert_eq!(held, want);
    };

    // A new pool has its key at once, with the age of this epoch.
    let in_sub = accepted("in a sub", |w| {
        cheap(w);
        w.sub(all, registers(bls_pool(OPERATOR, 1, 1)));
    });
    let at_top = accepted("at the top level", |w| {
        cheap(w);
        top(w, bls_pool(OPERATOR, 1, 1));
    });
    for w in [&in_sub, &at_top] {
        let active = RegisteredBlsKey::Active {
            public_key: key_of(&bls_pool(OPERATOR, 1, 1)),
            registered_in: w.ledger.epoch,
        };
        let pool = &w.ledger.certs.pool_params[&key_hash(OPERATOR)];
        assert_eq!(pool.bls_key, Some(active));
        known(w, &[1]);
    }
    // The next parameters of a pool have it as the certificate has it.
    let again = accepted("another key, then the first again", |w| {
        cheap(w);
        w.registered_as(&bls_pool(OPERATOR, 1, 1));
        w.sub(all, registers(bls_pool(OPERATOR, 2, 2)));
        w.sub(all, registers(bls_pool(OPERATOR, 2, 2)));
        top(w, bls_pool(OPERATOR, 1, 1));
    });
    let waits = &again.ledger.certs.future_pool_params[&key_hash(OPERATOR)];
    let future = bls_pool(OPERATOR, 1, 1)
        .bls_key
        .map(RegisteredBlsKey::Future);
    assert_eq!(waits.bls_key, future);
    known(&again, &[1]);

    let infinity = |size: usize| [&[0x40u8][..], &vec![0; size - 1]].concat();
    let mut no_point = bls_pool(OPERATOR, 1, 1);
    no_point.bls_key = Some(PoolBlsKey {
        public_key: infinity(PoolBlsKey::PUBLIC_KEY_SIZE),
        possession_proof: infinity(PoolBlsKey::POSSESSION_PROOF_SIZE),
    });
    for bad in [bls_pool(OPERATOR, 1, 2), no_point] {
        refused_in_sub("no proof, in a sub", NO_PROOF, |w| {
            cheap(w);
            w.sub(all, registers(bad.clone()));
        });
        refused("no proof, at the top level", NO_PROOF, |w| {
            cheap(w);
            top(w, bad.clone());
        });
    }
    // CERTS does not run for it.
    let invalid = judge_new("no proof, phase-2-invalid", OK, |w| {
        cheap(w);
        w.sub(all, registers(bls_pool(OPERATOR, 1, 2)));
        top(w, bls_pool(OPERATOR, 1, 2));
        w.phase_2_invalid();
    });
    known(&invalid, &[]);

    refused_in_sub("the key of another sub's pool", TAKEN, |w| {
        cheap(w);
        w.sub(all, registers(bls_pool(OPERATOR, 1, 1)));
        w.sub(all, registers(bls_pool(PAYER, 1, 1)));
    });
    refused("the key of a sub's pool", TAKEN, |w| {
        cheap(w);
        w.sub(all, registers(bls_pool(OPERATOR, 1, 1)));
        top(w, bls_pool(PAYER, 1, 1));
    });
    refused_in_sub("the key of a registered pool", TAKEN, |w| {
        cheap(w);
        w.registered_as(&bls_pool(OPERATOR, 1, 1));
        w.sub(all, registers(bls_pool(PAYER, 1, 1)));
    });
    refused("the key of a registered pool, at the top", TAKEN, |w| {
        cheap(w);
        w.registered_as(&bls_pool(OPERATOR, 1, 1));
        top(w, bls_pool(PAYER, 1, 1));
    });
    // The active key stays taken when the pool has registered another.
    refused("the key a registered pool replaces", TAKEN, |w| {
        cheap(w);
        w.registered_as(&bls_pool(OPERATOR, 1, 1));
        w.sub(all, registers(bls_pool(OPERATOR, 2, 2)));
        top(w, bls_pool(PAYER, 1, 1));
    });
    refused("a key that waits", TAKEN, |w| {
        cheap(w);
        w.registered_as(&bls_pool(OPERATOR, 1, 1));
        w.sub(all, registers(bls_pool(OPERATOR, 2, 2)));
        top(w, bls_pool(PAYER, 2, 2));
    });
    let given_up = accepted("a key that a sub claimed and another gave up", |w| {
        cheap(w);
        w.registered_as(&bls_pool(OPERATOR, 1, 1));
        w.sub(all, registers(bls_pool(OPERATOR, 2, 2)));
        w.sub(all, registers(bls_pool(OPERATOR, 3, 3)));
        top(w, bls_pool(PAYER, 2, 2));
    });
    known(&given_up, &[1, 2, 3]);

    // The next transaction of the block finds what a sub-transaction claimed.
    let world = || {
        let mut w = World::new(Era::Dijkstra);
        cheap(&mut w);
        let funds = output(key_cred(PAYER), SUB_FUNDS);
        w.ledger.utxo.utxo_set.insert(input_of(0), funds);
        w
    };
    let first = |w: &mut World| w.sub(all, registers(bls_pool(OPERATOR, 1, 1)));
    let other = |w: &mut World| top(w, bls_pool(PAYER, 2, 2));
    let same = |w: &mut World| top(w, bls_pool(PAYER, 1, 1));
    in_one_block(world(), &[&first, &other]).1.unwrap();
    let error = in_one_block(world(), &[&first, &same]).1.unwrap_err();
    assert!(error.contains(TAKEN), "{error}");
}

#[test]
fn dreps_and_committee_of_sub_transactions() {
    let reg = || Certificate::RegDRep {
        credential: key_cred(STAKER),
        deposit: Lovelace(2 * ADA),
        anchor: None,
    };
    let unreg = |refund| Certificate::UnregDRep {
        credential: key_cred(STAKER),
        refund: Lovelace(refund),
    };
    let does = |c: Certificate| move |s: &mut SubTransaction| s.certificates = vec![c.clone()];
    let cheap = |w: &mut World| w.params().drep_deposit = Lovelace(2 * ADA);
    refused_in_sub("a DRep twice", "egistered", |w| {
        cheap(w);
        w.sub(&[STAKER], does(reg()));
        w.sub(&[STAKER], does(reg()));
    });
    refused("a DRep gone twice", "not registered", |w| {
        governed(w);
        w.sub(&[STAKER], does(unreg(2 * ADA)));
        w.body().certificates = vec![unreg(2 * ADA)];
        w.signers.push(STAKER);
    });
    refused_in_sub("a wrong refund", "efund", |w| {
        governed(w);
        w.sub(&[STAKER], does(unreg(3 * ADA)));
    });
    let after = accepted("a DRep comes and goes", |w| {
        cheap(w);
        w.sub(&[STAKER], does(reg()));
        w.body().certificates = vec![unreg(2 * ADA)];
        w.signers.push(STAKER);
    });
    assert!(after.ledger.gov.governance.dreps.is_empty());

    let member = |w: &mut World| {
        let gov = Arc::make_mut(&mut w.ledger.gov.governance);
        let cold = key_cred(OWNER).to_typed_hash32();
        gov.committee_expiration.insert(cold, EpochNo(500));
    };
    let resign = Certificate::CommitteeColdResign {
        cold_credential: key_cred(OWNER),
        anchor: None,
    };
    let authorize = Certificate::CommitteeHotAuth {
        cold_credential: key_cred(OWNER),
        hot_credential: key_cred(OPERATOR),
    };
    refused_in_sub("no member", "ommittee", |w| {
        w.sub(&[OWNER], does(authorize.clone()));
    });
    refused("resigned twice", "esigned", |w| {
        member(w);
        w.sub(&[OWNER], does(resign.clone()));
        w.body().certificates = vec![resign.clone()];
        w.signers.push(OWNER);
    });
    refused_in_sub("a hot key after resigning", "esigned", |w| {
        member(w);
        w.sub(&[OWNER], does(resign.clone()));
        w.sub(&[OWNER], does(authorize.clone()));
    });
    accepted("a hot key, then resigned", |w| {
        member(w);
        w.sub(&[OWNER], does(authorize.clone()));
        w.sub(&[OWNER], does(resign.clone()));
    });
    // `SubGovCertSpec` L116: a member that a proposal of a sub before would elect.
    accepted("a hot key of one that is proposed", |w| {
        governed(w);
        w.sub(&[], |s| {
            s.proposal_procedures = vec![propose(elects(OWNER), GOV_DEPOSIT)]
        });
        w.sub(&[OWNER], does(authorize.clone()));
    });
}

fn elects(seed: u8) -> GovAction {
    GovAction::UpdateCommittee {
        prev_action_id: None,
        members_to_remove: vec![],
        members_to_add: BTreeMap::from([(key_cred(seed), 1)]),
        threshold: Rational {
            numerator: 1,
            denominator: 2,
        },
    }
}

// ---- Governance (SubGovSpec) -----------------------------------------------------------------

#[test]
fn votes_and_proposals_of_sub_transactions() {
    let two = || vec![info(GOV_DEPOSIT), info(GOV_DEPOSIT)];
    let after = accepted("ids are the level's own", |w| {
        governed(w);
        w.sub(&[], |s| s.proposal_procedures = two());
        w.sub(&[], |s| s.proposal_procedures = two());
        w.body().proposal_procedures = two();
    });
    let proposals = &after.ledger.gov.governance.proposals;
    assert_eq!(proposals.len(), 6);
    for id in [(0, 0), (0, 1), (1, 0), (1, 1)] {
        assert!(proposals.contains_key(&proposed_by(id.0, id.1)));
    }

    let id = proposed_by(0, 0);
    let voted = |after: &World, id: &GovActionId| {
        let votes = &after.ledger.gov.governance.votes_by_action;
        let of_action = votes.get(id)?;
        let mine = of_action.get(&Voter::DRep(key_cred(STAKER)))?;
        Some(mine.vote.clone())
    };
    let after = accepted("a later sub votes on it", |w| {
        governed(w);
        w.sub(&[], |s| s.proposal_procedures = two());
        w.sub(&[STAKER], |s| s.voting_procedures = yes_on(id.clone()));
    });
    assert_eq!(voted(&after, &id), Some(Vote::Yes));
    let after = accepted("the top level votes on it", |w| {
        governed(w);
        w.sub(&[], |s| s.proposal_procedures = two());
        w.body().voting_procedures = yes_on(id.clone());
        w.signers.push(STAKER);
    });
    assert_eq!(voted(&after, &id), Some(Vote::Yes));
    refused_in_sub(
        "a sub votes on a later one's",
        "GovActionsDoNotExist",
        |w| {
            governed(w);
            w.sub(&[STAKER], |s| {
                s.voting_procedures = yes_on(proposed_by(1, 0))
            });
            w.sub(&[], |s| s.proposal_procedures = two());
        },
    );
    let after = accepted("the last vote counts", |w| {
        governed(w);
        live(w);
        w.sub(&[STAKER], |s| s.voting_procedures = yes_on(LIVE()));
        w.sub(&[STAKER], |s| s.voting_procedures = vote(Vote::No, LIVE()));
    });
    assert_eq!(voted(&after, &LIVE()), Some(Vote::No));

    let unregister = || Certificate::UnregDRep {
        credential: key_cred(STAKER),
        refund: Lovelace(2 * ADA),
    };
    let after = accepted("a DRep that leaves loses its votes", |w| {
        governed(w);
        live(w);
        w.sub(&[STAKER], |s| s.voting_procedures = yes_on(LIVE()));
        w.sub(&[STAKER], |s| s.certificates = vec![unregister()]);
    });
    assert_eq!(voted(&after, &LIVE()), None);
    refused("it does not vote after that", "VotersDoNotExist", |w| {
        governed(w);
        live(w);
        w.sub(&[STAKER], |s| s.certificates = vec![unregister()]);
        w.body().voting_procedures = yes_on(LIVE());
        w.signers.push(STAKER);
    });
    accepted("a DRep votes where it registers", |w| {
        governed(w);
        live(w);
        Arc::make_mut(&mut w.ledger.gov.governance).dreps.clear();
        w.sub(&[STAKER], |s| {
            s.certificates = vec![Certificate::RegDRep {
                credential: key_cred(STAKER),
                deposit: Lovelace(2 * ADA),
                anchor: None,
            }];
            s.voting_procedures = yes_on(LIVE());
        });
    });

    // L559: the parent of a later sibling's proposal.
    let no_confidence = |prev_action_id| GovAction::NoConfidence { prev_action_id };
    let child = |w: &mut World, parent: Option<GovActionId>, first: GovAction| {
        governed(w);
        w.sub(&[], |s| {
            s.proposal_procedures = vec![propose(first.clone(), GOV_DEPOSIT)]
        });
        w.sub(&[], |s| {
            s.proposal_procedures = vec![propose(no_confidence(parent.clone()), GOV_DEPOSIT)]
        });
    };
    accepted("a parent among the siblings", |w| {
        child(w, Some(id.clone()), no_confidence(None))
    });
    refused_in_sub(
        "a parent of another purpose",
        "InvalidPrevGovActionId",
        |w| child(w, Some(id.clone()), GovAction::InfoAction),
    );
    refused_in_sub("a wrong deposit", "eposit", |w| {
        governed(w);
        w.sub(&[], |s| s.proposal_procedures = vec![info(GOV_DEPOSIT - 1)]);
    });
    refused_in_sub(
        "no return account",
        "ProposalReturnAccountDoesNotExist",
        |w| {
            governed(w);
            w.ledger.certs.reward_accounts.clear();
            w.sub(&[], |s| s.proposal_procedures = vec![info(GOV_DEPOSIT)]);
        },
    );
    // The account a sub before has closed.
    refused(
        "the return account is gone",
        "ProposalReturnAccountDoesNotExist",
        |w| {
            governed(w);
            w.sub(&[STAKER], |s| {
                withdraw_staker(s, BALANCE);
                s.certificates = vec![deregister()];
            });
            w.body().proposal_procedures = vec![info(GOV_DEPOSIT)];
        },
    );
}

/// Which level fails with what, in the order of the list.
fn failures(edit: impl Fn(&mut World)) -> Vec<(Option<u8>, String)> {
    let mut w = World::new(Era::Dijkstra);
    edit(&mut w);
    w.finish();
    let subs = w.tx.body.sub_transactions.iter();
    let subs: Vec<String> = subs.map(|s| s.tx_id.to_hex()).collect();
    let errors = dugite_ledger::validation::validate_transaction_with_context(
        &w.tx,
        &w.ledger.utxo.utxo_set,
        &w.ledger.epochs.protocol_params,
        1,
        600,
        Some(&w.ledger.slot_config),
        w.ledger.mempool_validation_context(),
    )
    .unwrap_err();
    let level_of = |error: &ValidationError| match error {
        ValidationError::InSubTransaction { sub_tx, error } => {
            let sub = subs.iter().position(|id| id == sub_tx).unwrap();
            (Some(sub as u8), name(error))
        }
        error => (None, name(error)),
    };
    errors.iter().map(level_of).collect()
}

fn name(error: &ValidationError) -> String {
    let debug = format!("{error:?}");
    let end = debug.find(|c: char| !c.is_alphanumeric());
    debug[..end.unwrap_or(debug.len())].to_string()
}

/// A failure stops neither the fold over the sub-transactions nor the top level
/// (`Rules/SubLedgers.hs:141-146`, `Rules/Ledger.hs:392-520`), and each is judged on the state that
/// the ones before it left, failed or not.
#[test]
fn the_failures_of_all_levels_are_reported() {
    let of = |level: Option<u8>, name: &str| (level, name.to_string());
    let ends = |s: &mut SubTransaction| s.ttl = Some(SlotNo(1));
    let got = failures(|w| {
        w.sub(&[], ends);
        w.sub(&[], nothing);
        w.sub(&[], |s| s.network_id = Some(0));
        w.body().ttl = Some(SlotNo(1));
    });
    assert_eq!(got.len(), 3, "{got:?}");
    assert_eq!(got[0], of(Some(0), "TtlExpired"));
    assert_eq!(got[1].0, Some(2));
    assert_eq!(got[2], of(None, "TtlExpired"));

    // The certificates and proposals of one that failed are there for the next.
    let got = failures(|w| {
        w.sub(&[STAKER], |s| {
            ends(s);
            s.certificates = vec![register()];
        });
        w.sub(&[STAKER], |s| s.certificates = vec![register()]);
    });
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got[1].0, Some(1));
    let of_unknown = |parent| {
        let action = GovAction::NoConfidence {
            prev_action_id: Some(parent),
        };
        vec![propose(action, GOV_DEPOSIT)]
    };
    let got = failures(|w| {
        governed(w);
        w.sub(&[], |s| {
            ends(s);
            let action = GovAction::NoConfidence {
                prev_action_id: None,
            };
            s.proposal_procedures = vec![propose(action, GOV_DEPOSIT)];
        });
        w.sub(&[], |s| {
            s.proposal_procedures = of_unknown(proposed_by(0, 0))
        });
    });
    assert_eq!(got, [of(Some(0), "TtlExpired")]);
    // Except a proposal that follows none: GOV leaves it out.
    let got = failures(|w| {
        governed(w);
        w.sub(&[], |s| s.proposal_procedures = of_unknown(LIVE()));
        w.sub(&[], |s| {
            s.proposal_procedures = of_unknown(proposed_by(0, 0))
        });
    });
    let follows_none = "InvalidPrevGovActionId";
    assert_eq!(got, [of(Some(0), follows_none), of(Some(1), follows_none)]);

    // `whenFailureFree` (`Rules/Entities.hs:301-303`): what the sub-transactions left of the
    // accounts is not compared after a failure.
    let withdraws_from_a_closed_account = |failing: bool| {
        failures(move |w| {
            w.staker(false);
            w.sub(&[STAKER], |s| {
                withdraw_staker(s, BALANCE);
                s.certificates = vec![deregister()];
                if failing {
                    ends(s);
                }
            });
            w.withdraw(0);
        })
    };
    let missing = "ConwayWithdrawalsMissingAccounts";
    let got = withdraws_from_a_closed_account(false);
    assert_eq!(got, [of(None, missing)]);
    let got = withdraws_from_a_closed_account(true);
    assert_eq!(got, [of(Some(0), "TtlExpired")]);
    // Nor does a script run, and a tag that nothing backs is not looked at.
    for (runs, valid) in [(true, true), (false, false)] {
        let judge = |failing: bool| {
            failures(move |w| {
                w.sub(&[], |s| {
                    if failing {
                        ends(s)
                    }
                });
                if runs {
                    w.mint_with_v3(false);
                }
                w.tx.is_valid = valid;
            })
        };
        assert_eq!(judge(false).len(), 1);
        assert_eq!(judge(true), [of(Some(0), "TtlExpired")]);
    }
}

// ---- The treasury (SubLedgerSpec, LedgerSpec) ------------------------------------------------

#[test]
fn every_level_names_the_same_treasury() {
    const T: u64 = 77 * ADA;
    let with = |sub: u64, top: u64| {
        move |w: &mut World| {
            w.sub(&[], |s| s.donation = Some(Lovelace(5)));
            w.sub(&[], |s| s.treasury_value = Some(Lovelace(sub)));
            w.body().treasury_value = Some(Lovelace(top));
        }
    };
    let after = accepted("a donation before changes nothing", with(T, T));
    assert_eq!(
        after.ledger.utxo.pending_donations,
        dugite_primitives::value::Pot(5)
    );
    refused_in_sub("the sub's", "Treasury value mismatch", with(T + 5, T));
    refused("the top level's", "Treasury value mismatch", with(T, T + 5));
    refused_in_sub("also when phase 2 fails", "Treasury value mismatch", |w| {
        with(T + 5, T)(w);
        w.phase_2_invalid();
    });
}

// ---- Value, fee, size and execution units (UtxoSpec, LedgerSpec, LedgersSpec) ----------------

#[test]
fn the_whole_balances_and_in_legacy_mode_the_top_level_alone_too() {
    let alone = "ValueNotConservedInLegacyMode";
    let shifted = |legacy: bool, shift: u64| {
        move |w: &mut World| {
            w.sub(&[], nothing);
            w.shifted = shift;
            if legacy {
                w.legacy();
            }
        }
    };
    accepted("each alone", shifted(false, 0));
    accepted("each alone, legacy mode", shifted(true, 0));
    accepted("the whole", shifted(false, 5));
    refused("the whole, legacy mode", alone, shifted(true, 5));
    judge_new("the whole, legacy mode, phase 2 invalid", OK, |w| {
        w.sub(&[], nothing);
        w.shifted = 5;
        w.phase_2_invalid();
    });
    for legacy in [false, true] {
        refused("the top level alone", "Value not conserved", |w| {
            w.sub(&[], |s| s.outputs[0].value.coin = Lovelace(0));
            // One lovelace of the sub is in no output.
            w.sub(&[], |s| s.donation = Some(Lovelace(1)));
            if legacy {
                w.legacy();
            }
            unbalance_last_sub(w);
        });
    }
    // The pool that a sub has registered is paid for: `postSubsPState`.
    accepted("a pool a sub registered, legacy mode", |w| {
        w.params().pool_deposit = Lovelace(5 * ADA);
        w.sub(&[OPERATOR, OWNER], registers(pool()));
        w.register(pool());
        w.signers.push(OWNER);
        w.legacy();
    });
}

fn unbalance_last_sub(w: &mut World) {
    // An output that the balance does not know: the first one is overwritten, so spend an input
    // worth one more than it says.
    let last = w.body().sub_transactions.last_mut().unwrap();
    last.outputs.clear();
}

#[test]
fn tokens_move_between_levels() {
    let name = dugite_primitives::value::AssetName(b"T".to_vec());
    let policy = native_hash(true);
    let tokens = |s: &mut SubTransaction, minted: i64, held: u64| {
        s.mint
            .entry(policy)
            .or_default()
            .insert(name.clone(), minted);
        if held > 0 {
            let assets = &mut s.outputs[0].value.multi_asset;
            assets.entry(policy).or_default().insert(name.clone(), held);
        }
        s.witness_set.native_scripts = vec![native(true)];
    };
    accepted("minted and kept", |w| w.sub(&[], |s| tokens(s, 2, 2)));
    accepted("minted by a sub, held by the top level", |w| {
        w.sub(&[], |s| tokens(s, 2, 0));
        let assets = &mut w.body().outputs[0].value.multi_asset;
        assets.entry(policy).or_default().insert(name.clone(), 2);
    });
    refused("one more than minted", "not conserved", |w| {
        w.sub(&[], |s| tokens(s, 2, 3))
    });
    refused(
        "minted by a sub, legacy mode",
        "ValueNotConservedInLegacyMode",
        |w| {
            w.sub(&[], |s| tokens(s, 2, 0));
            w.legacy();
            let assets = &mut w.body().outputs[0].value.multi_asset;
            assets.entry(policy).or_default().insert(name.clone(), 2);
        },
    );
    refused_in_sub("under a policy that fails", "Native script", |w| {
        w.sub(&[], |s| {
            s.mint
                .entry(native_hash(false))
                .or_default()
                .insert(name.clone(), 1);
            let assets = &mut s.outputs[0].value.multi_asset;
            assets
                .entry(native_hash(false))
                .or_default()
                .insert(name.clone(), 1);
            s.witness_set.native_scripts = vec![native(false)];
        })
    });
}

#[test]
fn reference_scripts_count_once_at_each_level() {
    let script = || native_ref(native(true));
    let size = dugite_serialization::encode_native_script(&native(true)).len() as u64;
    let holder = |w: &mut World| {
        w.read(script());
        w.body().reference_inputs.clear();
        w.params().min_fee_ref_script_cost_per_byte = Rational {
            numerator: 1_000,
            denominator: 1,
        };
    };
    let reads = |s: &mut SubTransaction| s.reference_inputs = vec![txin(READ)];
    let fee = |top: bool, subs: usize| {
        least_fee(Era::Dijkstra, |w| {
            holder(w);
            for i in 0..2 {
                w.sub(&[], |s| {
                    if i < subs {
                        reads(s)
                    }
                });
            }
            if top {
                w.body().reference_inputs = vec![txin(READ)];
            }
        })
    };
    // The bytes of the reference inputs themselves cost little.
    let none = fee(false, 0);
    for (top, subs, times) in [(true, 0, 1), (false, 1, 1), (false, 2, 2), (true, 2, 3)] {
        let more = fee(top, subs) - none;
        let scripts = times * size * 1_000;
        assert!((scripts..scripts + 10_000).contains(&more), "{more}");
    }

    let limited = |limit: u64, subs: usize| {
        move |w: &mut World| {
            holder(w);
            w.params().min_fee_ref_script_cost_per_byte.numerator = 0;
            let dijkstra = w.params().dijkstra.as_mut().unwrap();
            dijkstra.max_ref_script_size_per_tx = limit as _;
            for _ in 0..subs {
                w.sub(&[], reads);
            }
        }
    };
    let too_big = "xceeds per-transaction";
    accepted("two at the limit", limited(2 * size, 2));
    refused("two over it", too_big, limited(2 * size - 1, 2));
    refused("one over it", too_big, limited(size - 1, 1));
    refused("also when phase 2 fails", too_big, |w| {
        limited(size - 1, 1)(w);
        w.phase_2_invalid();
    });

    // `LedgersSpec`: the limit of a block.
    let block = |limit: u64| {
        let mut world = World::new(Era::Dijkstra);
        holder(&mut world);
        world.params().min_fee_ref_script_cost_per_byte.numerator = 0;
        let dijkstra = world.params().dijkstra.as_mut().unwrap();
        dijkstra.max_ref_script_size_per_block = limit as _;
        let one = |w: &mut World| {
            w.body().reference_inputs = vec![txin(READ)];
            let i = w.tx.hash.as_bytes()[0] - 0xD0;
            w.sub(&[], |s| {
                s.tx_id = Hash32::from_bytes([0xF0 + i; 32]);
                s.inputs = vec![txin(0x40 + i)];
                reads(s);
            });
            // The sub takes what `in_one_block` made for the top level.
            let own = txin(0x60 + i);
            w.ledger
                .utxo
                .utxo_set
                .insert(own.clone(), output(key_cred(PAYER), FUNDS));
            w.body().inputs = vec![own];
        };
        let mut funded = world;
        for i in 0..2 {
            let utxo = &mut funded.ledger.utxo.utxo_set;
            utxo.insert(txin(0x60 + i), output(key_cred(PAYER), FUNDS));
        }
        in_one_block(funded, &[&one, &one]).1
    };
    block(4 * size).expect("two transactions at the limit");
    let error = block(4 * size - 1).unwrap_err();
    assert!(error.contains("BodyRefScriptsSizeTooBig"), "{error}");
}

#[test]
fn execution_units_and_collateral_are_of_the_whole() {
    // A sub-transaction's redeemer is refused for itself today, but what it declares counts.
    let redeems = |s: &mut SubTransaction| {
        s.witness_set.redeemers.push(Redeemer {
            tag: RedeemerTag::Spend,
            index: 0,
            data: PlutusData::Integer(0.into()),
            ex_units: ExUnits {
                mem: 7,
                steps: 1_000,
            },
        })
    };
    let mut w = World::new(Era::Dijkstra);
    w.sub(&[], redeems);
    w.sub(&[], redeems);
    w.legacy();
    let own = w.tx.witness_set.redeemers[0].ex_units;
    let total = dugite_ledger::validation::total_ex_units(&w.tx);
    assert_eq!((total.mem, total.steps), (own.mem + 14, own.steps + 2_000));
}

// ---- What a later transaction of the block sees ----------------------------------------------

#[test]
fn the_next_transaction_of_a_block_sees_what_a_sub_transaction_did() {
    let world = || {
        let mut w = World::new(Era::Dijkstra);
        governed(&mut w);
        w.ledger
            .utxo
            .utxo_set
            .insert(input_of(0), output(key_cred(PAYER), SUB_FUNDS));
        w
    };
    let created = TransactionInput {
        transaction_id: Hash32::from_bytes([0xE0; 32]),
        index: 0,
    };
    let first = |w: &mut World| {
        w.sub(&[STAKER], |s| {
            withdraw_staker(s, BALANCE);
            s.certificates = vec![deregister()];
            s.proposal_procedures = vec![info(GOV_DEPOSIT)];
        })
    };
    // GOV runs after the certificates: the return account is gone already.
    let error = in_one_block(world(), &[&first]).1.unwrap_err();
    assert!(error.contains("ProposalReturnAccount"), "{error}");

    let first = |w: &mut World| w.sub(&[], |s| s.proposal_procedures = vec![info(GOV_DEPOSIT)]);
    let votes = |w: &mut World| {
        w.body().voting_procedures = yes_on(proposed_by(0, 0));
        w.signers.push(STAKER);
    };
    in_one_block(world(), &[&first, &votes]).1.unwrap();
    let error = in_one_block(world(), &[&votes, &first]).1.unwrap_err();
    assert!(error.contains("GovActionsDoNotExist"), "{error}");

    // It can spend a sub-transaction's output, and not its input.
    let spends = |input: TransactionInput| {
        move |w: &mut World| {
            let known = output(key_cred(PAYER), SUB_FUNDS - GOV_DEPOSIT);
            w.ledger.utxo.utxo_set.insert(input.clone(), known);
            w.body().inputs.push(input.clone());
        }
    };
    in_one_block(world(), &[&first, &spends(created)])
        .1
        .unwrap();
    let error = in_one_block(world(), &[&first, &spends(input_of(0))])
        .1
        .unwrap_err();
    assert!(error.contains("BadInputsUTxO"), "{error}");
}

// ---- The first of preview ----------------------------------------------------------------------

/// Block 5,006,020 of preview (slot 131,825,151), which cardano-node 12.0.1 has in its chain: one
/// transaction with one sub-transaction, each spending an output of the same transaction before.
/// Each balances alone, and the top level pays the fee.
#[test]
fn the_first_sub_transaction_of_preview_is_applied() {
    let read = |text: &str| hex::decode(text.trim()).unwrap();
    let before = read(include_str!("fixtures/dijkstra/preview_tx_bb485bc7.hex"));
    let before = dugite_serialization::decode_transaction_for_era(Era::Dijkstra, &before).unwrap();
    let block = read(include_str!(
        "../../dugite-serialization/tests/fixtures/dijkstra/preview_block_5006020_sub_transaction.hex"
    ));
    let block = dugite_serialization::decode_block(&block).unwrap();
    let tx = &block.transactions[0];
    let sub = &tx.body.sub_transactions[0];
    assert_eq!(block.transactions.len(), 1);
    assert_eq!(tx.body.sub_transactions.len(), 1);

    let ledger = || {
        let mut ledger = World::new(Era::Dijkstra).ledger;
        ledger.node_network = Some(NetworkId::Testnet);
        ledger.utxo.utxo_set = Default::default();
        for (input, output) in before.created_outputs() {
            ledger.utxo.utxo_set.insert(input, output.clone());
        }
        ledger
    };
    let mut after = ledger();
    after
        .apply_block(&block, BlockValidationMode::ValidateAll)
        .expect("cardano-node has this block");
    assert_eq!(total(&after), total(&ledger()));
    assert_eq!(after.utxo.epoch_fees, tx.body.fee);
    let mut utxo = after.utxo.utxo_set.iter();
    utxo.sort_by_key(|(_, output)| output.value.coin.0);
    let created: Vec<_> = utxo
        .into_iter()
        .map(|(input, output)| (input.transaction_id, input.index, output.value.coin.0))
        .collect();
    let want = [
        (sub.tx_id, 0, 5_000_000),
        (tx.hash, 0, 19_821_871),
        (sub.tx_id, 1, 9_974_831_683),
    ];
    assert_eq!(created, want);

    // The signature of the sub-transaction is over its own id, in its raw bytes.
    let mut forged = block.clone();
    let sub = &mut forged.transactions[0].body.sub_transactions[0];
    sub.witness_set.vkey_witnesses[0].signature[0] ^= 1;
    let error = ledger()
        .apply_block(&forged, BlockValidationMode::ValidateAll)
        .unwrap_err();
    assert!(format!("{error:?}").contains("in sub-transaction"));
}
