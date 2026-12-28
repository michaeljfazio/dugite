//! What Dijkstra changes for a transaction that Conway could already hold, each case with
//! Conway's verdict beside it.
//!
//! Every transaction is judged as the mempool judges it and as a transaction of a block, by both
//! eras, and the two ways have to agree. The cases marked "Imp" are those of the ledger's own
//! tests (cardano-ledger 12.0.1, `eras/dijkstra/impl/testlib/Test/Cardano/Ledger/Dijkstra/Imp`).

#[path = "common/dijkstra_world.rs"]
mod dijkstra_world;

use dijkstra_world::*;
use dugite_ledger::eras::dijkstra_unjudged::runs_unjudged_script;
use dugite_ledger::state::{BlockValidationMode, DRepRegistration, LedgerError};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, blake2b_224_tagged, Hash32};
use dugite_primitives::transaction::*;
use dugite_primitives::value::Lovelace;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Withdrawals: Rules/Entities.hs:291-313, L345-410; Rules/Ledger.hs:553
// ---------------------------------------------------------------------------

const INCOMPLETE: &str = "ConwayIncompleteWithdrawals";
const MISSING: &str = "ConwayWithdrawalsMissingAccounts";
const NO_DREP: &str = "WdrlNotDelegatedToDRep";

#[test]
fn a_withdrawal_needs_no_drep() {
    let after = judge("the whole balance, no DRep", NO_DREP, OK, |w| {
        w.staker(false);
        w.withdraw(BALANCE);
    });
    assert_eq!(after.balance(), Some(0));
    judge("the whole balance", OK, OK, |w| {
        w.staker(true);
        w.withdraw(BALANCE);
    });
}

/// Imp: Entities "Partial withdrawals", "Individual withdrawal exceeds account balance",
/// "Withdrawals from an unregistered staking address".
#[test]
fn a_withdrawal_takes_any_amount_the_account_holds() {
    for amount in [0, 1, BALANCE - 1] {
        let after = judge("a part", INCOMPLETE, OK, |w| {
            w.staker(true);
            w.withdraw(amount);
        });
        assert_eq!(after.balance(), Some(BALANCE - amount));
    }
    let exceeds = "WithdrawalsExceedAccountBalance";
    let after = judge("one lovelace too many", INCOMPLETE, exceeds, |w| {
        w.staker(true);
        w.withdraw(BALANCE + 1);
    });
    assert_eq!(after.balance(), Some(BALANCE));
    for amount in [0, 1] {
        judge("no account", MISSING, MISSING, |w| w.withdraw(amount));
    }
}

/// Imp: Entities "Partial withdrawals" and "Withdraws zero", in legacy mode.
#[test]
fn with_a_plutus_v1_to_v3_script_a_withdrawal_takes_all_or_nothing() {
    for (amount, conway, dijkstra) in [
        (0, INCOMPLETE, OK),
        (1, INCOMPLETE, INCOMPLETE),
        (BALANCE - 1, INCOMPLETE, INCOMPLETE),
        (BALANCE, OK, OK),
        (BALANCE + 1, INCOMPLETE, INCOMPLETE),
    ] {
        judge("legacy mode", conway, dijkstra, |w| {
            w.staker(true);
            w.withdraw(amount);
            w.mint_with_v3(true);
        });
    }
    judge("legacy mode, no account", MISSING, MISSING, |w| {
        w.withdraw(1);
        w.mint_with_v3(true);
    });
    // The mode asks for a script that is needed, and of an old language.
    judge("a V3 script nobody needs", INCOMPLETE, OK, |w| {
        w.staker(true);
        w.withdraw(1);
        w.read(ScriptRef::PlutusV3(v3(true)));
    });
    judge("a native script", INCOMPLETE, OK, |w| {
        w.staker(true);
        w.withdraw(1);
        w.spend_locked_by(native_hash(true));
        w.tx.witness_set.native_scripts.push(native(true));
    });
}

/// `Shelley.validateWrongNetworkWithdrawal` runs in ENTITIES (L284), no longer in UTXO.
#[test]
fn a_phase_2_invalid_transaction_may_withdraw_from_another_network() {
    let wrong = "WrongNetworkWithdrawal";
    let elsewhere = |w: &mut World| {
        w.body().withdrawals.insert(account(STAKER, 0), Lovelace(0));
        w.signers.push(STAKER);
    };
    judge("another network", wrong, wrong, |w| {
        w.staker(true);
        elsewhere(w);
    });
    let after = judge("another network, phase-2 invalid", wrong, OK, |w| {
        w.staker(true);
        elsewhere(w);
        w.phase_2_invalid();
    });
    assert_eq!(after.balance(), Some(BALANCE));
}

#[test]
fn an_account_goes_when_nothing_is_left_on_it() {
    let left = "has non-zero balance";
    let after = judge("all of it", OK, OK, |w| {
        w.staker(true);
        w.withdraw(BALANCE);
        w.deregister();
    });
    assert_eq!(after.balance(), None);
    judge("a part of it", INCOMPLETE, left, |w| {
        w.staker(true);
        w.withdraw(BALANCE - 1);
        w.deregister();
    });
    judge("none of it", left, left, |w| {
        w.staker(true);
        w.deregister();
    });
}

#[test]
fn the_next_transaction_of_a_block_finds_what_the_last_one_left() {
    let ledger = || {
        let mut world = World::new(Era::Dijkstra);
        world.staker(false);
        world
    };
    let most = |w: &mut World| w.withdraw(BALANCE - 5);
    let rest = |w: &mut World| w.withdraw(5);
    let (after, applied) = in_one_block(ledger(), &[&most, &rest]);
    assert_eq!((after.balance(), applied), (Some(0), Ok(())));
    let too_much = |w: &mut World| w.withdraw(6);
    let (_, applied) = in_one_block(ledger(), &[&most, &too_much]);
    assert!(applied.unwrap_err().contains("ExceedAccountBalance"));
}

/// Replay does not judge, but it does not make up lovelace either.
#[test]
fn a_replayed_withdrawal_has_to_fit_the_accounts() {
    for (amount, fits) in [(BALANCE - 1, true), (BALANCE + 1, false)] {
        let mut world = World::new(Era::Dijkstra);
        world.staker(false);
        world.withdraw(amount);
        world.finish();
        // As a block of the ImmutableDB is decoded.
        world.tx.witness_set = Default::default();
        let block = block_of(vec![world.tx.clone()]);
        let applied = world
            .ledger
            .apply_block(&block, BlockValidationMode::ApplyOnly);
        assert_eq!(applied.is_ok(), fits, "{amount}");
        let left = if fits { 1 } else { BALANCE };
        assert_eq!(world.balance(), Some(left));
    }
}

// ---------------------------------------------------------------------------
// Before the phase-2 branch of LEDGER: Rules/Ledger.hs:350-360, L429-433
// ---------------------------------------------------------------------------

/// Imp: Ledger "DijkstraTreasuryValueMismatch", "Accepted at the boundary", "A phase-2 invalid
/// top level transaction".
#[test]
fn a_phase_2_invalid_transaction_names_the_right_treasury_too() {
    const TREASURY: u64 = 77 * ADA;
    let wrong = "Treasury value mismatch";
    judge("the right one", OK, OK, |w| {
        w.body().treasury_value = Some(Lovelace(TREASURY));
    });
    judge("another one", wrong, wrong, |w| {
        w.body().treasury_value = Some(Lovelace(TREASURY + 1));
    });
    judge("the right one, phase-2 invalid", OK, OK, |w| {
        w.body().treasury_value = Some(Lovelace(TREASURY));
        w.phase_2_invalid();
    });
    judge("another one, phase-2 invalid", OK, wrong, |w| {
        w.body().treasury_value = Some(Lovelace(TREASURY + 1));
        w.phase_2_invalid();
    });
}

/// Imp: the same, "DijkstraTxRefScriptsSizeTooBig".
#[test]
fn the_reference_scripts_of_a_transaction_have_a_limit_for_both_tags() {
    const LIMIT: usize = 200 * 1024;
    let read = |w: &mut World, size: usize| w.read(ScriptRef::PlutusV2(vec![0; size]));
    judge("at the limit", OK, OK, |w| read(w, LIMIT));
    judge("over it", "RefScript", "RefScript", |w| read(w, LIMIT + 1));
    judge("at the limit, phase-2 invalid", OK, OK, |w| {
        read(w, LIMIT);
        w.phase_2_invalid();
    });
    judge("over it, phase-2 invalid", OK, "RefScript", |w| {
        read(w, LIMIT + 1);
        w.phase_2_invalid();
    });
    // Dijkstra's limit is a parameter.
    for (limit, size, verdict) in [
        (1_000, 1_000, OK),
        (1_000, 1_001, "RefScript"),
        (300_000, 300_000, OK),
    ] {
        let conway = if size > LIMIT { "RefScript" } else { OK };
        judge("a limit of its own", conway, verdict, |w| {
            read(w, size);
            if let Some(d) = &mut w.params().dijkstra {
                d.max_ref_script_size_per_tx = limit;
            }
        });
    }
}

#[test]
fn the_reference_scripts_of_a_block_have_dijkstras_limit() {
    for (limit, fits) in [(2_000, true), (1_999, false)] {
        let mut world = World::new(Era::Dijkstra);
        let d = world.params().dijkstra.as_mut().unwrap();
        d.max_ref_script_size_per_block = limit;
        let read = |w: &mut World| w.read(ScriptRef::PlutusV2(vec![0; 1_000]));
        read(&mut world);
        let (_, applied) = in_one_block(world, &[&read, &read]);
        assert_eq!(applied.is_ok(), fits, "{applied:?}");
        if let Err(e) = applied {
            assert!(e.contains("BodyRefScriptsSizeTooBig"), "{e}");
        }
    }
}

/// `getConwayMinFeeTx` with `ppRefScriptCostStrideG` and `ppRefScriptCostMultiplierG`
/// (`Conway/Tx.hs:110-152`).
#[test]
fn stride_and_multiplier_set_the_price_of_reference_scripts() {
    let price = |era, created: bool| {
        let with_base = |base| {
            least_fee(era, |w| {
                let script = ScriptRef::PlutusV3(v3(true));
                if created {
                    w.create_with(script);
                } else {
                    w.read(ScriptRef::PlutusV2(vec![0; 250]));
                }
                w.params().min_fee_ref_script_cost_per_byte.numerator = base;
                if let Some(d) = &mut w.params().dijkstra {
                    d.ref_script_cost_stride = 100.try_into().unwrap();
                    d.ref_script_cost_multiplier = Rational {
                        numerator: 2,
                        denominator: 1,
                    };
                }
            })
        };
        with_base(15) - with_base(0)
    };
    assert_eq!(price(Era::Conway, false), 250 * 15);
    let strides = 100 * 15 + 100 * 30 + 50 * 60;
    assert_eq!(price(Era::Dijkstra, false), strides);
    // A script that the transaction creates is not paid for.
    assert_eq!(price(Era::Dijkstra, true), 0);
}

// ---------------------------------------------------------------------------
// UTXO: Rules/Utxo.hs:249-260, L386-401, L433
// ---------------------------------------------------------------------------

/// Imp: Utxo "Value preservation", legacy mode, phase-2 invalid.
#[test]
fn nobody_balances_a_phase_2_invalid_transaction() {
    let unbalanced = "not conserved";
    let edit = |w: &mut World| {
        w.balanced = false;
        w.body().outputs[0].value.coin = Lovelace(FUNDS);
    };
    judge("too much", unbalanced, unbalanced, edit);
    judge("too much, phase-2 invalid", unbalanced, OK, |w| {
        w.phase_2_invalid();
        edit(w);
    });
    judge("a token gone, phase-2 invalid", unbalanced, OK, |w| {
        w.phase_2_invalid();
        w.body().outputs[0].value.multi_asset.clear();
    });
    judge("a token gone", unbalanced, unbalanced, |w| {
        w.mint_with_v3(true);
        w.body().outputs[0].value.multi_asset.clear();
    });
}

#[test]
fn the_collateral_return_has_no_pointer() {
    let refused = "PtrPresentInCollateralReturn";
    let edit = |w: &mut World| w.body().collateral_return = Some(pointer_output(2 * ADA));
    judge("no script runs", OK, refused, edit);
    judge("a script runs", OK, refused, |w| {
        w.mint_with_v3(true);
        edit(w);
    });
    judge("phase-2 invalid", OK, refused, |w| {
        w.phase_2_invalid();
        edit(w);
    });
    judge("a pointer in another output", OK, OK, |w| {
        w.body().outputs.push(pointer_output(5 * ADA));
    });
    judge("no pointer", OK, OK, |w| {
        w.mint_with_v3(true);
        w.body().collateral_return = Some(output(key_cred(PAYER), 2 * ADA));
    });
}

// ---------------------------------------------------------------------------
// The owners of a pool: Rules/Utxow.hs:512-527, UTxO.hs:187-203
// ---------------------------------------------------------------------------

const UNSIGNED: &str = "Missing VKey witness for certificate";

/// Imp: Pool "Owner witnesses are needed", "Owner witnesses are not needed".
#[test]
fn the_owners_sign_what_changes_their_pool() {
    judge("a new pool", UNSIGNED, UNSIGNED, |w| w.register(pool()));
    judge("a new pool, signed", OK, OK, |w| {
        w.register(pool());
        w.signers.push(OWNER);
    });
    judge("nothing changes", UNSIGNED, OK, |w| {
        w.registered_pool();
        w.register(pool());
    });
    judge("a retirement is cancelled", UNSIGNED, OK, |w| {
        w.registered_pool();
        let retiring = &mut w.ledger.certs.pending_retirements;
        retiring.insert(key_hash(OPERATOR), dugite_primitives::time::EpochNo(2));
        w.register(pool());
    });
    type Change = fn(&mut PoolParams);
    let changes: [(&str, Change); 8] = [
        ("VRF key", |p| {
            p.vrf_keyhash = Hash32::from_bytes([0x71; 32])
        }),
        ("pledge", |p| p.pledge = Lovelace(0)),
        ("cost", |p| p.cost.0 += 1),
        ("margin", |p| p.margin.numerator = 2),
        ("account", |p| p.reward_account = account(STAKER, 1)),
        ("owners", |p| p.pool_owners.push(key_hash(STAKER))),
        ("relays", |p| {
            p.relays.push(Relay::SingleHostName {
                port: Some(3001),
                dns_name: "relay.example".into(),
            })
        }),
        ("metadata", |p| {
            p.pool_metadata = Some(PoolMetadata {
                url: "https://example.com".into(),
                hash: vec![0; 32],
            })
        }),
    ];
    for (field, change) in changes {
        let mut changed = pool();
        change(&mut changed);
        judge(field, UNSIGNED, UNSIGNED, |w| {
            w.registered_pool();
            w.register(changed.clone());
        });
        judge(field, OK, OK, |w| {
            w.registered_pool();
            w.register(changed.clone());
            w.signers.extend([OWNER, STAKER]);
        });
    }
}

/// The parameters that wait count, not those in force (Imp: "on top of a pending update", "to
/// re-register with the active parameters while an update is pending").
#[test]
fn the_owners_have_signed_the_update_that_waits() {
    for (new, dijkstra) in [(costlier(), OK), (pool(), UNSIGNED)] {
        judge("an update waits", UNSIGNED, dijkstra, |w| {
            w.registered_pool();
            w.pending(costlier());
            w.register(new.clone());
        });
    }
    // Also when it waits since the last transaction of the block.
    let update = |w: &mut World| {
        w.register(costlier());
        w.signers.push(OWNER);
    };
    for (new, fits) in [(costlier(), true), (pool(), false)] {
        let mut world = World::new(Era::Dijkstra);
        world.registered_pool();
        let again = |w: &mut World| w.register(new.clone());
        let (_, applied) = in_one_block(world, &[&update, &again]);
        assert_eq!(applied.is_ok(), fits, "{applied:?}");
    }
    // Two in one transaction are both asked about the state before it.
    for (first, second, dijkstra) in [(pool(), pool(), OK), (costlier(), pool(), UNSIGNED)] {
        judge("two registrations", UNSIGNED, dijkstra, |w| {
            w.registered_pool();
            w.register(first.clone());
            w.register(second.clone());
        });
    }
}

#[test]
fn a_phase_2_invalid_transaction_needs_no_owner() {
    judge("a new pool", UNSIGNED, OK, |w| {
        w.register(pool());
        w.phase_2_invalid();
    });
    judge("a new cost", UNSIGNED, OK, |w| {
        w.registered_pool();
        w.register(costlier());
        w.phase_2_invalid();
    });
    judge("the operator is needed", UNSIGNED, UNSIGNED, |w| {
        w.register(pool());
        w.signers.clear();
        w.phase_2_invalid();
    });
}

// ---------------------------------------------------------------------------
// Scripts on what the transaction creates (CIP-0172): UTxO.hs:207-233, Rules/Utxow.hs:285-288
// ---------------------------------------------------------------------------

/// Imp: Utxow "Reference scripts in outputs (CIP-0172)".
#[test]
fn a_transaction_runs_the_scripts_it_creates() {
    let missing = "Missing";
    type Create = fn(&mut World, ScriptRef);
    let ways: [(&str, Create); 2] = [
        ("an output", World::create_with),
        ("the collateral return", World::return_collateral_with),
    ];
    for (place, create) in ways {
        judge(place, missing, OK, |w| {
            w.spend_locked_by(native_hash(true));
            create(w, ScriptRef::native(native(true)));
        });
        judge(place, missing, "Native script validation failed", |w| {
            w.spend_locked_by(native_hash(false));
            create(w, ScriptRef::native(native(false)));
        });
        // A copy among the witnesses is one too many.
        judge(place, OK, "Extraneous script witness", |w| {
            w.spend_locked_by(native_hash(true));
            w.tx.witness_set.native_scripts.push(native(true));
            create(w, ScriptRef::native(native(true)));
        });
        judge(place, OK, OK, |w| {
            w.spend_locked_by(native_hash(true));
            w.read(ScriptRef::native(native(true)));
            create(w, ScriptRef::native(native(true)));
        });

        judge(place, missing, OK, |w| {
            w.spend_locked_by(v3_hash(true));
            w.redeem(RedeemerTag::Spend);
            create(w, ScriptRef::PlutusV3(v3(true)));
        });
        judge(place, missing, "script returned Error term", |w| {
            w.spend_locked_by(v3_hash(false));
            w.redeem(RedeemerTag::Spend);
            create(w, ScriptRef::PlutusV3(v3(false)));
        });
        judge(place, missing, OK, |w| {
            w.spend_locked_by(v3_hash(false));
            w.redeem(RedeemerTag::Spend);
            create(w, ScriptRef::PlutusV3(v3(false)));
            w.tx.is_valid = false;
        });
        judge(place, missing, "no matching Spend redeemer", |w| {
            w.spend_locked_by(v3_hash(true));
            create(w, ScriptRef::PlutusV3(v3(true)));
        });
        // It is one of the scripts that make for legacy mode.
        judge(place, missing, INCOMPLETE, |w| {
            w.staker(true);
            w.withdraw(1);
            w.spend_locked_by(v3_hash(true));
            w.redeem(RedeemerTag::Spend);
            create(w, ScriptRef::PlutusV3(v3(true)));
        });
    }
}

// ---------------------------------------------------------------------------
// What stays refused
// ---------------------------------------------------------------------------

#[test]
fn a_v4_script_from_the_utxo_stops_the_node_only_where_it_runs() {
    let v4 = vec![1, 2, 3];
    let world = |runs: bool| {
        let mut world = World::new(Era::Dijkstra);
        world.read(ScriptRef::PlutusV4(v4.clone()));
        if runs {
            world.mint(blake2b_224_tagged(4, &v4));
            world.redeem(RedeemerTag::Mint);
        }
        world.finish();
        world
    };
    let mut idle = world(false);
    assert_eq!(
        runs_unjudged_script(&idle.tx, &idle.ledger.utxo.utxo_set),
        None
    );
    idle.block().unwrap();
    let mut running = world(true);
    let form = runs_unjudged_script(&running.tx, &running.ledger.utxo.utxo_set);
    assert_eq!(form, Some("a PlutusV4 script"));
    match running.block() {
        Err(LedgerError::UnjudgedTransaction { form, .. }) => {
            assert_eq!(form, "a PlutusV4 script")
        }
        other => panic!("{other:?}"),
    }
}

/// A key that guards a transaction signs it, as a required signer does.
#[test]
fn a_key_guard_signs() {
    for (signed, provides) in [(true, true), (true, false), (false, true)] {
        let mut world = World::new(Era::Dijkstra);
        let guard = NativeScript::RequireGuard(key_cred(STAKER));
        let bytes = dugite_serialization::encode_native_script(&guard);
        world.spend_locked_by(blake2b_224(&[&[0u8][..], &bytes].concat()));
        world.tx.witness_set.native_scripts.push(guard);
        if provides {
            // As the decoder does it.
            world.body().guards = vec![key_cred(STAKER)];
            world.body().required_signers = vec![key_hash(STAKER).to_hash32_padded()];
        }
        if signed {
            world.signers.push(STAKER);
        }
        world.finish();
        let accepted = signed && provides;
        let mempool = world.mempool();
        assert_eq!(mempool.is_ok(), accepted, "{mempool:?}");
        // Application alone takes a block that was decoded without its witnesses.
        let mut replayed = world.ledger.clone();
        let mut tx = world.tx.clone();
        tx.witness_set = Default::default();
        let replay = BlockValidationMode::ApplyOnly;
        replayed.apply_block(&block_of(vec![tx]), replay).unwrap();
        assert_eq!(world.block().is_ok(), accepted);
    }
}

/// A DRep's activity counts on as in Conway: ENTITIES updates it before the withdrawals.
#[test]
fn a_vote_keeps_a_drep_active() {
    let after = judge("a vote", OK, OK, |w| {
        w.signers.push(STAKER);
        let gov = Arc::make_mut(&mut w.ledger.gov.governance);
        let drep = DRepRegistration {
            credential: key_cred(STAKER),
            deposit: Lovelace(0),
            anchor: None,
            registered_epoch: dugite_primitives::time::EpochNo(0),
            drep_expiry: dugite_primitives::time::EpochNo(1),
            active: true,
            delegs: Default::default(),
        };
        gov.dreps.insert(key_cred(STAKER).to_typed_hash32(), drep);
        let id = GovActionId {
            transaction_id: Hash32::from_bytes([9; 32]),
            action_index: 0,
        };
        let proposal = dugite_ledger::state::ProposalState {
            procedure: ProposalProcedure {
                deposit: Lovelace(0),
                return_addr: account(STAKER, 1),
                gov_action: GovAction::InfoAction,
                anchor: Anchor {
                    url: String::new(),
                    data_hash: Hash32::ZERO,
                },
            },
            proposed_epoch: dugite_primitives::time::EpochNo(0),
            expires_epoch: dugite_primitives::time::EpochNo(6),
            yes_votes: 0,
            no_votes: 0,
            abstain_votes: 0,
            submission_index: 0,
        };
        gov.proposals.insert(id.clone(), proposal);
        let vote = VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        };
        let voter = Voter::DRep(key_cred(STAKER));
        let votes = [(id, vote)].into();
        w.body().voting_procedures.insert(voter, votes);
    });
    let drep = &after.ledger.gov.governance.dreps[&key_cred(STAKER).to_typed_hash32()];
    let activity = after.ledger.epochs.protocol_params.drep_activity;
    assert_eq!(drep.drep_expiry.0, activity);
}
