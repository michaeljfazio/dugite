//! `debug transaction view` in the form of cardano-cli 12.0.0.0.
//!
//! The names are those of cardano-cli's `Compatible/Json/Friendly.hs`; the values below them come
//! from the ledger's `ToJSON` or `Show` instances. `tests/fixtures/tx_view/cardano-cli-12.json` has
//! cardano-cli's output for every part of a transaction.

use super::cert_view::{self, CertEra};
use super::friendly::json_value;
use super::gov_state::{account_json, procedure};
use super::ledger_json::*;
use super::min_fee::{elements, entries};
use super::tx_file::{TxEra, SUB_TRANSACTIONS};
use super::tx_metadata::Json;
use super::utxo_output::{address_text, datum_json, script_json};
use anyhow::{anyhow, bail, ensure, Context, Result};
use dugite_primitives::address::Address;
use dugite_primitives::credentials;
use dugite_primitives::hash::{blake2b_224, blake2b_224_tagged, blake2b_256};
use dugite_primitives::haskell_show::haskell_show_str;
use dugite_primitives::transaction::{
    AccountBalanceInterval, AuxiliaryData, NativeScript, OutputDatum, PlutusData, RedeemerTag,
    Transaction, TransactionInput, TransactionMetadatum, TransactionOutput,
};
use dugite_primitives::value::Lovelace;
use minicbor::Decoder;
use std::collections::BTreeMap;

type Fields = Vec<(&'static str, Json)>;

/// The transaction with the bytes `cbor`. The signatures are left out if it is `unsigned`.
pub(super) fn view(era: TxEra, cbor: &[u8], unsigned: bool) -> Result<Json> {
    let tx = dugite_serialization::decode::decode_transaction(era.index(), cbor)
        .map_err(|e| anyhow!("failed to decode the transaction: {e}"))?;
    let parts = elements(cbor)?;
    let [body, witnesses, .., auxiliary] = parts[..] else {
        bail!("a transaction has three or four parts");
    };
    let mut fields = transaction(era, &tx, [body, witnesses, auxiliary], unsigned)?;
    let coin = |coin: Option<Lovelace>| or_null(coin.map(|coin| number(coin.0)));
    let top = &tx.body;
    let returned = top.collateral_return.as_ref().map(output).transpose()?;
    fields.extend([
        ("fee", string(format!("{} Lovelace", top.fee.0))),
        ("collateral inputs", ids(&sorted(&top.collateral))),
        ("total collateral", coin(top.total_collateral)),
        ("return collateral", or_null(returned)),
    ]);
    if era == TxEra::Dijkstra {
        let raw: BTreeMap<_, _> = entries(body)?.into_iter().collect();
        let subs = match raw.get(&SUB_TRANSACTIONS) {
            Some(cbor) => elements(cbor)?,
            None => Vec::new(),
        };
        ensure!(
            subs.len() == top.sub_transactions.len(),
            "the transaction has other sub-transactions than expected"
        );
        let subs = top.sub_transactions.iter().zip(subs).map(|(sub, cbor)| {
            let [body, witnesses, auxiliary] = elements(cbor)?[..] else {
                bail!("a sub-transaction has three parts");
            };
            // cardano-cli shows the signatures of these always.
            let tx = sub.as_transaction(true);
            let mut fields = transaction(era, &tx, [body, witnesses, auxiliary], false)?;
            fields.push(("id", string(sub.tx_id.to_hex())));
            Ok(json_object(fields))
        });
        fields.extend([
            (
                "starting account balance intervals",
                intervals(&top.starting_account_balance_intervals)?,
            ),
            (
                "sub-transactions",
                list_or_null(subs.collect::<Result<_>>()?),
            ),
        ]);
    }
    Ok(json_object(fields))
}

/// What a transaction and a sub-transaction both have.
fn transaction(
    era: TxEra,
    tx: &Transaction,
    [body, witnesses, auxiliary]: [&[u8]; 3],
    unsigned: bool,
) -> Result<Fields> {
    let body = Body::new(era, tx, body)?;
    let mut fields = body.fields()?;
    let has_auxiliary = tx.auxiliary_data.is_some();
    ensure!(
        has_auxiliary == (auxiliary != [0xf6]),
        "the transaction has other auxiliary data than expected"
    );
    fields.push((
        "auxiliary scripts",
        auxiliary_scripts(tx.auxiliary_data.as_ref())?,
    ));
    fields.extend(scripts_and_data(tx, witnesses)?);
    fields.push(("redeemers", redeemers(tx, &body)?));
    if !unsigned {
        fields.push(("witnesses", signatures(tx)));
    }
    Ok(fields)
}

fn json_object(fields: Fields) -> Json {
    let fields = fields.into_iter();
    Json::Object(fields.map(|(name, value)| (name.into(), value)).collect())
}

/// An empty list as `null`.
fn list_or_null(items: Vec<Json>) -> Json {
    match items.is_empty() {
        true => Json::Null,
        false => Json::Array(items),
    }
}

fn read<'a, T>(cbor: &'a [u8], read: impl FnOnce(&mut Decoder<'a>) -> Result<T>) -> Result<T> {
    let mut d = Decoder::new(cbor);
    let value = read(&mut d)?;
    ensure!(
        d.position() == cbor.len(),
        "there is more CBOR than expected"
    );
    Ok(value)
}

/// The kind of voter (0 committee, 1 DRep, 2 stake pool) and its credential, in the ledger's order.
pub(super) type Voter = (u8, Credential);

pub(super) fn voter(d: &mut Decoder<'_>) -> Result<Voter> {
    // The CDDL's `voter` puts the kind and the credential's type into one number, and the reader
    // of a credential knows only the types 0 and 1.
    fields(d, 2, "voter")?;
    let tag = d.u8()?;
    ensure!(tag <= 4, "unknown voter {tag}");
    let mut key = vec![0x82, tag % 2, 0x58, 28];
    key.extend(hash_bytes::<28>(d)?);
    Ok((tag / 2, read(&key, credential)?))
}

fn voter_text((kind, credential): &Voter) -> String {
    let kind = ["committee", "drep", "stakepool"][usize::from(*kind)];
    format!("{kind}-{}", credential.text())
}

/// The votes of `governance vote view` (`runGovernanceVoteViewCmd`), from their CBOR.
pub(super) fn votes_view(cbor: &[u8]) -> Result<Json> {
    let votes = read(cbor, |d| {
        map(d, |d| Ok((voter_text(&voter(d)?), votes(d)?)))
    })?;
    Ok(Json::Object(votes))
}

type Proposal = BTreeMap<String, Json>;

fn proposal(cbor: &[u8], era: TxEra) -> Result<Proposal> {
    match read(cbor, |d| procedure(d, era.index() as u8))? {
        Json::Object(fields) => Ok(fields),
        _ => bail!("a proposal is an object"),
    }
}

/// `friendlyProposalImpl` of cardano-cli.
fn proposal_json(proposal: &Proposal) -> Json {
    object([
        ("deposit", proposal["deposit"].clone()),
        ("return address", proposal["returnAddr"].clone()),
        ("governance action", proposal["govAction"].clone()),
        ("anchor", proposal["anchor"].clone()),
    ])
}

/// What `governance action view` shows of a proposal in CBOR.
pub(super) fn proposal_view(cbor: &[u8], era: TxEra) -> Result<Json> {
    Ok(proposal_json(&proposal(cbor, era)?))
}

/// The parts of the body that a redeemer can point at, in the ledger's order, and the others.
struct Body<'a> {
    era: TxEra,
    tx: &'a Transaction,
    inputs: Vec<&'a TransactionInput>,
    policies: Vec<String>,
    certificates: Vec<&'a [u8]>,
    withdrawals: BTreeMap<(bool, Credential), u64>,
    votes: BTreeMap<Voter, Json>,
    proposals: Vec<Proposal>,
}

fn sorted(inputs: &[TransactionInput]) -> Vec<&TransactionInput> {
    let mut inputs: Vec<_> = inputs.iter().collect();
    inputs.sort();
    inputs.dedup();
    inputs
}

impl<'a> Body<'a> {
    fn new(era: TxEra, tx: &'a Transaction, cbor: &'a [u8]) -> Result<Self> {
        let raw: BTreeMap<_, _> = entries(cbor)?.into_iter().collect();
        let withdrawals = match raw.get(&5) {
            Some(cbor) => read(cbor, |d| map(d, |d| Ok((account(d)?, d.u64()?))))?,
            None => BTreeMap::new(),
        };
        let votes = match raw.get(&19) {
            Some(cbor) => read(cbor, |d| map(d, |d| Ok((voter(d)?, votes(d)?))))?,
            None => BTreeMap::new(),
        };
        let proposals = raw.get(&20).map_or(Ok(Vec::new()), |cbor| elements(cbor))?;
        let proposals = proposals.into_iter().map(|cbor| proposal(cbor, era));
        let proposals = proposals.collect::<Result<_>>()?;
        Ok(Self {
            era,
            tx,
            inputs: sorted(&tx.body.inputs),
            policies: tx.body.mint.keys().map(|policy| policy.to_hex()).collect(),
            certificates: raw.get(&4).map_or(Ok(Vec::new()), |cbor| elements(cbor))?,
            withdrawals,
            votes,
            proposals,
        })
    }

    fn fields(&self) -> Result<Fields> {
        let body = &self.tx.body;
        let optional = |n: Option<u64>| or_null(n.map(number));
        let certificates = self.certificates.iter().map(|cbor| {
            let (name, value) = cert_view::render(cbor, self.cert_era())?;
            Ok(Json::Object([(name, json_value(&value))].into()))
        });
        let certificates = certificates.collect::<Result<_>>()?;
        let withdrawals = amounts(self.withdrawals.iter().map(|(to, coin)| (to, *coin)))?;
        let mut signers: Vec<_> = body.required_signers.iter().collect();
        signers.sort();
        signers.dedup();
        // The hash of a key has 28 bytes. The rest is filled up.
        let signers = signers
            .iter()
            .map(|signer| string(hex::encode(&signer.as_bytes()[..28])));
        let mint = body
            .mint
            .iter()
            .map(|(policy, assets)| policy_json(policy.to_hex(), assets));
        let mint: BTreeMap<_, _> = mint.collect();
        let outputs = body.outputs.iter().map(output);
        let proposals = self.proposals.iter().map(proposal_json);
        let votes = self.votes.iter();
        let votes = votes.map(|(voter, votes)| (voter_text(voter), votes.clone()));
        let mut fields = vec![
            ("certificates", list_or_null(certificates)),
            (
                "currentTreasuryValue",
                optional(body.treasury_value.map(|coin| coin.0)),
            ),
            ("era", string(self.era.name())),
            ("governance actions", Json::Array(proposals.collect())),
            ("inputs", ids(&self.inputs)),
            ("metadata", metadata(self.tx.auxiliary_data.as_ref())),
            (
                "mint",
                match mint.is_empty() {
                    true => Json::Null,
                    false => Json::Object(mint),
                },
            ),
            ("outputs", Json::Array(outputs.collect::<Result<_>>()?)),
            ("reference inputs", ids(&sorted(&body.reference_inputs))),
            (
                "required signers (payment key hashes needed for scripts)",
                list_or_null(signers.collect()),
            ),
            (
                "treasuryDonation",
                number(body.donation.map_or(0, |coin| coin.0)),
            ),
            (
                "validity range",
                object([
                    (
                        "lower bound",
                        optional(body.validity_interval_start.map(|slot| slot.0)),
                    ),
                    ("upper bound", optional(body.ttl.map(|slot| slot.0))),
                ]),
            ),
            ("voters", Json::Object(votes.collect())),
            ("withdrawals", withdrawals),
        ];
        if self.era == TxEra::Dijkstra {
            fields.extend(self.dijkstra_fields()?);
        }
        Ok(fields)
    }

    fn dijkstra_fields(&self) -> Result<Fields> {
        let body = &self.tx.body;
        let deposits = body.direct_deposits.iter();
        let deposits = deposits.map(|(to, coin)| Ok((account_of(to)?, coin.0)));
        let deposits: BTreeMap<_, _> = deposits.collect::<Result<_>>()?;
        // The ledger's order: scripts before keys.
        let mut required: Vec<_> = body.required_top_level_guards.iter().collect();
        required.sort_by_key(|(guard, _)| match guard {
            credentials::Credential::Script(hash) => (0, hash),
            credentials::Credential::VerificationKey(hash) => (1, hash),
        });
        let required = required.into_iter().map(|(guard, datum)| {
            let datum = datum.as_ref().map(|datum| string(plutus_data(datum)));
            object([
                ("credential", credential_json(guard)),
                ("datum", or_null(datum)),
            ])
        });
        Ok(vec![
            (
                "account balance intervals",
                intervals(&body.account_balance_intervals)?,
            ),
            (
                "direct deposits",
                amounts(deposits.iter().map(|(to, coin)| (to, *coin)))?,
            ),
            (
                "guards",
                list_or_null(body.guards.iter().map(credential_json).collect()),
            ),
            (
                "required top-level guards",
                list_or_null(required.collect()),
            ),
        ])
    }

    fn cert_era(&self) -> CertEra {
        match self.era {
            TxEra::Conway => CertEra::Conway,
            TxEra::Dijkstra => CertEra::Dijkstra,
        }
    }

    /// What the redeemer is for.
    fn purpose(&self, tag: &RedeemerTag, index: u32) -> Result<Json> {
        let at = index as usize;
        let (name, script, item) = match tag {
            RedeemerTag::Spend => (
                "input",
                "spending script witnessed input",
                self.inputs.get(at).map(|input| string(input.to_string())),
            ),
            RedeemerTag::Mint => (
                "minting policy",
                "minting currency with policy id",
                self.policies.get(at).map(string),
            ),
            RedeemerTag::Cert => (
                "certificate",
                "validating certificate with script credentials",
                self.certificates
                    .get(at)
                    .map(|cbor| read(cbor, |d| certificate(d, self.cert_era())))
                    .transpose()?,
            ),
            RedeemerTag::Reward => (
                "withdrawal",
                "withdrawing reward from script address",
                self.withdrawals.keys().nth(at).map(account_json),
            ),
            RedeemerTag::Vote => (
                "voter",
                "voting using script protected voter credentials",
                self.votes.keys().nth(at).map(|(kind, credential)| {
                    let (tag, contents) = match kind {
                        0 => ("CommitteeVoter", credential.json()),
                        1 => ("DRepVoter", credential.json()),
                        _ => ("StakePoolVoter", credential.hash_json()),
                    };
                    object([("tag", string(tag)), ("contents", contents)])
                }),
            ),
            RedeemerTag::Propose => (
                "proposal",
                "submitting a proposal following proposal policy",
                self.proposals.get(at).cloned().map(Json::Object),
            ),
            // Only a script has a redeemer.
            RedeemerTag::Guarding => (
                "guard",
                "guarding script",
                match self.tx.body.guards.get(at) {
                    Some(credentials::Credential::Script(hash)) => Some(string(hash.to_hex())),
                    _ => None,
                },
            ),
        };
        Ok(match item {
            Some(item) => object([(script, item)]),
            None => {
                let missing = format!("Could not find the {name} at index {index}");
                object([("error", string(missing))])
            }
        })
    }
}

fn ids(inputs: &[&TransactionInput]) -> Json {
    let inputs = inputs.iter().map(|input| string(input.to_string()));
    Json::Array(inputs.collect())
}

fn credential_json(credential: &credentials::Credential) -> Json {
    match credential {
        credentials::Credential::VerificationKey(hash) => {
            object([("keyHash", string(hash.to_hex()))])
        }
        credentials::Credential::Script(hash) => object([("scriptHash", string(hash.to_hex()))]),
    }
}

/// The network, mainnet or not, and the credential of a stake address.
type Account = (bool, Credential);

fn account_of(address: &[u8]) -> Result<Account> {
    let mut cbor = Vec::new();
    minicbor::Encoder::new(&mut cbor).bytes(address)?;
    read(&cbor, account)
}

/// A stake address and what is said about it.
fn about_account<const N: usize>(
    (mainnet, credential): &Account,
    more: [(&'static str, Json); N],
) -> Result<Json> {
    let (is_script, hash) = credential.parts()?;
    let header = 0xe0 | u8::from(is_script) << 4 | u8::from(*mainnet);
    let address = cert_view::reward_account_bech32(&[&[header][..], &hash].concat())?;
    let kind = match is_script {
        true => "stake credential script hash",
        false => "stake credential key hash",
    };
    let mut fields = vec![
        ("address", string(address)),
        ("network", string(network(*mainnet))),
        (kind, string(hex::encode(hash))),
    ];
    fields.extend(more);
    Ok(json_object(fields))
}

fn lovelace(coin: u64) -> Json {
    string(format!("{coin} Lovelace"))
}

/// Withdrawals or direct deposits
fn amounts<'a>(amounts: impl Iterator<Item = (&'a Account, u64)>) -> Result<Json> {
    let amounts =
        amounts.map(|(account, coin)| about_account(account, [("amount", lovelace(coin))]));
    Ok(list_or_null(amounts.collect::<Result<_>>()?))
}

fn intervals(intervals: &[(Vec<u8>, AccountBalanceInterval)]) -> Result<Json> {
    let intervals = intervals
        .iter()
        .map(|(account, interval)| Ok((account_of(account)?, interval)));
    let intervals: BTreeMap<_, _> = intervals.collect::<Result<_>>()?;
    let intervals = intervals.iter().map(|(account, interval)| {
        let kind = |kind| ("kind", string(kind));
        let interval = match (interval.exact, interval.lower, interval.upper) {
            (Some(coin), ..) => object([kind("exact"), ("coin", lovelace(coin.0))]),
            (None, Some(lower), None) => object([kind("lowerBound"), ("lower", lovelace(lower.0))]),
            (None, None, Some(upper)) => object([kind("upperBound"), ("upper", lovelace(upper.0))]),
            (None, Some(lower), Some(upper)) => object([
                kind("bothBounds"),
                ("lower", lovelace(lower.0)),
                ("upper", lovelace(upper.0)),
            ]),
            (None, None, None) => bail!("an account balance interval has no bound"),
        };
        about_account(account, [("interval", interval)])
    });
    Ok(list_or_null(intervals.collect::<Result<_>>()?))
}

fn network(mainnet: bool) -> &'static str {
    match mainnet {
        true => "Mainnet",
        false => "Testnet",
    }
}

/// `{governance action id: [vote, anchor]}`
fn votes(d: &mut Decoder<'_>) -> Result<Json> {
    let votes = map(d, |d| {
        fields(d, 2, "governance action id")?;
        let id = format!("{}#{}", hash::<32>(d)?, d.u16()?);
        fields(d, 2, "vote")?;
        let decision = match d.u8()? {
            0 => "VoteNo",
            1 => "VoteYes",
            2 => "Abstain",
            other => bail!("unknown vote {other}"),
        };
        let anchor = or_null(nullable(d, anchor)?);
        Ok((
            id,
            object([("anchor", anchor), ("decision", string(decision))]),
        ))
    })?;
    Ok(Json::Object(votes))
}

/// `ToJSON` of the ledger's `ConwayTxCert`.
fn certificate(d: &mut Decoder<'_>, era: CertEra) -> Result<Json> {
    let start = d.position();
    let length = d.array()?;
    let tag = d.u8()?;
    let size = match tag {
        0 | 1 => 2,
        2 | 4 | 7..=9 | 14 | 15 | 17 | 18 => 3,
        10..=12 | 16 => 4,
        13 => 5,
        3 => {
            d.set_position(start);
            d.skip()?;
            let cbor = &d.input()[start..d.position()];
            let pool = cert_view::decode_pool_registration(cbor, era)?;
            return pool_registration(&pool.context("not a pool registration")?);
        }
        other => bail!("unknown certificate {other}"),
    };
    ensure!(length == Some(size), "certificate {tag}: wrong length");
    let coin = |d: &mut Decoder<'_>| Ok::<_, anyhow::Error>(number(d.u64()?));
    let stake = |d: &mut Decoder<'_>| {
        Ok::<_, anyhow::Error>(object([
            ("kind", string("DelegStake")),
            ("poolId", string(hash::<28>(d)?)),
        ]))
    };
    let vote = |d: &mut Decoder<'_>| {
        Ok::<_, anyhow::Error>(object([
            ("kind", string("DelegVote")),
            ("dRep", string(drep(d)?)),
        ]))
    };
    let both = |d: &mut Decoder<'_>| {
        Ok::<_, anyhow::Error>(object([
            ("kind", string("DelegStakeVote")),
            ("poolId", string(hash::<28>(d)?)),
            ("dRep", string(drep(d)?)),
        ]))
    };
    if tag == 4 {
        return Ok(object([
            ("kind", string("RetirePool")),
            ("poolId", string(hash::<28>(d)?)),
            ("epochNo", coin(d)?),
        ]));
    }
    let who = credential(d)?.json();
    Ok(match tag {
        0 | 7 => object([
            ("kind", string("RegCert")),
            ("credential", who),
            ("deposit", if tag == 7 { coin(d)? } else { Json::Null }),
        ]),
        1 | 8 => object([
            ("kind", string("UnRegCert")),
            ("credential", who),
            ("refund", if tag == 8 { coin(d)? } else { Json::Null }),
        ]),
        2 | 9 | 10 => object([
            ("kind", string("DelegCert")),
            ("credential", who),
            (
                "delegatee",
                match tag {
                    2 => stake(d)?,
                    9 => vote(d)?,
                    _ => both(d)?,
                },
            ),
        ]),
        11..=13 => object([
            ("kind", string("RegDelegCert")),
            ("credential", who),
            (
                "delegatee",
                match tag {
                    11 => stake(d)?,
                    12 => vote(d)?,
                    _ => both(d)?,
                },
            ),
            ("deposit", coin(d)?),
        ]),
        14 => object([
            ("kind", string("AuthCommitteeHotKey")),
            ("coldCredential", who),
            ("hotCredential", credential(d)?.json()),
        ]),
        15 => object([
            ("kind", string("ResignCommitteeColdKey")),
            ("coldCredential", who),
            ("anchor", or_null(nullable(d, anchor)?)),
        ]),
        16 => object([
            ("kind", string("RegDRep")),
            ("dRep", who),
            ("deposit", coin(d)?),
            ("anchor", or_null(nullable(d, anchor)?)),
        ]),
        17 => object([
            ("kind", string("UnRegDRep")),
            ("dRep", who),
            ("refund", coin(d)?),
        ]),
        _ => object([
            ("kind", string("UpdateDRep")),
            ("dRep", who),
            ("anchor", or_null(nullable(d, anchor)?)),
        ]),
    })
}

fn pool_registration(pool: &cert_view::PoolParams) -> Result<Json> {
    let mut account_bytes = Vec::new();
    minicbor::Encoder::new(&mut account_bytes).bytes(&pool.reward_account)?;
    let mut owners: Vec<_> = pool.owners.iter().map(hex::encode).collect();
    owners.sort();
    owners.dedup();
    let metadata = pool.metadata.as_ref().map(|(url, hash)| {
        object([
            ("url", string(url.as_str())),
            ("hash", string(hex::encode(hash))),
        ])
    });
    // Conway has none.
    let bls = pool.bls.as_ref().map(|(key, proof)| {
        object([
            ("blsPubKey", string(hex::encode(key))),
            ("blsPossessionProof", string(hex::encode(proof))),
        ])
    });
    let parameters = object([
        (
            "accountAddress",
            account_json(&read(&account_bytes, account)?),
        ),
        ("blsKey", or_null(bls)),
        ("cost", number(pool.cost)),
        ("margin", read(&pool.margin_raw, unit_interval)?),
        ("metadata", or_null(metadata)),
        (
            "owners",
            Json::Array(owners.into_iter().map(string).collect()),
        ),
        ("pledge", number(pool.pledge)),
        ("poolId", string(hex::encode(&pool.operator))),
        (
            "relays",
            Json::Array(pool.relays.iter().map(json_value).collect()),
        ),
        ("vrf", string(hex::encode(&pool.vrf))),
    ]);
    Ok(object([
        ("kind", string("RegPool")),
        ("poolParams", parameters),
    ]))
}

fn output(output: &TransactionOutput) -> Result<Json> {
    let value = &output.value;
    let mut amount: BTreeMap<_, _> = value
        .multi_asset
        .iter()
        .map(|(policy, assets)| policy_json(policy.to_hex(), assets))
        .collect();
    if value.coin.0 != 0 {
        amount.insert("lovelace".into(), number(value.coin.0));
    }
    let address = string(address_text(&output.address)?);
    let (net, payment, stake) = match &output.address {
        Address::Byron(_) => {
            return Ok(object([
                ("address era", string("Byron")),
                ("address", address),
                ("amount", Json::Object(amount)),
            ]))
        }
        Address::Base(base) => {
            let stake = match &base.stake {
                credentials::Credential::VerificationKey(hash) => {
                    ("stake credential key hash", hash)
                }
                credentials::Credential::Script(hash) => ("stake credential script hash", hash),
            };
            let stake = object([(stake.0, string(stake.1.to_hex()))]);
            (base.network, &base.payment, stake)
        }
        Address::Enterprise(enterprise) => (enterprise.network, &enterprise.payment, Json::Null),
        Address::Pointer(address) => {
            let pointer = &address.pointer;
            let text = format!(
                "StakeAddressPointer {{unStakeAddressPointer = Ptr (SlotNo32 {}) \
                 (TxIx {{unTxIx = {}}}) (CertIx {{unCertIx = {}}})}}",
                pointer.slot, pointer.tx_index, pointer.cert_index
            );
            (address.network, &address.payment, string(text))
        }
        Address::Reward(_) => bail!("an output has a stake address"),
    };
    let (kind, payment) = match payment {
        credentials::Credential::VerificationKey(hash) => ("payment credential key hash", hash),
        credentials::Credential::Script(hash) => ("payment credential script hash", hash),
    };
    let datum = match &output.datum {
        OutputDatum::None => Json::Null,
        OutputDatum::DatumHash(hash) => string(hash.to_hex()),
        OutputDatum::InlineDatum { data, .. } => datum_json(data),
    };
    let script = output.script_ref.as_ref().map(|script| {
        // `ReferenceScript` has the script in a field of its own.
        object([("referenceScript", script_json(script))])
    });
    let mainnet = matches!(net, dugite_primitives::network::NetworkId::Mainnet);
    Ok(object([
        ("address", address),
        ("address era", string("Shelley")),
        ("amount", Json::Object(amount)),
        ("datum", datum),
        ("network", string(network(mainnet))),
        (kind, string(payment.to_hex())),
        ("reference script", or_null(script)),
        ("stake reference", stake),
    ]))
}

/// The tokens of one policy.
fn policy_json<Q: std::fmt::Display>(
    policy: String,
    assets: &BTreeMap<dugite_primitives::value::AssetName, Q>,
) -> (String, Json) {
    let assets = assets.iter().map(|(name, quantity)| {
        let name = &name.0[..];
        let text = match std::str::from_utf8(name) {
            Ok("") => "default asset".to_string(),
            Ok(text) if text.bytes().all(|b| b.is_ascii_alphanumeric()) => {
                format!("asset {} ({text})", hex::encode(name))
            }
            _ => format!("asset {}", hex::encode(name)),
        };
        (text, number(quantity))
    });
    (format!("policy {policy}"), Json::Object(assets.collect()))
}

fn metadata(auxiliary: Option<&AuxiliaryData>) -> Json {
    match auxiliary.map(|auxiliary| &auxiliary.metadata) {
        Some(metadata) if !metadata.is_empty() => {
            let metadata = metadata
                .iter()
                .map(|(label, value)| (label.to_string(), metadatum(value)));
            Json::Object(metadata.collect())
        }
        _ => Json::Null,
    }
}

fn metadatum(value: &TransactionMetadatum) -> Json {
    match value {
        TransactionMetadatum::Int(n) => number(n),
        TransactionMetadatum::Bytes(bytes) => string(byte_list(bytes)),
        TransactionMetadatum::Text(text) => string(text.as_str()),
        TransactionMetadatum::List(items) => Json::Array(items.iter().map(metadatum).collect()),
        TransactionMetadatum::Map(entries) => {
            let entries = entries.iter();
            let entries = entries.map(|(k, v)| Json::Array(vec![metadatum(k), metadatum(v)]));
            Json::Array(entries.collect())
        }
    }
}

/// `show` of a `ByteArray`: `[0x01, 0xff]`
fn byte_list(bytes: &[u8]) -> String {
    let bytes: Vec<_> = bytes.iter().map(|b| format!("0x{b:02x}")).collect();
    format!("[{}]", bytes.join(", "))
}

/// The native and the Plutus scripts of the auxiliary data
fn auxiliary_scripts(auxiliary: Option<&AuxiliaryData>) -> Result<Json> {
    let Some(auxiliary) = auxiliary else {
        return Ok(Json::Null);
    };
    let plutus = [
        &auxiliary.plutus_v1_scripts,
        &auxiliary.plutus_v2_scripts,
        &auxiliary.plutus_v3_scripts,
        &auxiliary.plutus_v4_scripts,
    ];
    let plutus = plutus.into_iter().zip(1..).flat_map(|(scripts, version)| {
        let scripts = scripts.iter();
        scripts.map(move |script| plutus_script(version, script))
    });
    let native = auxiliary.native_scripts.iter().map(native_script);
    Ok(list_or_null(
        native.map(Ok).chain(plutus).collect::<Result<_>>()?,
    ))
}

fn plutus_script(version: u8, script: &[u8]) -> Result<Json> {
    let mut bytes = Vec::new();
    minicbor::Encoder::new(&mut bytes).bytes(script)?;
    Ok(object([
        ("type", string("plutus")),
        ("plutus version", string(format!("PlutusV{version}"))),
        ("script", string(hex::encode(bytes))),
    ]))
}

fn native_script(script: &NativeScript) -> Json {
    object([
        ("type", string("native")),
        ("script", simple_script(script)),
    ])
}

/// A native script in the format of the script files.
fn simple_script(script: &NativeScript) -> Json {
    let kind = |kind| ("type", string(kind));
    let list = |scripts: &[NativeScript]| {
        (
            "scripts",
            Json::Array(scripts.iter().map(simple_script).collect()),
        )
    };
    match script {
        // The first 28 bytes: the hash of a key is filled up to 32.
        NativeScript::ScriptPubkey(key) => object([
            kind("sig"),
            ("keyHash", string(hex::encode(&key.as_bytes()[..28]))),
        ]),
        NativeScript::ScriptAll(scripts) => object([kind("all"), list(scripts)]),
        NativeScript::ScriptAny(scripts) => object([kind("any"), list(scripts)]),
        NativeScript::ScriptNOfK(n, scripts) => {
            object([kind("atLeast"), ("required", number(n)), list(scripts)])
        }
        NativeScript::InvalidBefore(slot) => object([kind("after"), ("slot", number(slot.0))]),
        NativeScript::InvalidHereafter(slot) => object([kind("before"), ("slot", number(slot.0))]),
        NativeScript::RequireGuard(guard) => {
            object([kind("guard"), ("credential", credential_json(guard))])
        }
    }
}

/// `scripts` and `datums`, in the order of their hashes.
fn scripts_and_data(tx: &Transaction, cbor: &[u8]) -> Result<Fields> {
    let raw: BTreeMap<_, _> = entries(cbor)?.into_iter().collect();
    let raw = |key: u64| raw.get(&key).map_or(Ok(Vec::new()), |cbor| elements(cbor));
    let witnesses = &tx.witness_set;
    let mut scripts = BTreeMap::new();
    let native = raw(1)?;
    ensure!(
        native.len() == witnesses.native_scripts.len(),
        "the witness set has other native scripts than expected"
    );
    for (script, raw) in witnesses.native_scripts.iter().zip(native) {
        scripts.insert(blake2b_224_tagged(0, raw).to_hex(), native_script(script));
    }
    let plutus = [
        &witnesses.plutus_v1_scripts,
        &witnesses.plutus_v2_scripts,
        &witnesses.plutus_v3_scripts,
        &witnesses.plutus_v4_scripts,
    ];
    for (of_version, version) in plutus.into_iter().zip(1..) {
        for script in of_version {
            let hash = blake2b_224_tagged(version, script).to_hex();
            scripts.insert(hash, plutus_script(version, script)?);
        }
    }
    let raw_data = raw(4)?;
    ensure!(
        raw_data.len() == witnesses.plutus_data.len(),
        "the witness set has other datums than expected"
    );
    let data = witnesses.plutus_data.iter().zip(raw_data);
    let data: BTreeMap<_, _> = data
        .map(|(data, raw)| (blake2b_256(raw).to_hex(), string(plutus_data(data))))
        .collect();
    let list = |values: BTreeMap<String, Json>, name, value_name| {
        let values = values.into_iter();
        let values =
            values.map(|(hash, value)| object([(name, string(hash)), (value_name, value)]));
        Json::Array(values.collect())
    };
    Ok(vec![
        ("scripts", list(scripts, "script hash", "script data")),
        ("datums", list(data, "datum hash", "datum")),
    ])
}

/// `show` of `Data`
fn plutus_data(data: &PlutusData) -> String {
    let list = |items: &[PlutusData]| {
        let items: Vec<_> = items.iter().map(plutus_data).collect();
        format!("[{}]", items.join(","))
    };
    match data {
        PlutusData::Constr(constructor, fields) => format!("Constr {constructor} {}", list(fields)),
        PlutusData::Map(entries) => {
            let entries = entries.iter();
            let entries = entries.map(|(k, v)| format!("({},{})", plutus_data(k), plutus_data(v)));
            format!("Map [{}]", entries.collect::<Vec<_>>().join(","))
        }
        PlutusData::List(items) => format!("List {}", list(items)),
        PlutusData::Integer(n) if n.sign() == num_bigint::Sign::Minus => format!("I ({n})"),
        PlutusData::Integer(n) => format!("I {n}"),
        PlutusData::Bytes(bytes) => {
            format!(
                "B {}",
                haskell_show_str(bytes.iter().map(|&b| char::from(b)))
            )
        }
    }
}

fn redeemers(tx: &Transaction, body: &Body<'_>) -> Result<Json> {
    let mut redeemers: Vec<_> = tx.witness_set.redeemers.iter().collect();
    redeemers.sort_by_key(|redeemer| {
        let tag = match redeemer.tag {
            RedeemerTag::Spend => 0,
            RedeemerTag::Mint => 1,
            RedeemerTag::Cert => 2,
            RedeemerTag::Reward => 3,
            RedeemerTag::Vote => 4,
            RedeemerTag::Propose => 5,
            RedeemerTag::Guarding => 6,
        };
        (tag, redeemer.index)
    });
    let redeemers = redeemers.into_iter().map(|redeemer| {
        let units = object([
            ("memory", number(redeemer.ex_units.mem)),
            ("steps", number(redeemer.ex_units.steps)),
        ]);
        Ok(object([
            ("purpose", body.purpose(&redeemer.tag, redeemer.index)?),
            (
                "redeemer",
                object([
                    ("data", string(plutus_data(&redeemer.data))),
                    ("execution units", units),
                ]),
            ),
        ]))
    });
    Ok(Json::Array(redeemers.collect::<Result<_>>()?))
}

/// The signatures of Byron addresses, then the others, each in the ledger's order: that of the
/// address roots and of the key hashes.
fn signatures(tx: &Transaction) -> Json {
    let key = |key: &[u8]| format!("VKey (VerKeyEd25519DSIGN \"{}\")", hex::encode(key));
    let signature = |signature: &[u8]| {
        let signature = hex::encode(signature);
        format!("SignedDSIGN (SigEd25519DSIGN \"{signature}\")")
    };
    let mut byron: Vec<_> = tx.witness_set.bootstrap_witnesses.iter().collect();
    byron.sort_by_key(|witness| witness.key_hash());
    let byron = byron.into_iter().map(|witness| {
        let text = format!(
            "BootstrapWitness {{bwKey = {}, bwSignature = {}, bwChainCode = ChainCode {}, \
             bwAttributes = {}}}",
            key(&witness.vkey),
            signature(&witness.signature),
            byte_list(&witness.chain_code),
            byte_list(&witness.attributes)
        );
        object([("bootstrap witness", string(text))])
    });
    let mut others: Vec<_> = tx.witness_set.vkey_witnesses.iter().collect();
    others.sort_by_key(|witness| blake2b_224(&witness.vkey));
    let others = others.into_iter().map(|witness| {
        object([
            ("key", string(key(&witness.vkey))),
            ("signature", string(signature(&witness.signature))),
        ])
    });
    Json::Array(byron.chain(others).collect())
}
