//! The PlutusV4 script context, as the `Data` that a script is given.
//!
//! The translation is `Cardano.Ledger.Dijkstra.TxInfo` (cardano-ledger 12.0.1), the encoding
//! `PlutusLedgerApi.V4.Contexts` and `V4.Data.*` (plutus 1.73). A V4 product type, one with a
//! single constructor, is the plain list of its fields; a sum type is a `Constr` as in V3. The
//! exceptions are the types V4 takes over from V1 to V3 unchanged: `Value`, credentials,
//! certificates, delegatees, voters, votes and output datums.
//!
//! In Dijkstra a transaction is a batch: the top level and its sub-transactions. Each is a level
//! with a `TxInfo` of its own, and every level is resolved against the UTxO before the
//! transaction. A guard of the top level is also shown the whole batch, in a `TopTxInfo`.

use std::collections::BTreeMap;

use dugite_primitives::address::Address;
use dugite_primitives::credentials::Credential;
use dugite_primitives::redeemer_order::{
    ledger_ordered_voters, ledger_ordered_withdrawal_accounts,
};
use dugite_primitives::transaction::{
    AccountBalanceInterval, Certificate, RedeemerTag, Transaction, TransactionOutput, Voter,
    VotingProcedure,
};
use num_bigint::BigInt;

use crate::data::Data;
use crate::phase_two::{ContextError, PhaseTwoError, SlotConfig, TxOutSource};
use crate::populate_gov::{
    certificate_to_plutus, proposal_to_data_v4, vote_to_plutus, voter_to_plutus,
};
use crate::redeemer_resolve::{Provided, ResolvedRedeemer};
use crate::tx_info_populate::{
    credential_to_plutus, datums_to_plutus, output_datum_to_plutus, plutus_data_to_data,
    script_ref_hash, sort_inputs, valid_range_to_posix, value_to_plutus,
};

/// Positions in the list of fields that is a V4 `TxInfo`.
mod field {
    pub const ID: usize = 0;
    pub const INPUTS: usize = 2;
    pub const REFERENCE_INPUTS: usize = 3;
    pub const OUTPUTS: usize = 4;
    pub const TX_CERTS: usize = 6;
    pub const GUARDS: usize = 11;
    pub const PROPOSAL_PROCEDURES: usize = 16;
}

/// The `TxInfo` of one level.
#[derive(Debug, Clone)]
pub struct TxInfoV4 {
    /// The 19 fields, in the order of `PlutusLedgerApi.V4.TxInfo`.
    fields: Vec<Data>,
    /// The same as one value.
    data: Data,
    /// The witness datums by hash, as in the field.
    datums: Vec<([u8; 32], Data)>,
    /// The hashes in the redeemers' purposes.
    redeemer_hashes: Vec<[u8; 28]>,
}

impl TxInfoV4 {
    /// The value that the context holds.
    pub fn data(&self) -> &Data {
        &self.data
    }
}

/// What a guard of the top level sees of the batch, without the datums, which are its own.
#[derive(Debug, Clone)]
pub struct TopTxInfo {
    sub_transactions: Data,
    starting_account_balance_intervals: Data,
    simplified: Data,
}

fn product(fields: Vec<Data>) -> Data {
    Data::List(fields.into())
}

fn maybe(value: Option<Data>) -> Data {
    match value {
        Some(value) => Data::constr(0, vec![value]),
        None => Data::constr(1, vec![]),
    }
}

fn bytes(value: &[u8]) -> Data {
    Data::B(value.into())
}

fn coin(value: u64) -> Data {
    Data::I(value.into())
}

fn credential(value: &Credential) -> Data {
    credential_to_plutus(value).to_data()
}

/// A map whose keys are accounts, in the order of the ledger's map. The network that is part of
/// the ledger's key is not shown. An account identifier is encoded as its credential.
fn by_account<V>(
    accounts: &BTreeMap<Vec<u8>, V>,
    value: impl Fn(&V) -> Data,
) -> Result<Data, PhaseTwoError> {
    let mut entries = Vec::with_capacity(accounts.len());
    for account in ledger_ordered_withdrawal_accounts(accounts) {
        let Ok(Address::Reward(address)) = Address::from_bytes(account) else {
            return Err(PhaseTwoError::Internal(format!(
                "{} is not an account address",
                hex::encode(account)
            )));
        };
        entries.push((credential(&address.stake), value(&accounts[account])));
    }
    Ok(Data::Map(entries.into()))
}

fn balance_intervals(
    intervals: &[(Vec<u8>, AccountBalanceInterval)],
) -> Result<Data, PhaseTwoError> {
    let intervals: BTreeMap<Vec<u8>, &AccountBalanceInterval> = intervals
        .iter()
        .map(|(account, interval)| (account.clone(), interval))
        .collect();
    by_account(&intervals, |interval| {
        match (interval.exact, interval.lower, interval.upper) {
            (Some(exact), _, _) => Data::constr(3, vec![coin(exact.0)]),
            (_, Some(lower), Some(upper)) => Data::constr(2, vec![coin(lower.0), coin(upper.0)]),
            (_, Some(lower), None) => Data::constr(0, vec![coin(lower.0)]),
            // One without any bound does not decode.
            (_, None, upper) => Data::constr(1, vec![coin(upper.map_or(0, |upper| upper.0))]),
        }
    })
}

/// `transValidityInterval`: two optional times, the first inclusive and the second exclusive.
fn time_range(
    start: Option<u64>,
    end: Option<u64>,
    slots: &SlotConfig,
) -> Result<Data, PhaseTwoError> {
    let range = valid_range_to_posix(start, end, slots)?;
    let time = |time: Option<i128>| maybe(time.map(|time| Data::I(time.into())));
    Ok(product(vec![time(range.lower), time(range.upper)]))
}

fn out_ref(tx_id: &[u8; 32], index: u64) -> Data {
    product(vec![bytes(tx_id), Data::I(index.into())])
}

/// `transTxOutV4`. An address with a pointer has no translation, and neither has a Byron one.
fn output(out: &TransactionOutput, source: TxOutSource) -> Result<Data, PhaseTwoError> {
    let (payment, stake) = match &out.address {
        Address::Base(address) => (&address.payment, Some(credential(&address.stake))),
        Address::Enterprise(address) => (&address.payment, None),
        Address::Pointer(_) => {
            return Err(PhaseTwoError::Context(
                ContextError::PointerPresentInOutput(source),
            ))
        }
        Address::Byron(_) => return Err(PhaseTwoError::ByronTxOutInContext(source)),
        Address::Reward(_) => {
            return Err(PhaseTwoError::Internal(
                "an output's address is an account address".into(),
            ))
        }
    };
    let reference_script = out.script_ref.as_ref().map(script_ref_hash);
    Ok(product(vec![
        product(vec![credential(payment), maybe(stake)]),
        value_to_plutus(&out.value).to_data(),
        output_datum_to_plutus(&out.datum).to_data(),
        maybe(reference_script.map(|hash| bytes(&hash))),
    ]))
}

fn certificate(certificate: &Certificate, major_pv: u32) -> Result<Data, PhaseTwoError> {
    // The deposit is a plain amount, where V3 has an optional one.
    match certificate {
        Certificate::ConwayStakeRegistration {
            credential: who,
            deposit,
        } => Ok(Data::constr(0, vec![credential(who), coin(deposit.0)])),
        Certificate::ConwayStakeDeregistration {
            credential: who,
            refund,
        } => Ok(Data::constr(1, vec![credential(who), coin(refund.0)])),
        other => certificate_to_plutus(other, major_pv).map(|certificate| certificate.0),
    }
}

type Votes =
    BTreeMap<Voter, BTreeMap<dugite_primitives::transaction::GovActionId, VotingProcedure>>;

fn voting_procedures(votes: &Votes) -> Data {
    let of_voter = |voter: &Voter| {
        let votes = votes[voter].iter().map(|(action, procedure)| {
            let action = out_ref(&action.transaction_id.0, action.action_index.into());
            (action, vote_to_plutus(&procedure.vote).to_data())
        });
        let votes: Vec<(Data, Data)> = votes.collect();
        (voter_to_plutus(voter).to_data(), Data::Map(votes.into()))
    };
    let voters: Vec<(Data, Data)> = ledger_ordered_voters(votes)
        .into_iter()
        .map(of_voter)
        .collect();
    Data::Map(voters.into())
}

fn missing(what: &str, index: u32) -> PhaseTwoError {
    PhaseTwoError::Internal(format!(
        "a redeemer is for {what} {index}, which is not there"
    ))
}

/// What a script runs for, with the item's fields as `ScriptPurpose` and `ScriptInfo` have them.
fn item(
    tx: &Transaction,
    redeemer: &ResolvedRedeemer,
    major_pv: u32,
) -> Result<(u64, Vec<Data>), PhaseTwoError> {
    use crate::script_context::ScriptPurpose as P;
    let index = redeemer.index;
    Ok(match &redeemer.purpose {
        P::Minting(policy) => (0, vec![bytes(policy)]),
        P::Spending(input) => (1, vec![out_ref(&input.tx_id, input.idx)]),
        P::Rewarding(account) => (2, vec![account.to_data()]),
        P::Certifying(..) => {
            let found = tx.body.certificates.get(index as usize);
            let found = found.ok_or_else(|| missing("certificate", index))?;
            (3, vec![coin(index.into()), certificate(found, major_pv)?])
        }
        P::Voting(voter) => (4, vec![voter.to_data()]),
        P::Proposing(..) => {
            let found = tx.body.proposal_procedures.get(index as usize);
            let found = found.ok_or_else(|| missing("proposal", index))?;
            (5, vec![coin(index.into()), proposal_to_data_v4(found)?])
        }
        P::Guarding(_) => (6, vec![coin(index.into())]),
    })
}

/// The place of a purpose in the order of the ledger's map of redeemers.
fn rank(tag: &RedeemerTag) -> u8 {
    crate::populate_v3::purpose_rank(tag)
}

/// `toPlutusTxInfo` for V4: the `TxInfo` of `tx`, one level of a batch, whose place among the
/// sub-transactions is `sub_index`. `redeemers` are those of the level.
pub(crate) fn tx_info(
    tx: &Transaction,
    sub_index: Option<usize>,
    redeemers: &[ResolvedRedeemer],
    provided: &Provided,
    slots: &SlotConfig,
    major_pv: u32,
) -> Result<TxInfoV4, PhaseTwoError> {
    let body = &tx.body;
    let valid_range = time_range(
        body.validity_interval_start.map(|slot| slot.0),
        body.ttl.map(|slot| slot.0),
        slots,
    )?;
    let resolve = |inputs: &[dugite_primitives::transaction::TransactionInput]| {
        let resolve = |input: &dugite_primitives::transaction::TransactionInput| {
            let tx_id = input.transaction_id.0;
            let index = input.index;
            let source = TxOutSource::FromInput { tx_id, index };
            let resolved = output(provided.output(input)?, source)?;
            Ok(product(vec![out_ref(&tx_id, index.into()), resolved]))
        };
        let resolved: Result<_, PhaseTwoError> = inputs.iter().map(resolve).collect();
        resolved.map(product)
    };
    let sorted = sort_inputs(&body.inputs);
    let sorted_refs = sort_inputs(&body.reference_inputs);
    let inputs = resolve(&sorted)?;
    let reference_inputs = resolve(&sorted_refs)?;
    crate::tx_info_populate::check_reference_inputs_are_disjoint(&sorted, &sorted_refs)?;
    let outputs = body.outputs.iter().enumerate();
    let outputs = outputs
        .map(|(index, out)| {
            let index = index as u32;
            output(out, TxOutSource::FromOutput { index })
        })
        .collect::<Result<_, _>>()?;
    let certificates = body
        .certificates
        .iter()
        .map(|found| certificate(found, major_pv))
        .collect::<Result<_, _>>()?;

    let mut ordered: Vec<&ResolvedRedeemer> = redeemers.iter().collect();
    ordered.sort_by_key(|redeemer| (rank(&redeemer.tag), redeemer.index));
    let mut purposes = Vec::with_capacity(ordered.len());
    for redeemer in &ordered {
        let (tag, item) = item(tx, redeemer, major_pv)?;
        let mut fields = vec![bytes(&redeemer.script_hash)];
        fields.extend(item);
        let purpose = Data::constr(tag, fields);
        purposes.push((purpose, plutus_data_to_data(redeemer.redeemer_data)));
    }

    let datums = datums_to_plutus(
        &tx.witness_set.plutus_data,
        tx.witness_set.raw_plutus_data_cbor.as_deref(),
    )?;
    let proposals = body
        .proposal_procedures
        .iter()
        .map(proposal_to_data_v4)
        .collect::<Result<_, _>>()?;
    let mint = crate::tx_info_populate::mint_to_plutus(&body.mint).to_data();
    let lovelace = |amount: &dugite_primitives::value::Lovelace| coin(amount.0);
    let fields = vec![
        bytes(&tx.hash.0),
        maybe(sub_index.map(|index| coin(index as u64))),
        inputs,
        reference_inputs,
        product(outputs),
        mint,
        product(certificates),
        by_account(&body.withdrawals, lovelace)?,
        by_account(&body.direct_deposits, lovelace)?,
        balance_intervals(&body.account_balance_intervals)?,
        valid_range,
        product(body.guards.iter().map(credential).collect()),
        required_guards(tx),
        Data::Map(purposes.into()),
        datum_map(datums.iter()),
        voting_procedures(&body.voting_procedures),
        product(proposals),
        maybe(body.treasury_value.map(|amount| coin(amount.0))),
        coin(body.donation.map_or(0, |amount| amount.0)),
    ];
    Ok(TxInfoV4 {
        data: product(fields.clone()),
        fields,
        datums,
        redeemer_hashes: ordered.iter().map(|r| r.script_hash).collect(),
    })
}

fn datum_map<'a>(datums: impl Iterator<Item = &'a ([u8; 32], Data)>) -> Data {
    let entries: Vec<(Data, Data)> = datums
        .map(|(hash, datum)| (bytes(hash), datum.clone()))
        .collect();
    Data::Map(entries.into())
}

fn required_guards(tx: &Transaction) -> Data {
    let mut guards: Vec<_> = tx.body.required_top_level_guards.iter().collect();
    guards.sort_by(|a, b| a.0.cmp_ledger(&b.0));
    let guards: Vec<(Data, Data)> = guards
        .into_iter()
        .map(|(guard, datum)| {
            let datum = datum.as_ref().map(plutus_data_to_data);
            (credential(guard), maybe(datum))
        })
        .collect();
    Data::Map(guards.into())
}

/// The part of the `TopTxInfo` that all guards of the top level share. `levels` are the
/// sub-transactions in their order and then the top level (`transGuardingTopTxInfo`).
pub(crate) fn top_tx_info(
    levels: &[(&Transaction, &TxInfoV4)],
    slots: &SlotConfig,
) -> Result<TopTxInfo, PhaseTwoError> {
    let Some(((top, _), subs)) = levels.split_last() else {
        return Err(PhaseTwoError::Internal("a batch has a top level".into()));
    };
    let each = |field: usize| -> Vec<Data> {
        let fields = levels.iter().map(|(_, info)| info.fields[field].clone());
        fields.collect()
    };
    let concatenated = |field: usize| {
        let mut all = Vec::new();
        for list in each(field) {
            if let Data::List(items) = list {
                all.extend(items.iter().cloned());
            }
        }
        product(all)
    };
    let bodies = || levels.iter().map(|(tx, _)| &tx.body);

    // The entries of one sign are taken from every level before they are added up.
    let minted = |keep: fn(i64) -> bool| {
        let mut sum: BTreeMap<[u8; 28], BTreeMap<&[u8], BigInt>> = BTreeMap::new();
        for (policy, assets) in bodies().flat_map(|body| &body.mint) {
            for (name, amount) in assets.iter().filter(|(_, amount)| keep(**amount)) {
                let assets = sum.entry(policy.0).or_default();
                *assets.entry(&name.0).or_default() += *amount;
            }
        }
        let policies = sum.into_iter().map(|(policy, assets)| {
            let assets = assets.into_iter();
            let assets = assets.map(|(name, amount)| (bytes(name), Data::I(amount.into())));
            (bytes(&policy), Data::Map(assets.collect::<Vec<_>>().into()))
        });
        Data::Map(policies.collect::<Vec<_>>().into())
    };
    let summed = |amounts: fn(
        &dugite_primitives::transaction::TransactionBody,
    ) -> &BTreeMap<Vec<u8>, dugite_primitives::value::Lovelace>| {
        let mut sum: BTreeMap<Vec<u8>, BigInt> = BTreeMap::new();
        for (account, amount) in bodies().flat_map(amounts) {
            *sum.entry(account.clone()).or_default() += amount.0;
        }
        by_account(&sum, |amount| Data::I(amount.clone().into()))
    };

    let starts = bodies().filter_map(|body| body.validity_interval_start);
    let ends = bodies().filter_map(|body| body.ttl);
    let valid_range = time_range(
        starts.max().map(|slot| slot.0),
        ends.min().map(|slot| slot.0),
        slots,
    )?;

    let mut required: Vec<&Credential> = bodies()
        .flat_map(|body| &body.required_top_level_guards)
        .map(|(guard, _)| guard)
        .collect();
    required.sort_by(|a, b| a.cmp_ledger(b));
    required.dedup();

    let mut redeemer_hashes: Vec<[u8; 28]> = levels
        .iter()
        .flat_map(|(_, info)| &info.redeemer_hashes)
        .copied()
        .collect();
    redeemer_hashes.sort_unstable();
    redeemer_hashes.dedup();

    let mut datums: BTreeMap<[u8; 32], &([u8; 32], Data)> = BTreeMap::new();
    for datum in levels.iter().flat_map(|(_, info)| &info.datums) {
        datums.entry(datum.0).or_insert(datum);
    }

    // `Semigroup VotingProcedures`: of two votes on one action the later one stands.
    let mut votes: Votes = BTreeMap::new();
    for (voter, of_voter) in bodies().flat_map(|body| &body.voting_procedures) {
        let of_voter = of_voter.iter().map(|(id, vote)| (id.clone(), vote.clone()));
        votes.entry(voter.clone()).or_default().extend(of_voter);
    }

    let donations: BigInt = bodies()
        .filter_map(|body| body.donation)
        .map(|amount| BigInt::from(amount.0))
        .sum();
    let treasury = bodies().find_map(|body| body.treasury_value);
    let simplified = vec![
        product(each(field::ID)),
        concatenated(field::INPUTS),
        concatenated(field::REFERENCE_INPUTS),
        concatenated(field::OUTPUTS),
        minted(|amount| amount > 0),
        minted(|amount| amount < 0),
        concatenated(field::TX_CERTS),
        summed(|body| &body.withdrawals)?,
        summed(|body| &body.direct_deposits)?,
        valid_range,
        concatenated(field::GUARDS),
        product(required.into_iter().map(credential).collect()),
        product(redeemer_hashes.iter().map(|hash| bytes(hash)).collect()),
        datum_map(datums.into_values()),
        voting_procedures(&votes),
        concatenated(field::PROPOSAL_PROCEDURES),
        maybe(treasury.map(|amount| coin(amount.0))),
        Data::I(donations.into()),
    ];
    Ok(TopTxInfo {
        sub_transactions: product(subs.iter().map(|(_, info)| info.data.clone()).collect()),
        starting_account_balance_intervals: balance_intervals(
            &top.body.starting_account_balance_intervals,
        )?,
        simplified: product(simplified),
    })
}

/// What the levels of the batch give the guard with this hash, by transaction.
pub(crate) fn guard_datums<'a>(
    levels: impl Iterator<Item = &'a Transaction>,
    guard: &[u8; 28],
) -> Data {
    let is_it = |found: &Credential| matches!(found, Credential::Script(hash) if hash.0 == *guard);
    let mut datums: BTreeMap<[u8; 32], Data> = BTreeMap::new();
    for tx in levels {
        let required = &tx.body.required_top_level_guards;
        let found = required.iter().find(|(found, _)| is_it(found));
        if let Some((_, Some(datum))) = found {
            datums.insert(tx.hash.0, plutus_data_to_data(datum));
        }
    }
    let datums = datums.into_iter().map(|(tx, datum)| (bytes(&tx), datum));
    Data::Map(datums.collect::<Vec<_>>().into())
}

/// `toPlutusV4Args`: the one argument of the script that `redeemer` is for. `top` is what a guard
/// sees of the batch, which is nothing in a sub-transaction.
pub(crate) fn script_context(
    tx: &Transaction,
    info: &TxInfoV4,
    redeemer: &ResolvedRedeemer,
    top: Option<(&TopTxInfo, Data)>,
    major_pv: u32,
) -> Result<Data, PhaseTwoError> {
    let (tag, mut fields) = item(tx, redeemer, major_pv)?;
    match redeemer.tag {
        RedeemerTag::Spend => fields.push(maybe(spending_datum(info, redeemer.index)?)),
        RedeemerTag::Guarding => fields.push(maybe(top.map(|(top, datums)| {
            product(vec![
                top.sub_transactions.clone(),
                datums,
                top.starting_account_balance_intervals.clone(),
                top.simplified.clone(),
            ])
        }))),
        _ => {}
    }
    Ok(product(vec![
        info.data.clone(),
        plutus_data_to_data(redeemer.redeemer_data),
        Data::constr(tag, fields),
        bytes(&redeemer.script_hash),
    ]))
}

/// The datum of the spent output, when it has one that is known.
fn spending_datum(info: &TxInfoV4, index: u32) -> Result<Option<Data>, PhaseTwoError> {
    let datum = (|| {
        let Data::List(inputs) = &info.fields[field::INPUTS] else {
            return None;
        };
        let Data::List(input) = inputs.get(index as usize)? else {
            return None;
        };
        let Data::List(output) = input.get(1)? else {
            return None;
        };
        output.get(2)
    })();
    let Some(Data::Constr(tag, datum)) = datum else {
        return Err(missing("input", index));
    };
    Ok(match (tag, datum.get(0)) {
        (tag, Some(Data::B(hash))) if *tag == num_bigint::BigInt::from(1) => {
            let found = info.datums.binary_search_by(|(h, _)| h[..].cmp(hash));
            found.ok().map(|at| info.datums[at].1.clone())
        }
        (_, datum) => datum.cloned(),
    })
}
