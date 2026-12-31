//! The automatic balance of `transaction build`, as cardano-cli 11.7 does it: cardano-api
//! 11.12.0.0, `Cardano.Api.Experimental.Tx.Internal.Fee.makeTransactionBodyAutoBalance`, for the
//! transactions that need no script. One that does is refused. Version 12.0.1 counts the
//! sub-transactions of a Dijkstra transaction as well.

use super::min_fee::{elements, entries, pairs, Measured, Parameters};
use super::transaction::{min_lovelace, ParsedTxOutput};
use super::tx_file::{TxEra, SUB_TRANSACTIONS};
use super::utxo_reply::{script_ref_size, UtxoEntry};
use anyhow::{anyhow, bail, ensure, Context, Result};
use dugite_primitives::address::Address;
use dugite_primitives::credentials::Credential;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::transaction::{
    Certificate, GovAction, TransactionBody, TransactionInput, Voter,
};
use dugite_primitives::value::Value;
use minicbor::Decoder;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// What the node knows about the transaction.
pub(super) struct Ledger {
    /// The outputs behind the inputs and the reference inputs
    pub utxo: Vec<UtxoEntry>,
    pub parameters: Parameters,
    /// The registered pools
    pub pools: HashSet<Hash28>,
    /// The deposits of the stake credentials that the transaction deregisters
    pub deposits: HashMap<Credential, u64>,
}

/// Lovelace and tokens, below zero where the transaction gives more than it takes.
#[derive(Clone, Default)]
struct Amounts {
    lovelace: i128,
    tokens: BTreeMap<(Vec<u8>, Vec<u8>), i128>,
}

impl Amounts {
    fn add(&mut self, value: &Value, sign: i128) {
        self.lovelace += sign * i128::from(value.coin.0);
        for (policy, assets) in &value.multi_asset {
            for (name, quantity) in assets {
                let token = (policy.as_ref().to_vec(), name.0.clone());
                *self.tokens.entry(token).or_default() += sign * i128::from(*quantity);
            }
        }
    }

    /// How much is below zero, without the sign.
    fn missing(&self) -> Vec<String> {
        let lovelace = (self.lovelace < 0).then(|| format!("{} Lovelace", -self.lovelace));
        let tokens = self.tokens.iter().filter(|(_, quantity)| **quantity < 0);
        let tokens = tokens.map(|((policy, name), quantity)| {
            format!(
                "{} {}.{}",
                -quantity,
                hex::encode(policy),
                hex::encode(name)
            )
        });
        lovelace.into_iter().chain(tokens).collect()
    }

    fn check_not_negative(&self) -> Result<()> {
        let missing = self.missing();
        if !missing.is_empty() {
            bail!(
                "the balance of the transaction is negative: -{}. Give more inputs, or inputs with \
                 more in them",
                missing.join(", -")
            );
        }
        Ok(())
    }

    /// `None` if nothing is left.
    fn output(&self, address: &str) -> Result<Option<ParsedTxOutput>> {
        let mut tokens = Vec::new();
        for ((policy, name), quantity) in &self.tokens {
            if *quantity != 0 {
                let quantity =
                    u64::try_from(*quantity).context("the change has too many tokens")?;
                tokens.push((hex::encode(policy), hex::encode(name), quantity));
            }
        }
        if self.lovelace == 0 && tokens.is_empty() {
            return Ok(None);
        }
        Ok(Some(ParsedTxOutput {
            address: address.to_string(),
            lovelace: u64::try_from(self.lovelace).context("the change is too large")?,
            tokens,
            datum: None,
            script_ref: None,
        }))
    }
}

/// A transaction whose fee and change are to be found.
pub(super) struct Unbalanced {
    body: TransactionBody,
    /// How many `--tx-in` were given, repeated ones included
    inputs_given: u64,
    /// The keys that must sign, but for those of the inputs
    signers: BTreeSet<Hash28>,
    era: TxEra,
    subs: Vec<Sub>,
}

/// What a sub-transaction of a Dijkstra transaction takes and gives. It is signed already, and its
/// size is in the body.
struct Sub {
    id: Hash32,
    inputs: BTreeSet<TransactionInput>,
    reference_inputs: BTreeSet<TransactionInput>,
    certificates: Vec<Certificate>,
    proposals: usize,
    /// What it takes, less what it gives, but for its inputs and deposits
    moved: Amounts,
    /// Size and lovelace of each output
    outputs: Vec<(u64, u64)>,
}

/// The sub-transactions in `cbor`, the body.
fn sub_transactions(cbor: &[u8], body: &TransactionBody) -> Result<Vec<Sub>> {
    // The sizes of the outputs are not in the decoded transaction.
    let mut sizes = Vec::new();
    for (key, value) in entries(cbor)? {
        if key != SUB_TRANSACTIONS {
            continue;
        }
        for sub in elements(value)? {
            let [body, witnesses, _] = elements(sub)?[..] else {
                bail!("a sub-transaction has three parts");
            };
            if entries(witnesses)?.iter().any(|(key, _)| *key == 5) {
                return Err(needs_script("a sub-transaction"));
            }
            let outputs = entries(body)?.into_iter().find(|(key, _)| *key == 1);
            let outputs = outputs.map_or(Ok(Vec::new()), |(_, outputs)| elements(outputs))?;
            sizes.push(outputs.iter().map(|output| output.len() as u64).collect());
        }
    }
    ensure!(
        sizes.len() == body.sub_transactions.len(),
        "the transaction has other sub-transactions than expected"
    );
    let mut spent: HashSet<&TransactionInput> = body.inputs.iter().collect();
    let subs = body.sub_transactions.iter().zip(sizes);
    let subs = subs.map(|(sub, sizes): (_, Vec<u64>)| {
        if sub.inputs.is_empty() {
            bail!("the sub-transaction {} has no input", sub.tx_id);
        }
        if let Some(twice) = sub.inputs.iter().find(|input| !spent.insert(input)) {
            bail!("the input {twice} is spent twice");
        }
        let mut moved = Amounts::default();
        for output in &sub.outputs {
            moved.add(&output.value, -1);
        }
        for (policy, assets) in &sub.mint {
            for (name, quantity) in assets {
                let token = (policy.as_ref().to_vec(), name.0.clone());
                *moved.tokens.entry(token).or_default() += i128::from(*quantity);
            }
        }
        moved.lovelace += sub
            .withdrawals
            .values()
            .map(|c| i128::from(c.0))
            .sum::<i128>();
        let given = sub.direct_deposits.values().chain(&sub.donation);
        moved.lovelace -= given.map(|c| i128::from(c.0)).sum::<i128>();
        let coins = sub.outputs.iter().map(|output| output.value.coin.0);
        Ok(Sub {
            id: sub.tx_id,
            inputs: sub.inputs.iter().cloned().collect(),
            reference_inputs: sub.reference_inputs.iter().cloned().collect(),
            certificates: sub.certificates.clone(),
            proposals: sub.proposal_procedures.len(),
            moved,
            outputs: sizes.into_iter().zip(coins).collect(),
        })
    });
    subs.collect()
}

/// The credentials and pools that the certificates so far have registered.
#[derive(Default)]
struct Registered<'a> {
    credentials: HashSet<&'a Credential>,
    pools: HashSet<Hash28>,
}

impl Unbalanced {
    /// `body` has no change output yet; its fee does not matter.
    pub fn new(era: TxEra, cbor: &[u8], inputs_given: usize) -> Result<Self> {
        let transaction = match era {
            // [body, no witnesses, valid, no auxiliary data]
            TxEra::Conway => [&[0x84][..], cbor, &[0xa0, 0xf5, 0xf6]].concat(),
            TxEra::Dijkstra => [&[0x83][..], cbor, &[0xa0, 0xf6]].concat(),
        };
        let body = dugite_serialization::decode_transaction(era.index(), &transaction)
            .map_err(|e| anyhow!("the transaction does not decode: {e}"))?
            .body;
        let subs = match era {
            TxEra::Conway => Vec::new(),
            TxEra::Dijkstra => sub_transactions(cbor, &body)?,
        };
        let signers = signers(&body)?;
        Ok(Self {
            body,
            inputs_given: inputs_given as u64,
            signers,
            era,
            subs,
        })
    }

    /// The certificates in the order in which they apply, those of the sub-transactions first.
    fn certificates(&self) -> impl Iterator<Item = &Certificate> {
        let subs = self.subs.iter().flat_map(|sub| &sub.certificates);
        subs.chain(&self.body.certificates)
    }

    /// The inputs and the reference inputs, those of the sub-transactions too.
    pub fn all_inputs(&self) -> Vec<(Hash32, u32)> {
        let own = self.body.inputs.iter().chain(&self.body.reference_inputs);
        let subs = self.subs.iter();
        let subs = subs.flat_map(|sub| sub.inputs.iter().chain(&sub.reference_inputs));
        own.chain(subs)
            .map(|input| (input.transaction_id, input.index))
            .collect()
    }

    pub fn registers_a_pool(&self) -> bool {
        let mut certificates = self.certificates();
        certificates.any(|certificate| matches!(certificate, Certificate::PoolRegistration(_)))
    }

    /// The stake credentials that it deregisters, if the certificate does not say what the deposit
    /// was.
    pub fn deregistered(&self) -> BTreeSet<&Credential> {
        if self.era == TxEra::Dijkstra {
            return BTreeSet::new();
        }
        let certificates = self.body.certificates.iter();
        certificates.filter_map(deregistration).collect()
    }

    /// The outputs behind `inputs`; an input that the node does not know is an error.
    fn outputs_of<'a>(
        inputs: impl Iterator<Item = &'a TransactionInput>,
        ledger: &'a Ledger,
    ) -> Result<Vec<&'a UtxoEntry>> {
        let (mut found, mut missing) = (Vec::new(), Vec::new());
        for input in inputs {
            match ledger.utxo.iter().find(|entry| entry.input == *input) {
                Some(entry) => found.push(entry),
                None => missing.push(input.to_string()),
            }
        }
        if !missing.is_empty() {
            bail!(
                "the following transaction inputs are not in the UTxO: {}",
                missing.join(", ")
            );
        }
        Ok(found)
    }

    /// What is left for the fee and the change: the ledger's `evalBalanceTxBody`. And what each
    /// sub-transaction takes less what it gives.
    fn left(&self, ledger: &Ledger) -> Result<(Amounts, Vec<Amounts>)> {
        let mut registered = Registered::default();
        let mut subs = Vec::new();
        for sub in &self.subs {
            let mut net = sub.moved.clone();
            for spent in Self::outputs_of(sub.inputs.iter(), ledger)? {
                net.add(&spent.output.value, 1);
            }
            net.lovelace -=
                self.deposits(ledger, &sub.certificates, sub.proposals, &mut registered)?;
            subs.push(net);
        }
        let mut left = Amounts::default();
        for sub in &subs {
            left.lovelace += sub.lovelace;
            for (token, quantity) in &sub.tokens {
                *left.tokens.entry(token.clone()).or_default() += quantity;
            }
        }
        for spent in Self::outputs_of(self.body.inputs.iter(), ledger)? {
            left.add(&spent.output.value, 1);
        }
        for output in &self.body.outputs {
            left.add(&output.value, -1);
        }
        for withdrawal in self.body.withdrawals.values() {
            left.lovelace += i128::from(withdrawal.0);
        }
        if let Some(donation) = &self.body.donation {
            left.lovelace -= i128::from(donation.0);
        }
        for deposit in self.body.direct_deposits.values() {
            left.lovelace -= i128::from(deposit.0);
        }
        let proposals = self.body.proposal_procedures.len();
        left.lovelace -=
            self.deposits(ledger, &self.body.certificates, proposals, &mut registered)?;
        Ok((left, subs))
    }

    /// The deposits less the refunds. As in the ledger (`conwayTotalDepositsTxCerts`,
    /// `shelleyTotalRefundsTxCerts`) a deposit is the one of the protocol parameters, whatever the
    /// certificate says, and a refund the one that was paid. If the certificate has another amount,
    /// the node refuses the transaction. In Dijkstra a refund is the one that the certificate says
    /// (cardano-ledger 12.0.1 `Dijkstra/TxCert.hs` L263-272).
    fn deposits<'a>(
        &self,
        ledger: &Ledger,
        certificates: &'a [Certificate],
        proposals: usize,
        registered: &mut Registered<'a>,
    ) -> Result<i128> {
        let parameter = |name| ledger.parameters.whole(name).map(i128::from);
        let key = parameter("stakeAddressDeposit")?;
        let pool = parameter("stakePoolDeposit")?;
        let drep = parameter("dRepDeposit")?;
        let mut sum = parameter("govActionDeposit")? * proposals as i128;
        for certificate in certificates {
            if let Some(credential) = deregistration(certificate) {
                sum -= match certificate {
                    Certificate::ConwayStakeDeregistration { refund, .. }
                        if self.era == TxEra::Dijkstra =>
                    {
                        i128::from(refund.0)
                    }
                    _ if registered.credentials.remove(credential) => key,
                    _ => ledger.deposits.get(credential).copied().unwrap_or(0).into(),
                };
            }
            match certificate {
                Certificate::StakeRegistration(credential)
                | Certificate::ConwayStakeRegistration { credential, .. }
                | Certificate::RegStakeDeleg { credential, .. }
                | Certificate::RegStakeVoteDeleg { credential, .. }
                | Certificate::VoteRegDeleg { credential, .. } => {
                    registered.credentials.insert(credential);
                    sum += key;
                }
                Certificate::PoolRegistration(pool_params) => {
                    let id = pool_params.operator;
                    if !ledger.pools.contains(&id) && registered.pools.insert(id) {
                        sum += pool;
                    }
                }
                Certificate::RegDRep { .. } => sum += drep,
                Certificate::UnregDRep { refund, .. } => sum -= i128::from(refund.0),
                _ => {}
            }
        }
        Ok(sum)
    }

    /// How many key witnesses cardano-cli's fee is for. cardano-api's
    /// `estimateTransactionKeyWitnessCount` counts the known signers, a key for each `--tx-in` and
    /// one for each proposal. The ledger's `calcMinFeeTx` takes that for keys that come on top, and
    /// adds those that it finds itself.
    fn key_witnesses(&self, ledger: &Ledger) -> Result<u64> {
        let mut needed = self.signers.clone();
        for spent in Self::outputs_of(self.body.inputs.iter(), ledger)? {
            match &spent.output.address {
                Address::Byron(_) => bail!(
                    "the input {} is at a Byron address, for which the automatic balance is not \
                     supported: give the fee with --fee",
                    spent.input
                ),
                address => match address.payment_credential() {
                    Some(Credential::VerificationKey(key)) => {
                        needed.insert(*key);
                    }
                    _ => return Err(needs_script(&format!("the input {}", spent.input))),
                },
            }
        }
        let estimated = self.signers.len() as u64
            + self.inputs_given
            + self.body.proposal_procedures.len() as u64;
        Ok(estimated + needed.len() as u64)
    }

    /// The size of all reference scripts, `txNonDistinctRefScriptsSize`: a script that two inputs
    /// have counts twice, an input that is also a reference input once. Each sub-transaction counts
    /// by itself (cardano-ledger 12.0.1 `Dijkstra/UTxO.hs` L376-392).
    fn reference_script_size(&self, ledger: &Ledger) -> Result<u32> {
        let inputs: BTreeSet<&TransactionInput> = self
            .body
            .inputs
            .iter()
            .chain(&self.body.reference_inputs)
            .collect();
        let mut outputs = Self::outputs_of(inputs.into_iter(), ledger)?;
        for sub in &self.subs {
            let inputs = sub.inputs.union(&sub.reference_inputs);
            outputs.extend(Self::outputs_of(inputs, ledger)?);
        }
        let scripts = outputs.iter().filter_map(|o| o.output.script_ref.as_ref());
        u32::try_from(scripts.map(script_ref_size).sum::<u64>())
            .context("the reference scripts are too large")
    }

    /// The fee, and the change if something is left. `body` writes the transaction's body with a
    /// change output and a fee.
    pub fn balance(
        &self,
        ledger: &Ledger,
        change_address: &str,
        outputs: &[ParsedTxOutput],
        auxiliary_data: Option<&[u8]>,
        body: impl Fn(Option<&ParsedTxOutput>, u64) -> Result<Vec<u8>>,
    ) -> Result<(u64, Option<ParsedTxOutput>)> {
        let reference_script_size = self.reference_script_size(ledger)?;
        let (mut left, subs) = self.left(ledger)?;
        left.check_not_negative()?;
        // The fee is that of the transaction with a change output that still has the fee in it,
        // also if nothing will be left for a change output.
        let draft = body(left.output(change_address)?.as_ref(), u32::MAX.into())?;
        let fee = Measured::new(&draft, None, auxiliary_data)?.min_fee(
            &ledger.parameters.fee_rules()?,
            self.key_witnesses(ledger)?,
            0,
            reference_script_size,
        )?;
        left.lovelace -= i128::from(fee);
        left.check_not_negative()?;

        let coins_per_utxo_byte = ledger.parameters.coins_per_utxo_byte()?;
        for output in outputs {
            let minimum = min_lovelace(output, coins_per_utxo_byte)?;
            if output.lovelace < minimum {
                bail!(
                    "the output to {} has {} lovelace and needs at least {minimum}",
                    output.address,
                    output.lovelace
                );
            }
        }
        for (size, lovelace) in self.subs.iter().flat_map(|sub| &sub.outputs) {
            let minimum = (160 + size).checked_mul(coins_per_utxo_byte);
            if minimum.is_none_or(|minimum| *lovelace < minimum) {
                bail!("an output of a sub-transaction has only {lovelace} lovelace");
            }
        }
        let change = left.output(change_address)?;
        if let Some(change) = &change {
            let minimum = min_lovelace(change, coins_per_utxo_byte)?;
            if change.lovelace < minimum {
                bail!(
                    "the change is {} lovelace, and a change output needs at least {minimum}. Give \
                     more inputs, or outputs with less or with all of it",
                    change.lovelace
                );
            }
        }
        // cardano-cli 12 says nothing about it. The sub-transaction can be that of someone else.
        for (sub, net) in self.subs.iter().zip(&subs) {
            let missing = net.missing();
            if !missing.is_empty() {
                eprintln!(
                    "Warning: this transaction pays for the sub-transaction {}, which gives more \
                     than it takes: {}",
                    sub.id,
                    missing.join(", ")
                );
            }
        }
        Ok((fee, change))
    }
}

fn needs_script(what: &str) -> anyhow::Error {
    anyhow!(
        "{what} needs a script, for which the automatic balance is not supported yet: give the fee \
         with --fee"
    )
}

/// The keys that must sign, but for those of the inputs. Something that needs a script is refused.
fn signers(body: &TransactionBody) -> Result<BTreeSet<Hash28>> {
    if !body.mint.is_empty() {
        return Err(needs_script("--mint"));
    }
    let mut keys: BTreeSet<Hash28> = BTreeSet::new();
    let mut add = |what: &str, credential: &Credential| match credential {
        Credential::VerificationKey(key) => {
            keys.insert(*key);
            Ok(())
        }
        Credential::Script(_) => Err(needs_script(what)),
    };
    for account in body.withdrawals.keys() {
        let (header, hash) = account.split_first().context("an empty stake address")?;
        let hash = Hash28::from_bytes(hash.try_into().context("a stake address is too short")?);
        let credential = match header & 0x10 {
            0 => Credential::VerificationKey(hash),
            _ => Credential::Script(hash),
        };
        add("a withdrawal", &credential)?;
    }
    for certificate in &body.certificates {
        for credential in certificate_signers(certificate)? {
            add("a certificate", &credential)?;
        }
    }
    for voter in body.voting_procedures.keys() {
        match voter {
            Voter::ConstitutionalCommittee(credential) | Voter::DRep(credential) => {
                add("a vote", credential)?
            }
            Voter::StakePool(id) => add("a vote", &Credential::VerificationKey(key_hash(id)))?,
        }
    }
    for signer in &body.required_signers {
        add("a signer", &Credential::VerificationKey(key_hash(signer)))?;
    }
    for guard in &body.guards {
        add("a guard", guard)?;
    }
    for proposal in &body.proposal_procedures {
        if let GovAction::ParameterChange {
            policy_hash: Some(_),
            ..
        }
        | GovAction::TreasuryWithdrawals {
            policy_hash: Some(_),
            ..
        } = &proposal.gov_action
        {
            return Err(needs_script("a proposal with a guardrails script"));
        }
    }
    Ok(keys)
}

/// The key hash that was filled up to 32 bytes.
fn key_hash(padded: &dugite_primitives::hash::Hash32) -> Hash28 {
    let mut hash = [0; 28];
    hash.copy_from_slice(&padded.as_bytes()[..28]);
    Hash28::from_bytes(hash)
}

/// `getVKeyWitnessConwayTxCert`, with the owners of a pool. A registration without a deposit in it
/// needs no signature.
fn certificate_signers(certificate: &Certificate) -> Result<Vec<Credential>> {
    Ok(match certificate {
        Certificate::StakeRegistration(_) => vec![],
        Certificate::StakeDeregistration(credential)
        | Certificate::ConwayStakeRegistration { credential, .. }
        | Certificate::ConwayStakeDeregistration { credential, .. }
        | Certificate::StakeDelegation { credential, .. }
        | Certificate::RegDRep { credential, .. }
        | Certificate::UnregDRep { credential, .. }
        | Certificate::UpdateDRep { credential, .. }
        | Certificate::VoteDelegation { credential, .. }
        | Certificate::StakeVoteDelegation { credential, .. }
        | Certificate::RegStakeDeleg { credential, .. }
        | Certificate::RegStakeVoteDeleg { credential, .. }
        | Certificate::VoteRegDeleg { credential, .. }
        | Certificate::CommitteeHotAuth {
            cold_credential: credential,
            ..
        }
        | Certificate::CommitteeColdResign {
            cold_credential: credential,
            ..
        } => vec![credential.clone()],
        Certificate::PoolRegistration(pool) => std::iter::once(&pool.operator)
            .chain(&pool.pool_owners)
            .map(|key| Credential::VerificationKey(*key))
            .collect(),
        Certificate::PoolRetirement { pool_hash, .. } => {
            vec![Credential::VerificationKey(*pool_hash)]
        }
        Certificate::GenesisKeyDelegation { .. } | Certificate::MoveInstantaneousRewards { .. } => {
            bail!("the Conway era has no such certificate")
        }
    })
}

fn deregistration(certificate: &Certificate) -> Option<&Credential> {
    match certificate {
        Certificate::StakeDeregistration(credential)
        | Certificate::ConwayStakeDeregistration { credential, .. } => Some(credential),
        _ => None,
    }
}

/// The result in a `MsgResult`, `[4, [result]]`. Two elements inside are the eras of a query that
/// was for another era.
fn result(reply: &[u8]) -> Result<&[u8]> {
    match elements(reply)?[..] {
        [[4], wrapped] => match elements(wrapped)?[..] {
            [result] => Ok(result),
            _ => bail!("the node is in another era than the query"),
        },
        _ => bail!("the node's reply is not a result"),
    }
}

fn hash28(cbor: &[u8]) -> Result<Hash28> {
    let hash = Decoder::new(cbor).bytes()?;
    Ok(Hash28::from_bytes(hash.try_into()?))
}

/// The reply to `GetStakePools`, a set of pool ids.
pub(super) fn read_pools(reply: &[u8]) -> Result<HashSet<Hash28>> {
    let read = || -> Result<HashSet<Hash28>> {
        elements(result(reply)?)?.into_iter().map(hash28).collect()
    };
    read().context("the node's stake pools do not decode")
}

/// The reply to `GetStakeDelegDeposits`, a map from credentials to lovelace.
pub(super) fn read_deposits(reply: &[u8]) -> Result<Vec<(Credential, u64)>> {
    let entry = |(credential, deposit): (&[u8], &[u8])| -> Result<(Credential, u64)> {
        let credential = match elements(credential)?[..] {
            [[0], hash] => Credential::VerificationKey(hash28(hash)?),
            [[1], hash] => Credential::Script(hash28(hash)?),
            _ => bail!("not a credential"),
        };
        Ok((credential, Decoder::new(deposit).u64()?))
    };
    let read = || -> Result<Vec<(Credential, u64)>> {
        pairs(result(reply)?)?.into_iter().map(entry).collect()
    };
    read().context("the node's stake registration deposits do not decode")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_missing_is_named_with_its_amount() {
        let mut amounts = Amounts::default();
        assert!(amounts.missing().is_empty());
        amounts.lovelace = -7;
        amounts.tokens.insert((vec![0x61; 28], vec![0x62]), -3);
        amounts.tokens.insert((vec![0x61; 28], vec![0x63]), 4);
        let token = format!("3 {}.62", "61".repeat(28));
        assert_eq!(amounts.missing(), ["7 Lovelace".to_string(), token.clone()]);
        let error = amounts.check_not_negative().unwrap_err().to_string();
        assert!(
            error.contains(&format!("negative: -7 Lovelace, -{token}. ")),
            "{error}"
        );
    }
}
