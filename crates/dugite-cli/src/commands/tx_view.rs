//! `debug transaction view` of a Conway transaction in the form of cardano-cli 11.7.0.0.
//!
//! The names are those of cardano-cli's `Compatible/Json/Friendly.hs`; the values below them come
//! from the ledger's `ToJSON` or `Show` instances. `tests/fixtures/tx_view/cardano-cli-11.7.json`
//! has cardano-cli's output for every part of a transaction.

use super::cert_view::{self, CertEra};
use super::friendly::json_value;
use super::gov_state::{account_json, procedure};
use super::ledger_json::*;
use super::min_fee::{elements, entries};
use super::tx_metadata::Json;
use super::utxo_output::{address_text, datum_json, script_json};
use anyhow::{anyhow, bail, ensure, Context, Result};
use base64::Engine;
use dugite_primitives::address::Address;
use dugite_primitives::credentials;
use dugite_primitives::hash::{blake2b_224, blake2b_224_tagged, blake2b_256};
use dugite_primitives::haskell_show::haskell_show_str;
use dugite_primitives::transaction::{
    AuxiliaryData, NativeScript, OutputDatum, PlutusData, RedeemerTag, Transaction,
    TransactionInput, TransactionMetadatum, TransactionOutput,
};
use minicbor::Decoder;
use std::collections::BTreeMap;

type Fields = Vec<(&'static str, Json)>;

/// The transaction with the bytes `cbor`. The signatures are left out if it is `unsigned`.
pub(super) fn conway(cbor: &[u8], unsigned: bool) -> Result<Json> {
    const CONWAY: u16 = 6;
    let tx = dugite_serialization::decode::decode_transaction(CONWAY, cbor)
        .map_err(|e| anyhow!("failed to decode the transaction: {e}"))?;
    let parts = elements(cbor)?;
    let [body, witnesses, .., auxiliary] = parts[..] else {
        bail!("a transaction has four parts");
    };
    let body = Body::new(&tx, body)?;
    let mut fields = body.fields()?;
    fields.push((
        "auxiliary scripts",
        auxiliary_scripts(tx.auxiliary_data.as_ref(), auxiliary)?,
    ));
    fields.extend(scripts_and_data(&tx, witnesses)?);
    fields.push(("redeemers", redeemers(&tx, &body)?));
    if !unsigned {
        fields.push(("witnesses", signatures(&tx)));
    }
    Ok(json_object(fields))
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
type Voter = (u8, Credential);

fn voter(d: &mut Decoder<'_>) -> Result<Voter> {
    // The CDDL's `voter` puts the kind and the credential's type into one number, and the reader
    // of a credential knows only the types 0 and 1.
    fields(d, 2, "voter")?;
    let tag = d.u8()?;
    ensure!(tag <= 4, "unknown voter {tag}");
    let mut key = vec![0x82, tag % 2, 0x58, 28];
    key.extend(hash_bytes::<28>(d)?);
    Ok((tag / 2, read(&key, credential)?))
}

/// The parts of the body that a redeemer can point at, in the ledger's order, and the others.
struct Body<'a> {
    tx: &'a Transaction,
    inputs: Vec<&'a TransactionInput>,
    policies: Vec<String>,
    certificates: Vec<&'a [u8]>,
    withdrawals: BTreeMap<(bool, Credential), u64>,
    votes: BTreeMap<Voter, Json>,
    proposals: Vec<BTreeMap<String, Json>>,
}

fn sorted(inputs: &[TransactionInput]) -> Vec<&TransactionInput> {
    let mut inputs: Vec<_> = inputs.iter().collect();
    inputs.sort();
    inputs.dedup();
    inputs
}

impl<'a> Body<'a> {
    fn new(tx: &'a Transaction, cbor: &'a [u8]) -> Result<Self> {
        let raw: BTreeMap<_, _> = entries(cbor)?.into_iter().collect();
        let withdrawals = match raw.get(&5) {
            Some(cbor) => read(cbor, |d| map(d, |d| Ok((account(d)?, d.u64()?))))?,
            None => BTreeMap::new(),
        };
        let votes = match raw.get(&19) {
            Some(cbor) => read(cbor, |d| map(d, |d| Ok((voter(d)?, votes(d)?))))?,
            None => BTreeMap::new(),
        };
        let mut proposals = Vec::new();
        for proposal in raw.get(&20).map_or(Ok(Vec::new()), |cbor| elements(cbor))? {
            match read(proposal, |d| procedure(d, 6))? {
                Json::Object(fields) => proposals.push(fields),
                _ => bail!("a proposal is an object"),
            }
        }
        Ok(Self {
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
        let ids = |inputs: Vec<&TransactionInput>| {
            Json::Array(
                inputs
                    .iter()
                    .map(|input| string(input.to_string()))
                    .collect(),
            )
        };
        let optional = |n: Option<u64>| or_null(n.map(number));
        let certificates = self.certificates.iter().map(|cbor| {
            let (name, value) = cert_view::render(cbor, CertEra::Conway)?;
            Ok(Json::Object([(name, json_value(&value))].into()))
        });
        let certificates = certificates.collect::<Result<_>>()?;
        let withdrawals = self.withdrawals.iter().map(|(account, lovelace)| {
            let (mainnet, credential) = account;
            let (is_script, hash) = credential.parts()?;
            let header = 0xe0 | u8::from(is_script) << 4 | u8::from(*mainnet);
            let address = cert_view::reward_account_bech32(&[&[header][..], &hash].concat())?;
            let kind = match is_script {
                true => "stake credential script hash",
                false => "stake credential key hash",
            };
            Ok(object([
                ("address", string(address)),
                ("amount", string(format!("{lovelace} Lovelace"))),
                ("network", string(network(*mainnet))),
                (kind, string(hex::encode(hash))),
            ]))
        });
        let withdrawals = withdrawals.collect::<Result<_>>()?;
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
        let proposals = self.proposals.iter().map(|proposal| {
            object([
                ("deposit", proposal["deposit"].clone()),
                ("return address", proposal["returnAddr"].clone()),
                ("governance action", proposal["govAction"].clone()),
                ("anchor", proposal["anchor"].clone()),
            ])
        });
        let votes = self.votes.iter().map(|((kind, credential), votes)| {
            let kind = ["committee", "drep", "stakepool"][usize::from(*kind)];
            (format!("{kind}-{}", credential.text()), votes.clone())
        });
        Ok(vec![
            ("certificates", list_or_null(certificates)),
            ("collateral inputs", ids(sorted(&body.collateral))),
            (
                "currentTreasuryValue",
                optional(body.treasury_value.map(|coin| coin.0)),
            ),
            ("era", string("Conway")),
            ("fee", string(format!("{} Lovelace", body.fee.0))),
            ("governance actions", Json::Array(proposals.collect())),
            ("inputs", ids(self.inputs.clone())),
            ("metadata", metadata(self.tx.auxiliary_data.as_ref())),
            (
                "mint",
                match mint.is_empty() {
                    true => Json::Null,
                    false => Json::Object(mint),
                },
            ),
            ("outputs", Json::Array(outputs.collect::<Result<_>>()?)),
            ("reference inputs", ids(sorted(&body.reference_inputs))),
            (
                "required signers (payment key hashes needed for scripts)",
                list_or_null(signers.collect()),
            ),
            (
                "return collateral",
                or_null(body.collateral_return.as_ref().map(output).transpose()?),
            ),
            (
                "total collateral",
                optional(body.total_collateral.map(|coin| coin.0)),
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
            ("withdrawals", list_or_null(withdrawals)),
        ])
    }

    /// What the redeemer is for.
    fn purpose(&self, tag: &RedeemerTag, index: u32) -> Result<Json> {
        let at = index as usize;
        let (name, script, item) = match tag {
            RedeemerTag::Spend => (
                "Spending",
                "spending script witnessed input",
                self.inputs.get(at).map(|input| string(input.to_string())),
            ),
            RedeemerTag::Mint => (
                "Minting",
                "minting currency with policy id",
                self.policies.get(at).map(string),
            ),
            RedeemerTag::Cert => (
                "Certifying",
                "validating certificate with script credentials",
                self.certificates
                    .get(at)
                    .map(|cbor| read(cbor, certificate))
                    .transpose()?,
            ),
            RedeemerTag::Reward => (
                "Withdrawing",
                "withdrawing reward from script address",
                self.withdrawals.keys().nth(at).map(account_json),
            ),
            RedeemerTag::Vote => (
                "Voting",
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
                "Proposing",
                "submitting a proposal following proposal policy",
                self.proposals.get(at).cloned().map(Json::Object),
            ),
            RedeemerTag::Guarding => bail!("a Conway transaction has no guards"),
        };
        Ok(match item {
            Some(item) => object([(script, item)]),
            None => {
                let missing = format!(
                    "Could not find corresponding input to Conway{name} (AsIx {{unAsIx = {index}}})"
                );
                object([("error", string(missing))])
            }
        })
    }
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
fn certificate(d: &mut Decoder<'_>) -> Result<Json> {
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
            let pool = cert_view::decode_pool_registration(cbor, CertEra::Conway)?;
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
    let parameters = object([
        (
            "accountAddress",
            account_json(&read(&account_bytes, account)?),
        ),
        // Conway has none.
        ("blsKey", Json::Null),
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

/// The native and the Plutus scripts of the auxiliary data: `show` of the ledger's types.
fn auxiliary_scripts(auxiliary: Option<&AuxiliaryData>, cbor: &[u8]) -> Result<Json> {
    let Some(auxiliary) = auxiliary else {
        return Ok(Json::Null);
    };
    let plutus = [
        &auxiliary.plutus_v1_scripts,
        &auxiliary.plutus_v2_scripts,
        &auxiliary.plutus_v3_scripts,
    ];
    if auxiliary.native_scripts.is_empty() && plutus.iter().all(|scripts| scripts.is_empty()) {
        return Ok(Json::Null);
    }
    // `[metadata, scripts]` of Allegra, or the tagged map of Alonzo
    let mut d = Decoder::new(cbor);
    let raw = if d.datatype()? == minicbor::data::Type::Tag {
        d.tag()?;
        let map = entries(&cbor[d.position()..])?;
        let scripts = map.into_iter().find(|(key, _)| *key == 1);
        scripts.map(|(_, scripts)| scripts)
    } else {
        elements(cbor)?.get(1).copied()
    };
    let raw = raw.map_or(Ok(Vec::new()), elements)?;
    ensure!(
        raw.len() == auxiliary.native_scripts.len(),
        "the auxiliary data has other scripts than expected"
    );
    let native: Vec<_> = (auxiliary.native_scripts.iter().zip(raw))
        .map(|(script, raw)| timelock(script, &blake2b_256(raw).to_hex()))
        .collect();
    let plutus = plutus.iter().zip(1..).filter_map(|(scripts, version)| {
        let base64 = |script: &Vec<u8>| {
            let text = base64::engine::general_purpose::STANDARD.encode(script);
            format!("\"{text}\"")
        };
        let (first, rest) = scripts.split_first()?;
        let rest: Vec<_> = rest.iter().map(base64).collect();
        Some(format!(
            "(PlutusV{version},{} :| [{}])",
            base64(first),
            rest.join(",")
        ))
    });
    Ok(string(format!(
        "(StrictSeq {{fromStrict = fromList [{}]}},fromList [{}])",
        native.join(","),
        plutus.collect::<Vec<_>>().join(",")
    )))
}

/// The first 28 bytes: the hash of a key is filled up to 32.
fn key_hash(hash: &dugite_primitives::hash::Hash32) -> String {
    format!(
        "KeyHash {{unKeyHash = \"{}\"}}",
        hex::encode(&hash.as_bytes()[..28])
    )
}

/// `show` of a `Timelock`. Conway has no `RequireGuard`, and its decoder refuses one. A script in another one has a hash of zeros in cardano-cli 11.7.
fn timelock(script: &NativeScript, hash: &str) -> String {
    let list = |scripts: &[NativeScript]| {
        let scripts = scripts
            .iter()
            .map(|script| timelock(script, &"0".repeat(64)));
        let scripts: Vec<_> = scripts.collect();
        format!(
            "(StrictSeq {{fromStrict = fromList [{}]}})",
            scripts.join(",")
        )
    };
    let raw = match script {
        NativeScript::ScriptPubkey(key) => format!("Signature ({})", key_hash(key)),
        NativeScript::ScriptAll(scripts) => format!("AllOf {}", list(scripts)),
        NativeScript::ScriptAny(scripts) => format!("AnyOf {}", list(scripts)),
        NativeScript::ScriptNOfK(n, scripts) if *n < 0 => format!("MOf ({n}) {}", list(scripts)),
        NativeScript::ScriptNOfK(n, scripts) => format!("MOf {n} {}", list(scripts)),
        NativeScript::InvalidBefore(slot) => format!("TimeStart (SlotNo {})", slot.0),
        NativeScript::InvalidHereafter(slot) => format!("TimeExpire (SlotNo {})", slot.0),
        NativeScript::RequireGuard(guard) => format!("RequireGuard ({guard:?})"),
    };
    format!("MkTimelock Timelock{raw} (blake2b_256: SafeHash \"{hash}\")")
}

/// `showTimelock`, for the scripts beside the signatures. It puts each script in a list before the
/// earlier ones, so they are in the opposite order.
fn native_script(script: &NativeScript) -> String {
    let list = |scripts: &[NativeScript]| {
        let scripts = scripts.iter().rev();
        let scripts = scripts.map(|script| format!("{} ", native_script(script)));
        scripts.collect::<String>()
    };
    match script {
        NativeScript::ScriptPubkey(key) => format!("(Signature {})", key_hash(key)),
        NativeScript::ScriptAll(scripts) => format!("(AllOf {})", list(scripts)),
        NativeScript::ScriptAny(scripts) => format!("(AnyOf {})", list(scripts)),
        NativeScript::ScriptNOfK(n, scripts) => format!("(MOf {n} {})", list(scripts)),
        NativeScript::InvalidBefore(slot) => format!("(Start >= {})", slot.0),
        NativeScript::InvalidHereafter(slot) => format!("(Expire < {})", slot.0),
        NativeScript::RequireGuard(guard) => format!("(RequireGuard {guard:?})"),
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
        let data = object([
            ("type", string("native")),
            ("script", string(native_script(script))),
        ]);
        scripts.insert(blake2b_224_tagged(0, raw).to_hex(), data);
    }
    let plutus = [
        &witnesses.plutus_v1_scripts,
        &witnesses.plutus_v2_scripts,
        &witnesses.plutus_v3_scripts,
    ];
    for (of_version, version) in plutus.into_iter().zip(1..) {
        for script in of_version {
            let mut bytes = Vec::new();
            minicbor::Encoder::new(&mut bytes).bytes(script)?;
            let data = object([
                ("type", string("plutus")),
                ("plutus version", string(format!("PlutusV{version}"))),
                ("script", string(hex::encode(bytes))),
            ]);
            scripts.insert(blake2b_224_tagged(version, script).to_hex(), data);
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
