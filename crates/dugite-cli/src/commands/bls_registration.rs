//! `dijkstra stake-pool bls-registration-certificate offline` and `online`.
//!
//! cardano-cli 12.0.0.0 `EraBased/StakePool/Run.hs` `runStakePoolBlsRegistrationCertificateCmd`
//! (L170-206): take the parameters of a pool from its registration certificate, from the output of
//! `query pool-state` or from a node, replace only `sppBlsKey` with `toLedgerBlsKey blsSkey`, print
//! the pool id and the old and new BLS key to stderr, with a warning for what the certificate
//! overrides, and write it as a `"Certificate"` text envelope described `"Stake Pool Registration
//! Certificate"`.
//!
//! The certificate has the form of the Dijkstra ledger: the BLS key follows the VRF key hash, and
//! the array grows to 11 elements (cardano-ledger 12.0.1, `State/StakePool.hs`
//! `withStakePoolParamsFlatEncoding`).

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use minicbor::data::Tag;
use minicbor::Encoder;

use super::cert_view::{
    decode_pool_registration, read_certificate_envelope, view_certificate, CertEra, PoolParams,
};
use super::credential::parse_pool_id;
use super::envelope::{NodeNetwork, NodeSocket};
use super::query::{pool_state_of, QueryNode};
use super::tx_metadata::{parse_json, Json};
use super::{key_file, pool_args};

#[derive(clap::Subcommand, Debug)]
pub enum BlsRegistrationCommands {
    /// From the parameters in a registration certificate or in the JSON output of `query
    /// pool-state`, without a node.
    Offline {
        #[command(flatten)]
        source: FileSource,
        /// Input filepath of the BLS signing key.
        #[arg(long, value_name = "FILEPATH")]
        bls_signing_key_file: PathBuf,
        /// The output file.
        #[arg(long, value_name = "FILEPATH")]
        out_file: PathBuf,
    },
    /// From the parameters that a running node reports.
    Online {
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        node: QueryNode,
        /// Stake pool id (bech32 or hex).
        #[arg(long, value_name = "STAKE_POOL_ID")]
        stake_pool_id: String,
        /// Keep the current parameters of the pool.
        #[arg(
            long,
            conflicts_with = "pending_params",
            required_unless_present = "pending_params"
        )]
        current_params: bool,
        /// Keep the parameters of the pending update of the pool.
        #[arg(long)]
        pending_params: bool,
        /// Input filepath of the BLS signing key.
        #[arg(long, value_name = "FILEPATH")]
        bls_signing_key_file: PathBuf,
        /// The output file.
        #[arg(long, value_name = "FILEPATH")]
        out_file: PathBuf,
    },
}

#[derive(clap::Args, Debug)]
pub struct FileSource {
    /// Filepath of the stake pool registration certificate to copy the parameters from.
    #[arg(
        long,
        value_name = "FILEPATH",
        required_unless_present = "pool_state_file",
        conflicts_with_all = ["pool_state_file", "stake_pool_id", "current_params",
            "pending_params", "mainnet", "testnet_magic"]
    )]
    registration_certificate_file: Option<PathBuf>,
    /// Path to the JSON file produced by `query pool-state`.
    #[arg(long, value_name = "FILEPATH", requires = "stake_pool_id")]
    pool_state_file: Option<PathBuf>,
    /// Stake pool id (bech32 or hex).
    #[arg(long, value_name = "STAKE_POOL_ID")]
    stake_pool_id: Option<String>,
    /// Keep the current parameters of the pool. Give the network too, which the file does not have.
    #[arg(long, conflicts_with = "pending_params")]
    current_params: bool,
    /// Keep the parameters of the pending update of the pool.
    #[arg(long, conflicts_with_all = ["mainnet", "testnet_magic"])]
    pending_params: bool,
    #[command(flatten)]
    network: NodeNetwork,
}

/// The parameters to keep, and the public BLS key that the pool has now.
type Kept = (PoolParams, Option<Vec<u8>>);

impl BlsRegistrationCommands {
    pub fn run(self) -> Result<()> {
        let (kept, bls_signing_key_file, out_file) = match self {
            Self::Offline {
                source,
                bls_signing_key_file,
                out_file,
            } => (source.kept()?, bls_signing_key_file, out_file),
            Self::Online {
                socket,
                node,
                stake_pool_id,
                current_params,
                pending_params: _,
                bls_signing_key_file,
                out_file,
            } => {
                let pool = parse_pool_id(&stake_pool_id)?;
                let choice = match current_params {
                    true => Choice::Current {
                        mainnet: node.is_mainnet()?,
                    },
                    false => Choice::Pending,
                };
                let states = pool_state_of(&socket, &node, &pool)?;
                let kept = select(&states, None, &pool, choice)?;
                (kept, bls_signing_key_file, out_file)
            }
        };
        write(kept, &bls_signing_key_file, &out_file)
    }
}

impl FileSource {
    fn kept(self) -> Result<Kept> {
        if let Some(file) = self.registration_certificate_file {
            return from_certificate(&file);
        }
        let (Some(file), Some(pool)) = (self.pool_state_file, self.stake_pool_id) else {
            bail!("missing: --pool-state-file and --stake-pool-id");
        };
        let choice = match (self.current_params, self.pending_params) {
            (true, false) => Choice::Current {
                mainnet: self.network.testnet_magic()?.is_none(),
            },
            (false, true) => Choice::Pending,
            _ => bail!("missing: --current-params or --pending-params"),
        };
        let text = std::fs::read_to_string(&file)
            .with_context(|| format!("failed to read {}", file.display()))?;
        let states = parse_json(&text).map_err(|e| anyhow!("{}: not JSON: {e}", file.display()))?;
        select(&states, Some(&file), &parse_pool_id(&pool)?, choice)
    }
}

fn from_certificate(file: &Path) -> Result<Kept> {
    let cbor = read_certificate_envelope(file)?;
    // The file must read as a Dijkstra certificate at all...
    let (era, _, _) = view_certificate(&cbor)?;
    if era != CertEra::Dijkstra {
        bail!(
            "{}: the certificate does not decode as a Dijkstra-era certificate",
            file.display()
        );
    }
    // ...and be a pool registration.
    let params = decode_pool_registration(&cbor, CertEra::Dijkstra)?.ok_or_else(|| {
        anyhow!(
            "{} is not a stake pool registration certificate",
            file.display()
        )
    })?;
    let key = params.bls.as_ref().map(|(key, _)| key.clone());
    Ok((params, key))
}

// ── The output of `query pool-state` ────────────────────────────────────────

enum Choice {
    /// The parameters in force, with the reward account on this network: the state has none.
    Current {
        mainnet: bool,
    },
    Pending,
}

/// `selectPoolParameters` (L258-329). `file` is where the states are from, `None` for a node.
fn select(states: &Json, file: Option<&Path>, pool: &[u8], choice: Choice) -> Result<Kept> {
    let Json::Object(states) = states else {
        bail!("the pool states are not a JSON object");
    };
    let id = bech32_of("pool", pool)?;
    let state = states.get(&hex::encode(pool)).ok_or_else(|| match file {
        Some(file) => anyhow!("The pool state file {} has no pool {id}.", file.display()),
        None => anyhow!("The pool {id} is not registered on the node."),
    })?;
    let pending = optional(state, "futureStakePoolParams")?;
    let kept = match choice {
        Choice::Current { mainnet } => {
            let (is_script, credential) = account_credential(member(state, "accountId")?)?;
            let mut account = vec![0xe0 | u8::from(is_script) << 4 | u8::from(mainnet)];
            account.extend(credential);
            let key = match optional(state, "blsKey")? {
                Some(key) => Some(bytes(member(key, "key")?)?),
                None => None,
            };
            if pending.is_some() {
                warning(
                    "The pool has a pending parameter update. The new certificate replaces it.",
                );
            }
            (params(state, pool.to_vec(), account)?, key)
        }
        Choice::Pending => {
            let pending = pending.ok_or_else(|| {
                let has = match file {
                    Some(file) => format!("{id} in the pool state file {}", file.display()),
                    None => id.clone(),
                };
                anyhow!("The pool {has} has no pending parameter update. Use --current-params.")
            })?;
            let address = member(pending, "accountAddress")?;
            let network = match member(address, "network")? {
                Json::String(network) if network == "Mainnet" => 1,
                Json::String(network) if network == "Testnet" => 0,
                other => bail!("not a network: {other:?}"),
            };
            let (is_script, credential) = account_credential(member(address, "credential")?)?;
            let mut account = vec![0xe0 | u8::from(is_script) << 4 | network];
            account.extend(credential);
            let key = match optional(pending, "blsKey")? {
                Some(key) => Some(bytes(member(key, "blsPubKey")?)?),
                None => None,
            };
            let pool = hash::<28>(member(pending, "poolId")?)?;
            (params(pending, pool, account)?, key)
        }
    };
    if let Some(epoch) = optional(state, "retiring")? {
        warning(&format!(
            "The pool is scheduled to retire in epoch {}. The new certificate cancels the \
             retirement.",
            word(epoch)?
        ));
    }
    Ok(kept)
}

/// The fields that `StakePoolParams` and the state of a pool have in common.
fn params(json: &Json, operator: Vec<u8>, reward_account: Vec<u8>) -> Result<PoolParams> {
    let (margin_raw, margin) = margin(member(json, "margin")?)?;
    let owners = array(member(json, "owners")?)?;
    let relays = array(member(json, "relays")?)?;
    let metadata = match optional(json, "metadata")? {
        None => None,
        Some(metadata) => {
            let url = string(member(metadata, "url")?)?;
            let url = pool_args::metadata_url(url).map_err(|e| anyhow!("{e}"))?;
            Some((url, bytes(member(metadata, "hash")?)?))
        }
    };
    let mut metadata_raw = Vec::new();
    let mut e = Encoder::new(&mut metadata_raw);
    match &metadata {
        None => e.null()?,
        Some((url, hash)) => e.array(2)?.str(url)?.bytes(hash)?,
    };
    Ok(PoolParams {
        operator,
        vrf: hash::<32>(member(json, "vrf")?)?,
        bls: None,
        pledge: word(member(json, "pledge")?)?,
        cost: word(member(json, "cost")?)?,
        margin_raw,
        margin,
        reward_account,
        owners: owners.iter().map(hash::<28>).collect::<Result<_>>()?,
        relays_raw: relays.iter().map(relay).collect::<Result<_>>()?,
        relays: Vec::new(),
        metadata_raw,
        metadata,
    })
}

/// A decimal number, or `{"numerator", "denominator"}` where that would not be exact.
fn margin(json: &Json) -> Result<(Vec<u8>, (u64, u64))> {
    let text = match json {
        Json::Number(text) => text.clone(),
        json => {
            let part = |name| word(member(json, name)?);
            format!("{}/{}", part("numerator")?, part("denominator")?)
        }
    };
    let margin = pool_args::margin(&text).map_err(|e| anyhow!("the margin {text}: {e}"))?;
    let margin = (margin.numerator, margin.denominator);
    let mut raw = Vec::new();
    let mut e = Encoder::new(&mut raw);
    e.tag(Tag::new(30))?
        .array(2)?
        .u64(margin.0)?
        .u64(margin.1)?;
    Ok((raw, margin))
}

/// `StakePoolRelay` (cardano-ledger 12.0.1 `State/StakePool.hs` L424-444).
fn relay(json: &Json) -> Result<Vec<u8>> {
    let mut raw = Vec::new();
    let mut e = Encoder::new(&mut raw);
    let port = |e: &mut Encoder<&mut Vec<u8>>, json: &Json| -> Result<()> {
        match optional(json, "port")? {
            None => e.null()?,
            Some(port) => e.u16(u16::try_from(word(port)?)?)?,
        };
        Ok(())
    };
    let name = |json: &Json| -> Result<String> {
        let name = string(member(json, "dnsName")?)?;
        if name.len() > 128 || !name.is_ascii() {
            bail!("not a DNS name of a relay: {name:?}");
        }
        Ok(name.to_string())
    };
    if let Some(json) = optional(json, "single host address")? {
        e.array(4)?.u8(0)?;
        port(&mut e, json)?;
        match optional(json, "IPv4")? {
            None => e.null()?,
            Some(ip) => e.bytes(&string(ip)?.parse::<std::net::Ipv4Addr>()?.octets())?,
        };
        match optional(json, "IPv6")? {
            None => e.null()?,
            Some(ip) => {
                // Four 32-bit words in little-endian order.
                let mut ip = string(ip)?.parse::<std::net::Ipv6Addr>()?.octets();
                ip.chunks_exact_mut(4).for_each(<[u8]>::reverse);
                e.bytes(&ip)?
            }
        };
    } else if let Some(json) = optional(json, "single host name")? {
        e.array(3)?.u8(1)?;
        port(&mut e, json)?;
        e.str(&name(json)?)?;
    } else {
        let name = name(member(json, "multi host name")?)?;
        e.array(2)?.u8(2)?.str(&name)?;
    }
    Ok(raw)
}

/// Whether it is a script, and the hash.
fn account_credential(json: &Json) -> Result<(bool, Vec<u8>)> {
    Ok(match optional(json, "scriptHash")? {
        Some(script) => (true, hash::<28>(script)?),
        None => (false, hash::<28>(member(json, "keyHash")?)?),
    })
}

/// The member `name`, `None` if it is absent or `null`.
fn optional<'a>(json: &'a Json, name: &str) -> Result<Option<&'a Json>> {
    let Json::Object(members) = json else {
        bail!("not a JSON object with {name:?}: {json:?}");
    };
    Ok(members.get(name).filter(|json| **json != Json::Null))
}

fn member<'a>(json: &'a Json, name: &str) -> Result<&'a Json> {
    optional(json, name)?.ok_or_else(|| anyhow!("the pool state has no {name:?}"))
}

fn array(json: &Json) -> Result<&[Json]> {
    match json {
        Json::Array(items) => Ok(items),
        other => bail!("not a JSON array: {other:?}"),
    }
}

fn string(json: &Json) -> Result<&str> {
    match json {
        Json::String(text) => Ok(text),
        other => bail!("not a JSON string: {other:?}"),
    }
}

fn word(json: &Json) -> Result<u64> {
    match json {
        Json::Number(text) => text
            .parse()
            .map_err(|_| anyhow!("not a number of 64 bits: {text}")),
        other => bail!("not a JSON number: {other:?}"),
    }
}

fn bytes(json: &Json) -> Result<Vec<u8>> {
    let text = string(json)?;
    hex::decode(text).map_err(|e| anyhow!("{text:?} is not hex: {e}"))
}

fn hash<const N: usize>(json: &Json) -> Result<Vec<u8>> {
    let bytes = bytes(json)?;
    if bytes.len() != N {
        bail!("a hash of {} bytes instead of {N}", bytes.len());
    }
    Ok(bytes)
}

// ── The certificate ─────────────────────────────────────────────────────────

fn bech32_of(prefix: &str, bytes: &[u8]) -> Result<String> {
    Ok(bech32::encode::<bech32::Bech32>(
        bech32::Hrp::parse(prefix)?,
        bytes,
    )?)
}

/// cardano-cli `printWarning`: yellow, then reset.
fn warning(text: &str) {
    eprint!("\x1b[93mWARNING: {text}\n\x1b[0m");
}

/// The BLS key of a pool registration and its proof of possession.
pub(super) fn registration_key(signing_key_file: &Path) -> Result<([u8; 192], [u8; 96])> {
    let sk = key_file::read_key(signing_key_file, key_file::BLS_SIGNING_TYPES)?.1;
    dugite_crypto::leios::registration_key(&sk).ok_or_else(|| anyhow!("invalid BLS signing key"))
}

fn write((params, old): Kept, bls_signing_key_file: &Path, out_file: &Path) -> Result<()> {
    let (pk, pop) = registration_key(bls_signing_key_file)?;

    eprintln!("Pool ID: {}", bech32_of("pool", &params.operator)?);
    match &old {
        Some(old) => eprintln!("Old BLS key: {}", bech32_of("bls_vk", old)?),
        None => eprintln!("Old BLS key: none (first registration)"),
    }
    eprintln!("New BLS key: {}", bech32_of("bls_vk", &pk)?);
    if old.is_some_and(|old| old[..] == pk[..]) {
        warning("The new BLS key is the same as the registered one.");
    }

    // The ledger decodes the certificate and re-encodes it; the margin,
    // each relay and the metadata are re-encoded with definite lengths and
    // minimal integer heads, the owners as a sorted tag-258 set. The lists of
    // owners and relays are indefinite above 23 entries.
    let out = super::sub_transaction::encode_pool_registration(&params, Some((&pk, &pop)))?;

    let text = format!(
        "{{\n    \"type\": \"Certificate\",\n    \"description\": \"Stake Pool Registration Certificate\",\n    \"cborHex\": \"{}\"\n}}\n",
        hex::encode(&out)
    );
    std::fs::write(out_file, text)?;
    Ok(())
}
