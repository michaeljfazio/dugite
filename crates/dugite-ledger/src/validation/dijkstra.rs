//! The rules for a transaction that Dijkstra changes, for what a transaction could already hold in
//! Conway.
//!
//! Source: cardano-ledger 12.0.1 (the ledger of cardano-node 12.0.1), paths below
//! `eras/dijkstra/impl/src/Cardano/Ledger/Dijkstra` unless they name another era; "Conway" is
//! 11.2.4.

use std::collections::{BTreeMap, HashMap};

use dugite_primitives::address::Address;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{
    PoolParams, Rational, Redeemer, ScriptRef, Transaction, TransactionBody,
};
use dugite_primitives::value::Lovelace;
use num_bigint::BigInt;
use num_rational::BigRational;
use num_traits::{ToPrimitive, Zero};

use super::withdrawals::hex_encode;
use super::{dijkstra_account_key, ValidationError};
use crate::state::PoolRegistration;
use crate::utxo::UtxoLookup;

mod accounts;
mod batch;
mod guards;

pub(crate) use accounts::{apply_direct_deposits, check_direct_deposits, check_intervals, CURRENT};
#[cfg(test)]
pub(crate) use batch::after;
pub(crate) use batch::{as_transaction, is_asked_of_the_batch};
pub(super) use batch::{
    check_legacy_balance, inputs_gone_after_sub_transactions, inputs_of_sub_transactions,
    judge_sub_transactions,
};
pub(super) use guards::check_guards;

type Accounts = imbl::HashMap<Hash32, Lovelace>;
type Withdrawals = BTreeMap<Vec<u8>, Lovelace>;
type Pools = HashMap<Hash28, PoolRegistration>;

// ---------------------------------------------------------------------------
// Reference scripts: limits and price
// ---------------------------------------------------------------------------

/// The most bytes of reference scripts a transaction may use, `ppMaxRefScriptSizePerTxG`:
/// constant in Conway (`Conway/PParams.hs:982`), a parameter in Dijkstra (key 35).
///
/// This and [`max_ref_script_size_per_block`] are the only places the limits are decided: the
/// mempool's measure and, through it, the forger's choice of transactions use them too.
pub fn max_ref_script_size_per_tx(params: &ProtocolParameters) -> u64 {
    let of_dijkstra = params.dijkstra.as_ref();
    of_dijkstra.map_or(200 * 1024, |d| u64::from(d.max_ref_script_size_per_tx))
}

/// The same for a block, `ppMaxRefScriptSizePerBlockG` (`Conway/PParams.hs:983`; key 34).
pub fn max_ref_script_size_per_block(params: &ProtocolParameters) -> u64 {
    let of_dijkstra = params.dijkstra.as_ref();
    of_dijkstra.map_or(1024 * 1024, |d| u64::from(d.max_ref_script_size_per_block))
}

/// Whether LEDGER looks at the treasury value and the size of the reference scripts of `tx`.
///
/// Conway does so for a phase-2-valid transaction only (`Conway/Rules/Ledger.hs`, inside
/// `if tx ^. isPhase2ValidTxL == Phase2Valid`), Dijkstra for every one: `Rules/Ledger.hs:429-430`
/// stand before that branch (L433).
pub(crate) fn treasury_and_ref_scripts_are_checked(
    tx: &Transaction,
    params: &ProtocolParameters,
) -> bool {
    params.protocol_version_major >= 9 && (tx.is_valid || tx.era >= Era::Dijkstra)
}

/// `tierRefScriptFee` (`Conway/Tx.hs:132-152`) with any stride and multiplier: the price of a byte
/// is `base` for the first `stride` bytes and `multiplier` times that of the stride before for
/// each further one. The sum is exact and rounded down once.
pub(super) fn ref_script_fee(
    base: &Rational,
    stride: u32,
    multiplier: &Rational,
    size: u64,
) -> u64 {
    let ratio = |r: &Rational| BigRational::new(r.numerator.into(), r.denominator.max(1).into());
    let whole = |n: u64| BigRational::from_integer(BigInt::from(n));
    let (mut price, multiplier) = (ratio(base), ratio(multiplier));
    let stride = u64::from(stride.max(1));
    let (mut fee, mut left) = (BigRational::zero(), size);
    while left >= stride {
        fee += whole(stride) * &price;
        price *= &multiplier;
        left -= stride;
    }
    fee += whole(left) * price;
    fee.floor().to_integer().to_u64().unwrap_or(u64::MAX)
}

// ---------------------------------------------------------------------------
// Scripts
// ---------------------------------------------------------------------------

/// The reference scripts on the outputs that `tx` itself creates at any level, its collateral
/// return included whatever `isValid` says. A Dijkstra transaction may run them (CIP-0172,
/// `getRefScriptsFromCreatedTxOuts`, `UTxO.hs:221-233`): they are among the scripts it provides
/// (`getDijkstraScriptsProvided`, L207-219) and among the reference scripts of the witness checks
/// (`Rules/Utxow.hs:285-288`), so a copy in the witness set is one too many. They do not count for
/// the size and the price of the reference scripts. Empty before Dijkstra.
pub(crate) fn created_reference_scripts(tx: &Transaction) -> impl Iterator<Item = &ScriptRef> {
    let tx = (tx.era >= Era::Dijkstra).then_some(tx);
    tx.into_iter()
        .flat_map(|tx| {
            let of_levels = tx.levels().flat_map(|level| level.outputs);
            of_levels.chain(&tx.body.collateral_return)
        })
        .filter_map(|output| output.script_ref.as_ref())
}

/// `plutusLegacyModeStAnnTxG` (`Dijkstra.hs:206-215`): the transaction needs a script of PlutusV1
/// to V3 and provides it. Such a script takes a withdrawal for the whole balance of the account.
pub(super) fn is_in_legacy_mode(tx: &Transaction, utxo_set: &dyn UtxoLookup) -> bool {
    let provided = super::plutus_script_version_map(tx, utxo_set);
    if !provided.values().any(|language| *language <= 3) {
        return false;
    }
    let needed = super::phase1::script_hashes_needed(tx, utxo_set);
    let is_old = |hash| provided.get(hash).is_some_and(|language| *language <= 3);
    needed.iter().any(is_old)
}

// ---------------------------------------------------------------------------
// Withdrawals (ENTITIES)
// ---------------------------------------------------------------------------

/// What ENTITIES demands of the withdrawals of a phase-2-valid transaction
/// (`Rules/Entities.hs:291-303`, L345-410).
///
/// Conway wants a delegation to a DRep and exactly the balance. Dijkstra dropped the first and
/// takes any amount up to the balance, unless the transaction is in legacy mode, where the
/// top-level amount must be the balance or zero. `original` are the accounts before the
/// transaction, `current` those its sub-transactions leave.
///
/// An account on another network counts as missing (`categorizeWithdrawals`,
/// `Cardano/Ledger/State/Account.hs:219-252` of cardano-ledger-core).
///
/// SUBENTITIES asks of a sub-transaction only that the accounts are there, before the transaction
/// and when its turn comes (`Rules/SubEntities.hs:237-285`): the amounts are the top level's
/// matter, over all levels together.
pub(super) fn check_withdrawals(
    tx: &Transaction,
    (is_sub, failing): (bool, bool),
    utxo_set: &dyn UtxoLookup,
    network: Option<NetworkId>,
    original: &Accounts,
    current: &Accounts,
    errors: &mut Vec<ValidationError>,
) {
    let top = &tx.body.withdrawals;
    let subs = &tx.body.sub_transactions;
    if top.is_empty() && subs.iter().all(|sub| sub.withdrawals.is_empty()) {
        return;
    }
    let balance = |accounts: &Accounts, address: &[u8]| {
        let key = dijkstra_account_key(address)?;
        if network.is_some_and(|n| address[0] & 0x01 != n.to_u8()) {
            return None;
        }
        accounts.get(&key).map(|b| b.0)
    };
    let missing = |accounts: &Accounts| -> Vec<(String, u64)> {
        // An address that is none is refused by `check_withdrawal_addresses`.
        top.iter()
            .filter(|(a, _)| dijkstra_account_key(a).is_some() && balance(accounts, a).is_none())
            .map(|(a, amount)| (hex_encode(a), amount.0))
            .collect()
    };
    if is_sub {
        let mut gone = missing(original);
        if gone.is_empty() {
            gone = missing(current);
        }
        if !gone.is_empty() {
            errors.push(ValidationError::ConwayWithdrawalsMissingAccounts { missing: gone });
        }
        return;
    }
    let legacy = is_in_legacy_mode(tx, utxo_set);

    // `validateWithdrawalsAgainstOriginalAccounts`, L345-388.
    //
    // Haskell sums by address. Two addresses of one account differ in the network, so one of them
    // has no balance; without a configured network neither may pass on its own.
    let mut sums: BTreeMap<Hash32, (&Vec<u8>, u64, u128)> = BTreeMap::new();
    let of_top = (!legacy).then_some(top);
    for (address, amount) in subs.iter().map(|s| &s.withdrawals).chain(of_top).flatten() {
        let key = dijkstra_account_key(address);
        if let Some((key, balance)) = key.zip(balance(original, address)) {
            sums.entry(key).or_insert((address, balance, 0)).2 += u128::from(amount.0);
        }
    }
    let exceeded: Vec<(String, u64, u64)> = sums
        .into_values()
        .filter_map(|(address, balance, sum)| {
            let sum_64 = u64::try_from(sum).unwrap_or(u64::MAX);
            (sum > u128::from(balance)).then(|| (hex_encode(address), sum_64, balance))
        })
        .collect();
    let gone = if legacy { vec![] } else { missing(original) };
    let elsewhere = |a: &Vec<u8>| network.is_some_and(|n| a[0] & 0x01 != n.to_u8());
    let failed = failing
        || !gone.is_empty()
        || !exceeded.is_empty()
        || top.keys().any(|a| !a.is_empty() && elsewhere(a));
    if !gone.is_empty() {
        errors.push(ValidationError::ConwayWithdrawalsMissingAccounts { missing: gone });
    }
    if !exceeded.is_empty() {
        errors.push(ValidationError::WithdrawalsExceedAccountBalance { exceeded });
    }
    // L294-303: only when nothing has failed.
    if failed {
        return;
    }
    // `validateWithdrawalsAgainstCurrentAccounts`, L390-410.
    let gone = missing(current);
    if !gone.is_empty() {
        errors.push(ValidationError::ConwayWithdrawalsMissingAccounts { missing: gone });
    }
    if legacy {
        let incomplete: Vec<(String, u64, u64)> = top
            .iter()
            .filter_map(|(address, amount)| {
                let balance = balance(current, address)?;
                let drains = amount.0 == 0 || amount.0 == balance;
                (!drains).then(|| (hex_encode(address), amount.0, balance))
            })
            .collect();
        if !incomplete.is_empty() {
            errors.push(ValidationError::ConwayIncompleteWithdrawals { incomplete });
        }
    }
}

/// Every key of a map of withdrawals is an account address. Haskell cannot decode another one, and
/// dugite's decoder refuses it too: this is for a transaction built in memory.
pub(super) fn check_withdrawal_addresses(tx: &Transaction, errors: &mut Vec<ValidationError>) {
    let subs = tx.body.sub_transactions.iter().map(|s| &s.withdrawals);
    for address in subs.chain([&tx.body.withdrawals]).flat_map(BTreeMap::keys) {
        if dijkstra_account_key(address).is_none() {
            let key = hex_encode(address);
            errors.push(ValidationError::WithdrawalKeyNotAnAccount { key });
        }
    }
}

/// The balance intervals and direct deposits of the top level (`Rules/Entities.hs:285-320`).
/// `original` are the accounts before the transaction, `after_subs` those its sub-transactions
/// leave.
pub(super) fn check_accounts(
    body: &TransactionBody,
    original: &Accounts,
    after_subs: &Accounts,
    network: Option<NetworkId>,
    errors: &mut Vec<ValidationError>,
) {
    let (current, starting) = (
        &body.account_balance_intervals,
        &body.starting_account_balance_intervals,
    );
    check_intervals(current, after_subs, network, &CURRENT, errors);
    check_intervals(starting, original, network, &accounts::STARTING, errors);
    let (deposits, certificates) = (&body.direct_deposits, &body.certificates);
    check_direct_deposits(deposits, certificates, after_subs, network, errors);
}

/// What the withdrawals leave of `balance` on the account `key`. CERTS runs after
/// `applyWithdrawals` (`Rules/Entities.hs:305-313`), which subtracts, so an account is
/// deregistered in the same transaction only if the withdrawal took all of it.
pub(super) fn balance_after(withdrawals: &Withdrawals, key: &Hash32, balance: Lovelace) -> u64 {
    let of_the_account = withdrawals
        .iter()
        .filter(|(address, _)| dijkstra_account_key(address).as_ref() == Some(key));
    of_the_account.fold(balance.0, |left, (_, amount)| left.saturating_sub(amount.0))
}

// ---------------------------------------------------------------------------
// Owners of a pool as witnesses (UTXOW)
// ---------------------------------------------------------------------------

/// The registered pools: the parameters in force, and those that wait for the next epoch.
#[derive(Clone, Copy)]
pub(crate) struct RegisteredPools<'a> {
    pub current: &'a Pools,
    pub future: &'a imbl::HashMap<Hash28, PoolRegistration>,
}

/// Whether the owners in the registration `new` have to sign (`validateDijkstraNeededWitnesses`,
/// `Rules/Utxow.hs:512-527`; `poolOwnersWitnessRequired`, `UTxO.hs:187-203`). The operator always
/// has to, and in Conway the owners do too.
///
/// They need not for a phase-2-invalid transaction, nor when the pool is registered and nothing
/// but its BLS key changes: then the operator repeats what they have signed. The parameters that
/// wait for the next epoch count before those in force. Without the pools the owners have to sign.
pub(super) fn owners_must_sign(
    is_valid: bool,
    new: &PoolParams,
    pools: Option<RegisteredPools<'_>>,
) -> bool {
    if !is_valid {
        return false;
    }
    let Some((pools, current)) = pools.and_then(|p| Some((p, p.current.get(&new.operator)?)))
    else {
        return true;
    };
    match pools.future.get(&new.operator) {
        // The account's network is that of the registration (`stakePoolStateToStakePoolParams`).
        None => !is_the_same_pool(new, current, 1),
        Some(waiting) => !is_the_same_pool(new, waiting, 0),
    }
}

/// `==` on `StakePoolParams` without the BLS key. The first `skip` bytes of the account address
/// are not compared: the header, whose credential kind is compared all the same.
fn is_the_same_pool(new: &PoolParams, old: &PoolRegistration, skip: usize) -> bool {
    let account = |a: &[u8]| {
        (
            a.first().map(|h| h & 0xF0),
            a.get(skip..).map(<[u8]>::to_vec),
        )
    };
    let owners = |o: &[Hash28]| o.iter().copied().collect::<std::collections::BTreeSet<_>>();
    let (margin_new, margin_old) = (
        u128::from(new.margin.numerator) * u128::from(old.margin_denominator),
        u128::from(old.margin_numerator) * u128::from(new.margin.denominator),
    );
    let metadata = new.pool_metadata.as_ref();
    new.vrf_keyhash == old.vrf_keyhash
        && new.pledge == old.pledge
        && new.cost == old.cost
        && margin_new == margin_old
        && account(&new.reward_account) == account(&old.reward_account)
        && owners(&new.pool_owners) == owners(&old.owners)
        && new.relays == old.relays
        && metadata.map(|m| &m.url) == old.metadata_url.as_ref()
        && metadata.map(|m| &m.hash) == old.metadata_hash.as_ref()
}

// ---------------------------------------------------------------------------
// Collateral return (UTXO)
// ---------------------------------------------------------------------------

/// `validateOutsideForecast` of every level, the sub-transactions first. Each is judged by its own
/// redeemers and its own interval, whose end is the first slot after it. `horizon` is the first
/// slot without a known time.
pub(super) fn outside_forecast(
    tx: &Transaction,
    horizon: u64,
) -> impl Iterator<Item = ValidationError> + '_ {
    let judge = move |redeemers: &[Redeemer], end: Option<SlotNo>| {
        let slot = end.filter(|end| end.0 >= horizon)?.0;
        (!redeemers.is_empty()).then_some(ValidationError::OutsideForecast { slot })
    };
    let of_subs = tx.body.sub_transactions.iter().filter_map(move |sub| {
        Some(ValidationError::InSubTransaction {
            sub_tx: sub.tx_id.to_hex(),
            error: Box::new(judge(&sub.witness_set.redeemers, sub.ttl)?),
        })
    });
    of_subs.chain(judge(&tx.witness_set.redeemers, tx.body.ttl))
}

/// `validateNoPtrInCollateralReturn` (`Rules/Utxo.hs:249-260`, L433): the collateral return names
/// no stake by a pointer, for either tag and whether or not a script runs. Conway takes one.
pub(super) fn check_collateral_return(tx: &Transaction, errors: &mut Vec<ValidationError>) {
    let output = tx.body.collateral_return.as_ref();
    let has_pointer = output.is_some_and(|o| matches!(o.address, Address::Pointer(_)));
    if tx.era >= Era::Dijkstra && has_pointer {
        errors.push(ValidationError::PtrPresentInCollateralReturn);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ratio(numerator: u64, denominator: u64) -> Rational {
        Rational {
            numerator,
            denominator,
        }
    }

    #[test]
    fn with_conways_stride_and_multiplier_the_price_is_conways() {
        for base in [ratio(15, 1), ratio(1, 7), ratio(0, 1)] {
            for size in [0, 1, 25_599, 25_600, 25_601, 204_800, 1_048_576] {
                assert_eq!(
                    ref_script_fee(&base, 25_600, &ratio(6, 5), size),
                    super::super::scripts::calculate_ref_script_tiered_fee_rational(
                        base.numerator,
                        base.denominator,
                        size
                    ),
                    "{base:?} {size}"
                );
            }
        }
    }

    /// 10 bytes at 1/3, 10 at 1/2, 5 at 3/4: 12 and 1/12, rounded down once.
    #[test]
    fn the_sum_is_rounded_down_not_its_parts() {
        let fee = |size| ref_script_fee(&ratio(1, 3), 10, &ratio(3, 2), size);
        assert_eq!([fee(9), fee(10), fee(20), fee(25)], [3, 3, 8, 12]);
    }
}
