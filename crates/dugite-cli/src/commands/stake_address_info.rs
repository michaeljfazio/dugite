//! `query stake-address-info`, as cardano-cli 11.7.0.0 answers it.
//!
//! Source: `cardano-cli/src/Cardano/CLI/EraBased/Query/Run.hs`, `getQueryStakeAddressInfo`
//! and `writeStakeAddressInfo`.

use std::collections::BTreeMap;

use anyhow::{bail, Context, Result};
use dugite_primitives::governance::{encode_drep_cip129, CredKind};
use dugite_primitives::hash::Hash28;
use minicbor::Decoder;
use serde_json::{json, Value};

/// A stake address: its network and its credential, a key or a script hash.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct StakeAddress {
    mainnet: bool,
    pub(super) is_script: bool,
    pub(super) hash: [u8; 28],
}

impl StakeAddress {
    /// Refuses everything but the bech32 form of a stake address, under its network's prefix.
    pub(super) fn parse(text: &str) -> Result<Self> {
        Self::parse_bech32(text).ok_or_else(|| anyhow::anyhow!("invalid address: {text}"))
    }

    fn parse_bech32(text: &str) -> Option<Self> {
        let parsed =
            bech32::primitives::decode::CheckedHrpstring::new::<bech32::Bech32>(text).ok()?;
        let bytes: [u8; 29] = parsed.byte_iter().collect::<Vec<_>>().try_into().ok()?;
        let address = Self::from_bytes(&bytes)?;
        (parsed.hrp().to_lowercase() == address.prefix()).then_some(address)
    }

    /// Header `0b111c_nnnn`: `c` is set for a script, `nnnn` is 1 for mainnet and 0 for a
    /// test network.
    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let (header, hash) = bytes.split_first()?;
        let (mainnet, is_script) = match header {
            0xe0 => (false, false),
            0xe1 => (true, false),
            0xf0 => (false, true),
            0xf1 => (true, true),
            _ => return None,
        };
        Some(Self {
            mainnet,
            is_script,
            hash: hash.try_into().ok()?,
        })
    }

    fn prefix(&self) -> &'static str {
        if self.mainnet {
            "stake"
        } else {
            "stake_test"
        }
    }

    pub(super) fn to_bytes(&self) -> Vec<u8> {
        let header = 0xe0 | u8::from(self.is_script) << 4 | u8::from(self.mainnet);
        [&[header][..], &self.hash].concat()
    }

    fn to_bech32(&self) -> Result<String> {
        bech32_text(self.prefix(), &self.to_bytes())
    }

    /// `StakeAddressNetworkIdMismatchError`. No magic is `--mainnet`.
    pub(super) fn check_network(&self, testnet_magic: Option<u64>) -> Result<()> {
        if self.mainnet == testnet_magic.is_none() {
            return Ok(());
        }
        let kind = if self.mainnet { "mainnet" } else { "testnet" };
        let given = testnet_magic.map_or_else(
            || "mainnet".to_string(),
            |magic| format!("a testnet with network magic {magic}"),
        );
        bail!(
            "The stake address {} is a {kind} stake address, but the command was given {given}.\n\
             Check the network options, or use a stake address for the expected network.",
            self.to_bech32()?
        )
    }
}

fn bech32_text(prefix: &str, bytes: &[u8]) -> Result<String> {
    Ok(bech32::encode::<bech32::Bech32>(
        bech32::Hrp::parse(prefix)?,
        bytes,
    )?)
}

/// `StakeAddressInfoData` for one address.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct StakeAddressInfo {
    pub(super) balance: Option<u64>,
    pub(super) pool: Option<[u8; 28]>,
    pub(super) deposit: Option<u64>,
    pub(super) drep: Option<DRep>,
    /// Keyed by `txid#index`.
    pub(super) gov_action_deposits: BTreeMap<String, u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum DRep {
    Key([u8; 28]),
    Script([u8; 28]),
    AlwaysAbstain,
    AlwaysNoConfidence,
}

fn array(d: &mut Decoder<'_>, len: u64) -> Result<()> {
    match d.array()? {
        Some(n) if n == len => Ok(()),
        other => bail!("expected an array of {len}, got {other:?}"),
    }
}

fn hash<const N: usize>(d: &mut Decoder<'_>) -> Result<[u8; N]> {
    let bytes = d.bytes()?;
    bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("expected a hash of {N} bytes, got {}", bytes.len()))
}

/// Reads `len` items, or up to the break of an indefinite container.
fn items<'b>(
    d: &mut Decoder<'b>,
    len: Option<u64>,
    mut item: impl FnMut(&mut Decoder<'b>) -> Result<()>,
) -> Result<()> {
    match len {
        Some(n) => (0..n).try_for_each(|_| item(d)),
        None => {
            while d.datatype()? != minicbor::data::Type::Break {
                item(d)?;
            }
            Ok(d.skip()?)
        }
    }
}

/// The value `address` has in a `Map (Credential Staking) a`.
fn value_of<'b, T>(
    d: &mut Decoder<'b>,
    address: &StakeAddress,
    value: impl Fn(&mut Decoder<'b>) -> Result<T>,
) -> Result<Option<T>> {
    let mut found = None;
    let len = d.map()?;
    items(d, len, |d| {
        array(d, 2)?;
        let is_script = match d.u8()? {
            0 => false,
            1 => true,
            other => bail!("unknown credential type {other}"),
        };
        let credential: [u8; 28] = hash(d)?;
        let value = value(d)?;
        if (is_script, credential) == (address.is_script, address.hash) {
            found = Some(value);
        }
        Ok(())
    })?;
    Ok(found)
}

fn coin(d: &mut Decoder<'_>) -> Result<u64> {
    Ok(d.u64()?)
}

/// `GetFilteredDelegationsAndRewardAccounts`: the pool and the balance.
pub(super) fn parse_delegation_and_balance(
    d: &mut Decoder<'_>,
    address: &StakeAddress,
) -> Result<(Option<[u8; 28]>, Option<u64>)> {
    (|| {
        array(d, 2)?;
        anyhow::Ok((value_of(d, address, hash)?, value_of(d, address, coin)?))
    })()
    .context("The node's delegations and reward accounts do not decode")
}

/// `GetStakeDelegDeposits`.
pub(super) fn parse_deposit(d: &mut Decoder<'_>, address: &StakeAddress) -> Result<Option<u64>> {
    value_of(d, address, coin).context("The node's stake registration deposits do not decode")
}

/// `GetFilteredVoteDelegatees`.
pub(super) fn parse_drep(d: &mut Decoder<'_>, address: &StakeAddress) -> Result<Option<DRep>> {
    value_of(d, address, |d| match (d.array()?, d.u8()?) {
        (Some(2), 0) => Ok(DRep::Key(hash(d)?)),
        (Some(2), 1) => Ok(DRep::Script(hash(d)?)),
        (Some(1), 2) => Ok(DRep::AlwaysAbstain),
        (Some(1), 3) => Ok(DRep::AlwaysNoConfidence),
        (len, tag) => bail!("unknown DRep: tag {tag} in an array of {len:?}"),
    })
    .context("The node's vote delegations do not decode")
}

/// `GetProposals`, a `Seq GovActionState`: the deposits that return to `address`.
pub(super) fn parse_gov_action_deposits(
    d: &mut Decoder<'_>,
    address: &StakeAddress,
) -> Result<BTreeMap<String, u64>> {
    let mut deposits = BTreeMap::new();
    (|| {
        let len = d.array()?;
        items(d, len, |d| {
            array(d, 7)?;
            array(d, 2)?;
            let tx: [u8; 32] = hash(d)?;
            let index = d.u16()?;
            for _votes in ["committee", "DRep", "pool"] {
                d.skip()?;
            }
            // ProposalProcedure: deposit, return address, action, anchor.
            array(d, 4)?;
            let deposit = coin(d)?;
            let returns_to = StakeAddress::from_bytes(d.bytes()?)
                .ok_or_else(|| anyhow::anyhow!("the return address is no stake address"))?;
            for _rest in ["action", "anchor", "proposed in", "expires after"] {
                d.skip()?;
            }
            if (returns_to.is_script, returns_to.hash) == (address.is_script, address.hash) {
                deposits.insert(format!("{}#{index}", hex::encode(tx)), deposit);
            }
            Ok(())
        })
    })()
    .context("The node's governance proposals do not decode")?;
    Ok(deposits)
}

impl StakeAddressInfo {
    /// An empty list if the node holds nothing under the address. Governance deposits alone do
    /// not list it.
    pub(super) fn to_json(&self, address: &StakeAddress) -> Result<Value> {
        if self.balance.is_none()
            && self.pool.is_none()
            && self.deposit.is_none()
            && self.drep.is_none()
        {
            return Ok(json!([]));
        }
        let pool = match &self.pool {
            None => Value::Null,
            Some(pool) => json!({
                "stakePoolBech32": bech32_text("pool", pool)?,
                "stakePoolHex": hex::encode(pool),
            }),
        };
        let drep = match &self.drep {
            None => Value::Null,
            Some(DRep::AlwaysAbstain) => json!("alwaysAbstain"),
            Some(DRep::AlwaysNoConfidence) => json!("alwaysNoConfidence"),
            Some(DRep::Key(hash)) => drep_json(CredKind::Key, 0x22, "keyHash", hash)?,
            Some(DRep::Script(hash)) => drep_json(CredKind::Script, 0x23, "scriptHash", hash)?,
        };
        Ok(json!([{
            "address": address.to_bech32()?,
            "govActionDeposits": self.gov_action_deposits,
            "rewardAccountBalance": self.balance,
            "stakeDelegation": pool,
            "stakeRegistrationDeposit": self.deposit,
            "voteDelegation": drep,
        }]))
    }
}

fn drep_json(kind: CredKind, header: u8, name: &str, hash: &[u8; 28]) -> Result<Value> {
    Ok(json!({
        "cip129Bech32": encode_drep_cip129(&Hash28::from_bytes(*hash), kind)?,
        "cip129Hex": hex::encode([&[header][..], hash].concat()),
        name: hex::encode(hash),
    }))
}

/// `Json.encodeJson`: aeson-pretty, 4 spaces, sorted keys, no final newline.
pub(super) fn render_json(value: &Value) -> Result<String> {
    let mut out = Vec::new();
    let format = serde_json::ser::PrettyFormatter::with_indent(b"    ");
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, format);
    serde::Serialize::serialize(value, &mut serializer)?;
    Ok(String::from_utf8(out)?)
}

/// `Json.encodeYaml` for the values of [`StakeAddressInfo::to_json`].
pub(super) fn render_yaml(value: &Value) -> String {
    match value.as_array().map(Vec::as_slice) {
        Some([Value::Object(info)]) => {
            let mut out = String::new();
            yaml_fields(&mut out, info, 1);
            // The first field stands behind the list's dash.
            format!("- {}", out.trim_start())
        }
        _ => "[]\n".to_string(),
    }
}

fn yaml_fields(out: &mut String, fields: &serde_json::Map<String, Value>, depth: usize) {
    for (key, value) in fields {
        out.push_str(&"  ".repeat(depth));
        out.push_str(key);
        out.push(':');
        match value {
            Value::Object(inner) if !inner.is_empty() => {
                out.push('\n');
                yaml_fields(out, inner, depth + 1);
            }
            Value::String(text) if reads_as_number(text) => {
                out.push_str(&format!(" '{text}'\n"));
            }
            Value::String(text) => out.push_str(&format!(" {text}\n")),
            other => out.push_str(&format!(" {other}\n")),
        }
    }
}

/// A hash in hex that YAML would read as a number, which `Data.Yaml` puts in quotes: digits
/// only, or with one `e` between them.
fn reads_as_number(text: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match text.split_once('e') {
        None => digits(text),
        Some((mantissa, exponent)) => digits(mantissa) && digits(exponent),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDRESS: StakeAddress = StakeAddress {
        mainnet: false,
        is_script: true,
        hash: [0x33; 28],
    };

    /// `Map Credential Coin` for a list of (is script, hash byte, coin).
    fn balances(rows: &[(u8, u8, u64)], indefinite: bool) -> Vec<u8> {
        let mut e = minicbor::Encoder::new(Vec::new());
        if indefinite {
            e.begin_map().unwrap();
        } else {
            e.map(rows.len() as u64).unwrap();
        }
        for (kind, byte, coin) in rows {
            e.array(2).unwrap().u8(*kind).unwrap();
            e.bytes(&[*byte; 28]).unwrap().u64(*coin).unwrap();
        }
        if indefinite {
            e.end().unwrap();
        }
        e.into_writer()
    }

    /// The row is found by type and hash, in both length forms.
    #[test]
    fn only_the_addresss_own_credential_counts() {
        let rows = [(0, 0x33, 1), (1, 0x32, 2), (1, 0x33, 3), (1, 0x34, 4)];
        for indefinite in [false, true] {
            let cbor = balances(&rows, indefinite);
            let mut d = Decoder::new(&cbor);
            assert_eq!(parse_deposit(&mut d, &ADDRESS).unwrap(), Some(3));
            assert_eq!(d.position(), cbor.len());
            let cbor = balances(&rows[..2], indefinite);
            assert_eq!(
                parse_deposit(&mut Decoder::new(&cbor), &ADDRESS).unwrap(),
                None
            );
        }
    }

    /// A reply that does not decode is an error, not a zero or "no delegation".
    #[test]
    fn a_reply_that_does_not_decode_is_refused() {
        let good = balances(&[(1, 0x33, 3)], false);
        for end in 0..good.len() {
            let mut d = Decoder::new(&good[..end]);
            assert!(parse_deposit(&mut d, &ADDRESS).is_err(), "{end}");
        }
        let negative = [&good[..good.len() - 1], &[0x20]].concat();
        assert!(parse_deposit(&mut Decoder::new(&negative), &ADDRESS).is_err());
        assert!(parse_deposit(
            &mut Decoder::new(&balances(&[(2, 0x33, 3)], false)),
            &ADDRESS
        )
        .is_err());
        // A pool id of 27 bytes.
        let mut e = minicbor::Encoder::new(Vec::new());
        e.array(2).unwrap().map(1).unwrap().array(2).unwrap();
        e.u8(1).unwrap().bytes(&[0x33; 28]).unwrap();
        e.bytes(&[0x44; 27]).unwrap().map(0).unwrap();
        let cbor = e.into_writer();
        assert!(parse_delegation_and_balance(&mut Decoder::new(&cbor), &ADDRESS).is_err());
        // DReps: a constant with a hash, a key without one, a fifth kind.
        for drep in [&[0x82, 0x02, 0x00][..], &[0x81, 0x00], &[0x81, 0x04]] {
            let cbor = [&good[..good.len() - 1], drep].concat();
            assert!(parse_drep(&mut Decoder::new(&cbor), &ADDRESS).is_err());
        }
    }

    #[test]
    fn a_mainnet_address_needs_mainnet() {
        for is_script in [false, true] {
            let address = StakeAddress {
                mainnet: true,
                is_script,
                hash: [0x33; 28],
            };
            let text = address.to_bech32().unwrap();
            assert_eq!(StakeAddress::parse(&text).unwrap(), address);
            assert!(address.check_network(None).is_ok());
            assert!(address.check_network(Some(1)).is_err());
        }
        assert!(ADDRESS.check_network(Some(1)).is_ok());
        let error = ADDRESS.check_network(None).unwrap_err().to_string();
        assert!(
            error.contains("is a testnet stake address, but the command was given mainnet."),
            "{error}"
        );
    }
}
