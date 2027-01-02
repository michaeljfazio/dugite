//! Direct deposits (body key 25) and account balance intervals (keys 26 and 27): what ENTITIES
//! and SUBENTITIES ask of them (`Rules/Entities.hs:276-343`, L450-517; `Rules/SubEntities.hs`).
//!
//! These rules are asked of a phase-2-valid transaction only, where it is judged: a block that is
//! applied without that is one cardano-node has judged.

use dugite_primitives::hash::Hash32;
use dugite_primitives::network::NetworkId;
use dugite_primitives::transaction::{AccountBalanceInterval, Certificate};

use super::{dijkstra_account_key, hex_encode, Accounts, Withdrawals};
use crate::validation::{AccountFault, ValidationError};

type Intervals = [(Vec<u8>, AccountBalanceInterval)];

/// The three failures of one map of intervals, by their constructors.
pub(crate) struct IntervalFailures {
    wrong_network: &'static str,
    missing: &'static str,
    outside: &'static str,
}

/// Of key 26, about the accounts as they are when the rule runs: after the sub-transactions, and
/// before the withdrawals and deposits of the same level (`Rules/Entities.hs:287`, L305).
pub(crate) const CURRENT: IntervalFailures = IntervalFailures {
    wrong_network: "WrongNetworkInAccountBalanceIntervals",
    missing: "MissingAccountsInAccountBalanceIntervals",
    outside: "BalancesOutsideAccountBalanceIntervals",
};

/// Of key 27, about the accounts before the transaction (`Rules/Entities.hs:288`).
pub(crate) const STARTING: IntervalFailures = IntervalFailures {
    wrong_network: "WrongNetworkInStartingAccountBalanceIntervals",
    missing: "MissingAccountsInStartingAccountBalanceIntervals",
    outside: "BalancesOutsideStartingAccountBalanceIntervals",
};

/// The fault of an address that is not of `network`, the node's.
fn elsewhere(address: &[u8], network: Option<NetworkId>) -> Option<AccountFault> {
    let of = address.first().map(|header| header & 0x01);
    let other = network.filter(|n| of != Some(n.to_u8()));
    other.map(AccountFault::NotOf)
}

type Faults = Vec<(String, AccountFault)>;

fn fail(rule: &'static str, accounts: Faults, errors: &mut Vec<ValidationError>) {
    if !accounts.is_empty() {
        errors.push(ValidationError::DijkstraAccounts { rule, accounts });
    }
}

/// `categorizeAccountBalanceIntervals` (`Rules/Entities.hs:462-483`): every entry is judged, each
/// by the first of these that it fails. An account that is not registered does not count as one
/// that holds nothing.
pub(crate) fn check_intervals(
    intervals: &Intervals,
    accounts: &Accounts,
    network: Option<NetworkId>,
    names: &IntervalFailures,
    errors: &mut Vec<ValidationError>,
) {
    let (mut wrong_network, mut missing, mut outside) = (vec![], vec![], vec![]);
    for (address, interval) in intervals {
        let account = hex_encode(address);
        if let Some(fault) = elsewhere(address, network) {
            wrong_network.push((account, fault));
            continue;
        }
        match dijkstra_account_key(address).and_then(|key| accounts.get(&key)) {
            None => missing.push((account, AccountFault::NoneForInterval(interval.clone()))),
            Some(balance) if !interval.contains(*balance) => {
                let fault = AccountFault::Outside(*balance, interval.clone());
                outside.push((account, fault));
            }
            Some(_) => {}
        }
    }
    fail(names.wrong_network, wrong_network, errors);
    fail(names.missing, missing, errors);
    fail(names.outside, outside, errors);
}

/// The two failures of direct deposits. The network is asked first (`Rules/Entities.hs:285`), the
/// account last, after CERTS (L320, `directDepositsMissingAccounts`): one that `certificates` of
/// the same level register receives, one that they deregister does not. An address on another
/// network fails both.
pub(crate) fn check_direct_deposits(
    deposits: &Withdrawals,
    certificates: &[Certificate],
    accounts: &Accounts,
    network: Option<NetworkId>,
    errors: &mut Vec<ValidationError>,
) {
    let (mut wrong_network, mut missing) = (vec![], vec![]);
    for (address, amount) in deposits {
        let elsewhere = elsewhere(address, network);
        let key = dijkstra_account_key(address);
        let is_there = |key| is_registered_after(certificates, &key, accounts);
        if elsewhere.is_some() || !key.is_some_and(is_there) {
            missing.push((hex_encode(address), AccountFault::NoneForDeposit(*amount)));
        }
        if let Some(fault) = elsewhere {
            wrong_network.push((hex_encode(address), fault));
        }
    }
    let rule = "DirectDepositAddressesWithWrongNetwork";
    fail(rule, wrong_network, errors);
    fail("DirectDepositAccountsMissing", missing, errors);
}

/// Whether the account `key` is there once `certificates` have been applied to `accounts`.
fn is_registered_after(certificates: &[Certificate], key: &Hash32, accounts: &Accounts) -> bool {
    let last = certificates.iter().rev().find_map(|cert| {
        let (credential, registers) = match cert {
            Certificate::StakeRegistration(c)
            | Certificate::ConwayStakeRegistration { credential: c, .. }
            | Certificate::RegStakeDeleg { credential: c, .. }
            | Certificate::RegStakeVoteDeleg { credential: c, .. }
            | Certificate::VoteRegDeleg { credential: c, .. } => (c, true),
            Certificate::StakeDeregistration(c)
            | Certificate::ConwayStakeDeregistration { credential: c, .. } => (c, false),
            _ => return None,
        };
        (credential.to_typed_hash32() == *key).then_some(registers)
    });
    last.unwrap_or_else(|| accounts.contains_key(key))
}

/// `applyDirectDeposits` (cardano-ledger-core 12.0.1 `Cardano/Ledger/State/Account.hs:285-298`),
/// the last step of ENTITIES. Names the accounts that are not there: then the block is not one
/// that fits this ledger state.
pub(crate) fn apply_direct_deposits(
    deposits: &Withdrawals,
    accounts: &mut Accounts,
) -> Result<(), String> {
    for (address, amount) in deposits {
        let key = dijkstra_account_key(address);
        let Some(balance) = key.and_then(|key| accounts.get_mut(&key)) else {
            let account = hex_encode(address);
            return Err(format!("DirectDepositAccountsMissing: {account}"));
        };
        // `addCompactCoin`, a sum of `Word64`s.
        *balance = balance.wrapping_add(*amount);
    }
    Ok(())
}
