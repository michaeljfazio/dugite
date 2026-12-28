//! Direct deposits (body key 25) and account balance intervals (keys 26 and 27) of a Dijkstra
//! transaction, judged as the mempool does it and as a transaction of a block. A Conway
//! transaction cannot hold them.
//!
//! The cases marked "Imp" are those of the ledger's own tests (cardano-ledger 12.0.1,
//! `eras/dijkstra/impl/testlib/Test/Cardano/Ledger/Dijkstra/Imp`); their verdicts are the
//! expected ones here. Those with sub-transactions are in `dijkstra_sub_transactions.rs`.

#[path = "common/dijkstra_world.rs"]
mod dijkstra_world;

use dijkstra_world::*;
use dugite_ledger::state::BlockValidationMode;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::transaction::*;
use dugite_primitives::value::Lovelace;

const DEPOSIT: u64 = 7 * ADA;

fn deposit(w: &mut World, seed: u8, network: u8, amount: u64) {
    let deposits = &mut w.body().direct_deposits;
    deposits.insert(account(seed, network), Lovelace(amount));
}

fn exactly(balance: u64) -> AccountBalanceInterval {
    AccountBalanceInterval::exactly(Lovelace(balance))
}

/// Give the transaction `entries`, as the starting intervals or as the others.
fn hold(w: &mut World, starting: bool, entries: &[(Vec<u8>, AccountBalanceInterval)]) {
    let body = w.body();
    let intervals = match starting {
        true => &mut body.starting_account_balance_intervals,
        false => &mut body.account_balance_intervals,
    };
    intervals.extend_from_slice(entries);
}

/// Imp: Entities, the deposit that funds an account ("setupAccountAddressWith").
#[test]
fn a_direct_deposit_adds_to_the_account() {
    for amount in [0, 1, DEPOSIT] {
        let after = judge_new("a deposit", OK, |w| {
            w.staker(false);
            deposit(w, STAKER, 1, amount);
        });
        assert_eq!(after.balance(), Some(BALANCE + amount));
    }
    // It has to come from somewhere, and all of it.
    for difference in [-1, 1] {
        judge_new("an unbalanced deposit", "not conserved", |w| {
            w.staker(false);
            deposit(w, STAKER, 1, DEPOSIT);
            w.balanced = false;
            let paid = (FUNDS - FEE - DEPOSIT) as i64 + difference;
            w.body().outputs[0].value.coin = Lovelace(paid as u64);
        });
    }
}

const NO_ACCOUNT: &str = "DirectDepositAccountsMissing";

/// Imp: Entities "Direct deposits to an unregistered account", "Withdrawals and direct deposits
/// with wrong network id".
#[test]
fn a_direct_deposit_needs_an_account_on_this_network() {
    judge_new("no account", NO_ACCOUNT, |w| deposit(w, STAKER, 1, DEPOSIT));
    let mut world = World::new(Era::Dijkstra);
    world.staker(false);
    deposit(&mut world, STAKER, 0, 50);
    let withdrawals = &mut world.tx.body.withdrawals;
    withdrawals.insert(account(STAKER, 0), Lovelace(0));
    world.signers.push(STAKER);
    world.finish();
    let refused = world.mempool().unwrap_err();
    for rule in [
        "WrongNetworkWithdrawal",
        "DirectDepositAddressesWithWrongNetwork",
        "DirectDepositAccountsMissing",
    ] {
        assert!(refused.contains(rule), "{rule}: {refused}");
    }
    assert!(world.block().is_err());
}

/// CERTS runs before the deposits are asked for their accounts and applied
/// (`Rules/Entities.hs:310-322`).
#[test]
fn a_direct_deposit_finds_the_accounts_the_certificates_left() {
    let register = |w: &mut World| {
        let deposit = Lovelace(2 * ADA);
        let params = &mut w.ledger.epochs.protocol_params;
        params.key_deposit = deposit;
        w.body()
            .certificates
            .push(Certificate::ConwayStakeRegistration {
                credential: key_cred(STAKER),
                deposit,
            });
        w.signers.push(STAKER);
    };
    let after = judge_new("just registered", OK, |w| {
        register(w);
        deposit(w, STAKER, 1, DEPOSIT);
    });
    assert_eq!(after.balance(), Some(DEPOSIT));
    judge_new("just deregistered", NO_ACCOUNT, |w| {
        w.staker(false);
        w.withdraw(BALANCE);
        w.deregister();
        deposit(w, STAKER, 1, DEPOSIT);
    });
    let after = judge_new("deregistered and registered again", OK, |w| {
        w.staker(false);
        w.withdraw(BALANCE);
        w.deregister();
        register(w);
        deposit(w, STAKER, 1, DEPOSIT);
    });
    assert_eq!(after.balance(), Some(DEPOSIT));
    // Nor does the deposit keep the account from being empty when it goes.
    judge_new("registered and deregistered", NO_ACCOUNT, |w| {
        register(w);
        w.deregister();
        deposit(w, STAKER, 1, 1);
    });
}

/// The withdrawals are taken before the deposits arrive.
#[test]
fn a_direct_deposit_does_not_fund_a_withdrawal_of_its_transaction() {
    let both = |withdrawn: u64| {
        move |w: &mut World| {
            w.staker(false);
            w.withdraw(withdrawn);
            deposit(w, STAKER, 1, DEPOSIT);
        }
    };
    let after = judge_new("all of it", OK, both(BALANCE));
    assert_eq!(after.balance(), Some(DEPOSIT));
    let exceeds = "WithdrawalsExceedAccountBalance";
    judge_new("one more", exceeds, both(BALANCE + 1));
}

/// Imp: Entities "Account balance intervals for the top-level transaction", "Starting account
/// balance intervals for the top-level transaction".
#[test]
fn an_interval_names_an_account_and_its_balance() {
    for (starting, which) in [(false, ""), (true, "Starting")] {
        let cases = [
            ("WrongNetworkIn", STAKER, 0),
            ("MissingAccountsIn", OWNER, 1),
            ("BalancesOutside", STAKER, 1),
        ];
        for (rule, seed, network) in cases {
            let rule = format!("{rule}{which}AccountBalanceIntervals");
            judge_new("a wrong interval", &rule, |w| {
                w.staker(false);
                let violated = exactly(BALANCE + 1);
                hold(w, starting, &[(account(seed, network), violated)]);
            });
        }
        // An account that is not there does not hold nothing.
        judge_new("no account", "MissingAccountsIn", |w| {
            hold(w, starting, &[(account(STAKER, 1), exactly(0))]);
        });
        let after = judge_new("a right interval", OK, |w| {
            w.staker(false);
            hold(w, starting, &[(account(STAKER, 1), exactly(BALANCE))]);
        });
        assert_eq!(after.balance(), Some(BALANCE));
    }
}

/// Imp: Entities "Every violating entry of a single interval map is reported".
#[test]
fn every_wrong_interval_is_reported() {
    let mut world = World::new(Era::Dijkstra);
    world.staker(false);
    let violated = exactly(BALANCE + 1);
    let accounts = [account(STAKER, 0), account(OWNER, 1), account(STAKER, 1)];
    let entries = accounts.map(|account| (account, violated.clone()));
    hold(&mut world, false, &entries);
    hold(&mut world, true, &entries);
    world.finish();
    let refused = world.mempool().unwrap_err();
    for which in ["", "Starting"] {
        for rule in ["WrongNetworkIn", "MissingAccountsIn", "BalancesOutside"] {
            let rule = format!("{rule}{which}AccountBalanceIntervals");
            assert!(refused.contains(&rule), "{rule}: {refused}");
        }
    }
}

/// Imp: Entities "Interval bounds are checked at their boundaries".
#[test]
fn an_interval_has_its_lower_bound_and_not_its_upper_one() {
    let (b, more) = (Lovelace(BALANCE), Lovelace(BALANCE + 1));
    let least = AccountBalanceInterval::at_least;
    let below = AccountBalanceInterval::below;
    let both = AccountBalanceInterval::closed_open;
    for (interval, holds) in [
        (exactly(BALANCE), true),
        (exactly(BALANCE + 1), false),
        (least(b), true),
        (least(more), false),
        (below(more), true),
        (below(b), false),
        (both(b, more), true),
        (both(more, Lovelace(BALANCE + 2)), false),
    ] {
        for (starting, which) in [(false, ""), (true, "Starting")] {
            let rule = format!("BalancesOutside{which}AccountBalanceIntervals");
            let verdict = if holds { OK } else { &rule };
            judge_new(&format!("{interval:?}"), verdict, |w| {
                w.staker(false);
                let entry = (account(STAKER, 1), interval.clone());
                hold(w, starting, &[entry]);
            });
        }
    }
}

/// Imp: Entities "Intervals are checked before the withdrawals and direct deposits of their own
/// transaction are applied".
#[test]
fn an_interval_is_about_the_balance_before_the_transaction_moves_it() {
    let outside = "BalancesOutsideAccountBalanceIntervals";
    let drains = |w: &mut World| w.withdraw(BALANCE);
    let deposits = |w: &mut World| deposit(w, STAKER, 1, DEPOSIT);
    type Edit<'a> = &'a dyn Fn(&mut World);
    for (edit, balance, verdict) in [
        (&drains as Edit, 0, outside),
        (&deposits, BALANCE + DEPOSIT, outside),
        (&drains, BALANCE, OK),
        (&deposits, BALANCE, OK),
    ] {
        judge_new("it moves the balance", verdict, |w| {
            w.staker(false);
            hold(w, false, &[(account(STAKER, 1), exactly(balance))]);
            edit(w);
        });
    }
}

/// The next transaction of the block sees what the last one deposited.
#[test]
fn the_next_transaction_finds_the_deposit() {
    let world = || {
        let mut world = World::new(Era::Dijkstra);
        world.staker(false);
        world
    };
    let deposits = |w: &mut World| deposit(w, STAKER, 1, DEPOSIT);
    for (balance, fits) in [(BALANCE + DEPOSIT, true), (BALANCE, false)] {
        for starting in [false, true] {
            let next = |w: &mut World| {
                hold(w, starting, &[(account(STAKER, 1), exactly(balance))]);
                w.withdraw(balance);
            };
            let (after, applied) = in_one_block(world(), &[&deposits, &next]);
            assert_eq!(applied.is_ok(), fits, "{applied:?}");
            if fits {
                assert_eq!(after.balance(), Some(0));
            }
        }
    }
}

/// ENTITIES does not run for a phase-2-invalid transaction (`Rules/Ledger.hs:433`).
#[test]
fn a_phase_2_invalid_transaction_is_not_held_to_them() {
    // With none of them, the same transaction.
    judge_new("the script fails", OK, World::phase_2_invalid);
    // The script's language cannot see them, whatever the flag says.
    judge_new("a V3 script", "DirectDepositsNotSupported", |w| {
        w.staker(false);
        deposit(w, STAKER, 1, DEPOSIT);
        w.phase_2_invalid();
    });
}

/// Imp: Utxos "Starting account balance intervals", "Account balance intervals"; TxInfo
/// "PlutusV1-V3" (`guardDijkstraFeaturesForPlutusV1toV3`, `TxInfo.hs:436-489`).
#[test]
fn a_plutus_v3_script_does_not_run_beside_them() {
    let holds = |starting| {
        move |w: &mut World| hold(w, starting, &[(account(STAKER, 1), exactly(BALANCE))])
    };
    let deposits = |w: &mut World| deposit(w, STAKER, 1, DEPOSIT);
    type Edit<'a> = &'a dyn Fn(&mut World);
    for (edit, refusal) in [
        (&deposits as Edit, "(DirectDepositsNotSupported)"),
        (&holds(false), "(AccountBalanceIntervalsNotSupported)"),
        (
            &holds(true),
            "(StartingAccountBalanceIntervalsNotSupported)",
        ),
    ] {
        judge_new("a V3 script runs", refusal, |w| {
            w.staker(false);
            edit(w);
            w.mint_with_v3(true);
        });
        judge_new("a native script", OK, |w| {
            w.staker(false);
            edit(w);
            w.spend_locked_by(native_hash(true));
            w.tx.witness_set.native_scripts.push(native(true));
        });
    }
}

/// A replayed block is not judged, but its deposits have to fit the accounts.
#[test]
fn a_replayed_deposit_is_applied() {
    for registered in [true, false] {
        let mut world = World::new(Era::Dijkstra);
        if registered {
            world.staker(false);
        }
        deposit(&mut world, STAKER, 1, DEPOSIT);
        world.finish();
        world.tx.witness_set = Default::default();
        world.tx.hash = Hash32::from_bytes([0xC1; 32]);
        let block = block_of(vec![world.tx.clone()]);
        let replay = BlockValidationMode::ApplyOnly;
        let applied = world.ledger.apply_block(&block, replay);
        assert_eq!(applied.is_ok(), registered, "{:?}", applied.err());
        let balance = registered.then_some(BALANCE + DEPOSIT);
        assert_eq!(world.balance(), balance);
    }
}
