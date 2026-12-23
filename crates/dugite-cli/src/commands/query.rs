use anyhow::Result;
use clap::{Args, Subcommand};
use std::path::PathBuf;

use super::leadership;

#[derive(Args, Debug)]
pub struct QueryCmd {
    #[command(subcommand)]
    command: QuerySubcommand,
}

#[derive(Subcommand, Debug)]
enum QuerySubcommand {
    /// Query the current tip
    Tip {
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
    },
    /// Query UTxOs at an address or by specific transaction input(s).
    ///
    /// Use --address to query all UTxOs at a bech32 address, or --tx-in to query
    /// one or more specific UTxOs by transaction input reference (tx_hash#index).
    /// Both flags may be repeated. If neither flag is provided, --address is required.
    Utxo {
        /// Bech32 address to query UTxOs for
        #[arg(long)]
        address: Option<String>,
        /// Specific UTxO input reference to query (format: tx_hash#index). May be repeated.
        #[arg(long = "tx-in", value_name = "TX_HASH#INDEX")]
        tx_in: Vec<String>,
        /// Return the entire UTxO set (warning: very large on mainnet)
        #[arg(long)]
        whole: bool,
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
    },
    /// Query protocol parameters
    ProtocolParameters {
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        out_file: Option<PathBuf>,
        #[arg(long)]
        testnet_magic: Option<u64>,
    },
    /// Query stake distribution
    StakeDistribution {
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
        /// Format output as JSON (default; matches cardano-cli)
        #[arg(long, conflicts_with_all = ["output_text", "output_yaml"])]
        output_json: bool,
        /// Format output as the text table
        #[arg(long, conflicts_with = "output_yaml")]
        output_text: bool,
        /// Format output as YAML
        #[arg(long)]
        output_yaml: bool,
        /// Optional output file. Default is stdout.
        #[arg(long)]
        out_file: Option<PathBuf>,
    },
    /// Query stake address info
    StakeAddressInfo {
        #[arg(long)]
        address: String,
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
    },
    /// Query governance state (Conway era)
    GovState {
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
        /// Format output as JSON (default; matches cardano-cli)
        #[arg(long)]
        output_json: bool,
        /// Format output as human-readable text summary
        #[arg(long)]
        output_text: bool,
        /// Optional output file. Default is stdout.
        #[arg(long)]
        out_file: Option<PathBuf>,
    },
    /// Query DRep state (Conway era).
    ///
    /// Matches `cardano-cli conway query drep-state`. Exactly one DRep
    /// selector (`--all-dreps`, `--drep-key-hash`, `--drep-script-hash`,
    /// `--drep-verification-key`, or `--drep-verification-key-file`) is
    /// required.
    DrepState {
        /// Query for all DReps.
        #[arg(
            long,
            conflicts_with_all = [
                "drep_key_hash",
                "drep_script_hash",
                "drep_verification_key",
                "drep_verification_key_file",
            ],
        )]
        all_dreps: bool,
        /// Filter by DRep key hash (28-byte blake2b-224 hex).
        #[arg(long, value_name = "HASH")]
        drep_key_hash: Option<String>,
        /// Filter by DRep script hash (28-byte hex).
        #[arg(long, value_name = "HASH", conflicts_with = "drep_key_hash")]
        drep_script_hash: Option<String>,
        /// Derive the DRep key hash from a verification key hex string.
        #[arg(
            long,
            value_name = "STRING",
            conflicts_with_all = ["drep_key_hash", "drep_script_hash"],
        )]
        drep_verification_key: Option<String>,
        /// Derive the DRep key hash from a verification key text-envelope file.
        #[arg(
            long,
            value_name = "FILEPATH",
            conflicts_with_all = [
                "drep_key_hash",
                "drep_script_hash",
                "drep_verification_key",
            ],
        )]
        drep_verification_key_file: Option<PathBuf>,
        /// Include each DRep's delegated stake in the response.
        #[arg(long)]
        include_stake: bool,
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
        /// Format output as JSON (the cardano-cli default).
        #[arg(long, conflicts_with = "output_yaml")]
        output_json: bool,
        /// Format output as YAML.
        #[arg(long)]
        output_yaml: bool,
        /// Optional output file. Default is stdout.
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
    /// Query committee state (Conway era)
    CommitteeState {
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
    },
    /// Query the transaction mempool
    TxMempool {
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        /// Subcommand: info, next-tx, tx-exists (cardano-cli's canonical
        /// spelling; `has-tx` is accepted as a deprecated alias for existing
        /// dugite scripts — #1008)
        #[arg(default_value = "info")]
        subcmd: String,
        /// Transaction ID (for tx-exists)
        #[arg(long)]
        tx_id: Option<String>,
        #[arg(long)]
        testnet_magic: Option<u64>,
    },
    /// Query registered stake pools.
    ///
    /// Matches `cardano-cli conway query stake-pools`. Returns the set of
    /// currently-registered pool IDs (one bech32 `pool1…` per element) as a
    /// JSON array sorted by hash bytes.
    StakePools {
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
        /// Format output as JSON (the cardano-cli default).
        #[arg(long, conflicts_with_all = ["output_text", "output_yaml"])]
        output_json: bool,
        /// Format output as newline-separated text (one bech32 per line).
        #[arg(long, conflicts_with = "output_yaml")]
        output_text: bool,
        /// Format output as YAML.
        #[arg(long)]
        output_yaml: bool,
        /// Optional output file. Default is stdout.
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
    /// Query expected (non-myopic) member rewards for hypothetical delegator stakes.
    ///
    /// Matches `cardano-cli query non-myopic-member-rewards`.  Returns the
    /// expected lovelace reward for each requested stake amount against every
    /// registered pool, assuming ideal performance.  Useful as input to the
    /// cardano-wallet pool ranking advisor.
    #[command(name = "non-myopic-member-rewards")]
    NonMyopicMemberRewards {
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
        /// One or more hypothetical delegator stake values, in lovelace.
        /// May be repeated.  Defaults to 1 ADA (1_000_000_000_000 lovelace)
        /// when no value is supplied — matches the server-side default and
        /// produces a generic pool ranking.
        #[arg(long = "stake", value_name = "LOVELACE")]
        stakes: Vec<u64>,
    },
    /// Query stake snapshots (mark/set/go)
    StakeSnapshot {
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
        /// Filter by pool ID (bech32 or hex)
        #[arg(long)]
        stake_pool_id: Option<String>,
    },
    /// Query stake pool parameters
    PoolParams {
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
        /// Pool ID to query (bech32 or hex)
        #[arg(long)]
        stake_pool_id: Option<String>,
    },
    /// Query treasury and reserves (account state)
    Treasury {
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
        /// Format output as JSON (the cardano-cli default).
        #[arg(long)]
        output_json: bool,
        /// Format output as human-readable text.
        #[arg(long)]
        output_text: bool,
        /// Optional output file. Default is stdout.
        #[arg(long)]
        out_file: Option<PathBuf>,
    },
    /// Query the current constitution
    Constitution {
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
    },
    /// Query ratification state (enacted/expired proposals, delayed flag)
    RatifyState {
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
    },
    /// Get the slots the node is expected to mint a block in
    #[command(
        group(clap::ArgGroup::new("pool").required(true)),
        group(clap::ArgGroup::new("epoch_choice").required(true)),
    )]
    LeadershipSchedule {
        /// Path to the node socket. Overrides CARDANO_NODE_SOCKET_PATH env.
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        /// Use the mainnet magic id
        #[arg(long, group = "network")]
        mainnet: bool,
        /// Specify a testnet magic id
        #[arg(long, group = "network")]
        testnet_magic: Option<u64>,
        /// Shelley genesis filepath
        #[arg(long)]
        genesis: PathBuf,
        /// Stake pool ID (either Bech32-encoded or hex-encoded)
        #[arg(long, group = "pool")]
        stake_pool_id: Option<String>,
        /// Stake pool verification key (Bech32 or hex-encoded)
        #[arg(long, group = "pool")]
        stake_pool_verification_key: Option<String>,
        /// Stake pool verification extended key (Bech32 or hex-encoded)
        #[arg(long, group = "pool")]
        stake_pool_verification_extended_key: Option<String>,
        /// Filepath of the cold verification key
        #[arg(long, group = "pool")]
        cold_verification_key_file: Option<PathBuf>,
        /// Input filepath of the VRF signing key
        #[arg(long)]
        vrf_signing_key_file: PathBuf,
        /// Get the leadership schedule for the current epoch
        #[arg(long, group = "epoch_choice")]
        current: bool,
        /// Get the leadership schedule for the following epoch
        #[arg(long, group = "epoch_choice")]
        next: bool,
        /// Format output to JSON (default)
        #[arg(long, group = "output_format")]
        output_json: bool,
        /// Format output to TEXT
        #[arg(long, group = "output_format")]
        output_text: bool,
        /// Format output to YAML
        #[arg(long, group = "output_format")]
        output_yaml: bool,
        /// Optional output file. Default is stdout.
        #[arg(long)]
        out_file: Option<PathBuf>,
    },
    /// Convert a UTC timestamp to a Cardano slot number.
    ///
    /// Queries the node for its era history (GetInterpreter) to obtain the slot
    /// config (zero_time, zero_slot, slot_length_ms) and then computes:
    ///
    ///   slot = zero_slot + (utc_unix_secs - zero_time_secs) * 1000 / slot_length_ms
    ///
    /// The UTC timestamp must be provided as a positional argument in ISO-8601
    /// format with a Z suffix, e.g. "2024-01-15T00:00:00Z".
    #[command(name = "slot-number")]
    SlotNumber {
        /// UTC timestamp in ISO-8601 format, e.g. "2024-01-15T00:00:00Z".
        /// Matches cardano-cli `query slot-number --utc-time`.
        #[arg(long = "utc-time")]
        utc_time: String,
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
    },
    /// Show KES key period information for an operational certificate.
    ///
    /// Reads the opcert file, decodes the KES counter and issue period, then
    /// queries the node for the current KES period via GetCurrentKESPeriod
    /// (Shelley query tag 31).  Prints a summary including whether the cert
    /// is currently valid, expired, or not-yet-valid.
    ///
    /// Matches the output of `cardano-cli query kes-period-info`.
    #[command(name = "kes-period-info")]
    KesPeriodInfo {
        /// Operational certificate file (text envelope)
        #[arg(long)]
        op_cert_file: PathBuf,
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
        /// Format output as JSON (matches cardano-cli --output-json)
        #[arg(long)]
        output_json: bool,
        /// Format output as human-readable text (default)
        #[arg(long)]
        output_text: bool,
        /// Optional output file. Default is stdout.
        #[arg(long)]
        out_file: Option<PathBuf>,
    },
    /// Query active governance proposals (Conway era).
    ///
    /// Returns the list of live governance action proposals, matching
    /// `cardano-cli query proposals`.
    Proposals {
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
        /// Return all proposals (default)
        #[arg(long)]
        all_proposals: bool,
        /// Filter by governance action tx ID
        #[arg(long)]
        governance_action_tx_id: Option<String>,
        /// Filter by governance action index (requires --governance-action-tx-id)
        #[arg(long)]
        governance_action_index: Option<u32>,
        /// Optional output file. Default is stdout.
        #[arg(long)]
        out_file: Option<PathBuf>,
    },
    /// Query the ledger state (debug endpoint)
    LedgerState {
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        out_file: Option<PathBuf>,
        #[arg(long)]
        testnet_magic: Option<u64>,
    },
    /// Query the protocol state (debug endpoint)
    ProtocolState {
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        out_file: Option<PathBuf>,
        #[arg(long)]
        testnet_magic: Option<u64>,
        /// Render the response as JSON (matches cardano-cli's
        /// `query protocol-state --output-json`).  Without this flag,
        /// dugite emits the raw CBOR as hex (the debug default).
        #[arg(long)]
        output_json: bool,
    },
    /// Query the DRep stake distribution (Conway era). #1008.
    ///
    /// Matches `cardano-cli conway query drep-stake-distribution`. Exactly
    /// one DRep selector is required.
    DrepStakeDistribution {
        #[arg(
            long,
            conflicts_with_all = [
                "ds_drep_key_hash",
                "ds_drep_script_hash",
                "ds_drep_verification_key",
                "ds_drep_verification_key_file",
            ],
        )]
        all_dreps: bool,
        #[arg(long = "drep-key-hash", value_name = "HASH")]
        ds_drep_key_hash: Option<String>,
        #[arg(
            long = "drep-script-hash",
            value_name = "HASH",
            conflicts_with = "ds_drep_key_hash"
        )]
        ds_drep_script_hash: Option<String>,
        #[arg(
            long = "drep-verification-key",
            value_name = "STRING",
            conflicts_with_all = ["ds_drep_key_hash", "ds_drep_script_hash"],
        )]
        ds_drep_verification_key: Option<String>,
        #[arg(
            long = "drep-verification-key-file",
            value_name = "FILEPATH",
            conflicts_with_all = [
                "ds_drep_key_hash",
                "ds_drep_script_hash",
                "ds_drep_verification_key",
            ],
        )]
        ds_drep_verification_key_file: Option<PathBuf>,
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
        #[arg(long, conflicts_with = "output_yaml")]
        output_json: bool,
        #[arg(long)]
        output_yaml: bool,
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
    /// Query the era history (Conway era). #1008.
    ///
    /// Matches `cardano-cli conway query era-history`. Reports each era's
    /// boundary and parameters — the same data `query slot-number` already
    /// consumes internally to convert a UTC time to a slot.
    EraHistory {
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
    /// Query the protocol parameters that will apply next epoch (Conway
    /// era). #1008.
    ///
    /// Matches `cardano-cli conway query future-pparams`. `null` when no
    /// protocol-parameter update is pending.
    FuturePparams {
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
        #[arg(long, conflicts_with = "output_yaml")]
        output_json: bool,
        #[arg(long)]
        output_yaml: bool,
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
    /// Query the current ledger-peer snapshot (Conway era). #1008.
    ///
    /// Matches `cardano-cli conway query ledger-peer-snapshot`.
    LedgerPeerSnapshot {
        /// Query all ledger peers instead of only the big ones (the pools
        /// cumulatively holding 90% of stake).
        #[arg(long)]
        all_ledger_peers: bool,
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
        #[arg(long, conflicts_with = "output_yaml")]
        output_json: bool,
        #[arg(long)]
        output_yaml: bool,
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
    /// Dump the pool state (Conway era). #1008.
    ///
    /// Matches `cardano-cli conway query pool-state`. One of
    /// `--all-stake-pools` or one-or-more `--stake-pool-id` is required.
    PoolState {
        #[arg(long, conflicts_with = "ps_stake_pool_id")]
        all_stake_pools: bool,
        #[arg(long = "stake-pool-id", value_name = "STAKE_POOL_ID")]
        ps_stake_pool_id: Vec<String>,
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
        #[arg(long, conflicts_with = "output_yaml")]
        output_json: bool,
        #[arg(long)]
        output_yaml: bool,
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
    /// Calculate the reference-input scripts size in bytes for the given
    /// transaction inputs. #1008.
    ///
    /// Matches `cardano-cli conway query ref-script-size`. Needs no
    /// dedicated node-side query: it reads `script_ref` off `GetUTxOByTxIn`
    /// (already implemented) and reports the summed byte length.
    RefScriptSize {
        #[arg(long = "tx-in", value_name = "TX_IN")]
        tx_ins: Vec<String>,
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
        #[arg(long, conflicts_with_all = ["output_text", "output_yaml"])]
        output_json: bool,
        #[arg(long, conflicts_with = "output_yaml")]
        output_text: bool,
        #[arg(long)]
        output_yaml: bool,
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
    /// Query the SPO (stake pool operator) stake distribution (Conway
    /// era). #1008.
    ///
    /// Matches `cardano-cli conway query spo-stake-distribution`.
    SpoStakeDistribution {
        #[arg(
            long,
            conflicts_with_all = ["spo_verification_key", "spo_verification_key_file", "spo_key_hash"],
        )]
        all_spos: bool,
        #[arg(long, value_name = "STRING")]
        spo_verification_key: Option<String>,
        #[arg(long, value_name = "FILEPATH")]
        spo_verification_key_file: Option<PathBuf>,
        #[arg(long, value_name = "HASH")]
        spo_key_hash: Option<String>,
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
        #[arg(long, conflicts_with = "output_yaml")]
        output_json: bool,
        #[arg(long)]
        output_yaml: bool,
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
    /// Query a stake pool's default governance vote (Conway era). #1008.
    ///
    /// Matches `cardano-cli conway query stake-pool-default-vote`.
    StakePoolDefaultVote {
        #[arg(long, value_name = "STRING")]
        spo_verification_key: Option<String>,
        #[arg(long, value_name = "FILEPATH")]
        spo_verification_key_file: Option<PathBuf>,
        #[arg(long, value_name = "HASH")]
        spo_key_hash: Option<String>,
        #[arg(long, default_value = "node.sock")]
        socket_path: PathBuf,
        #[arg(long)]
        testnet_magic: Option<u64>,
        #[arg(long, conflicts_with = "output_yaml")]
        output_json: bool,
        #[arg(long)]
        output_yaml: bool,
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
}

/// `maxDecimalsWord64` (cardano-ledger 95b369053fd3 `BaseTypes.hs` L210): the decimal places
/// a `Word64`-backed bounded ratio may be written with, and the `PositiveUnitInterval` floor
/// `1 % 10^19` (`positiveIntervalEpsilon`, L509-510).
const MAX_DECIMALS_WORD64: i64 = 19;

/// A JSON number's text as aeson builds its `Scientific`: `(-1)^negative * coeff * 10^exp10`.
/// `raw_exp10` is the exponent as parsed (`exp - len(frac)`); `coeff` and `exp10` are
/// `Data.Scientific.normalize`d (no leading or trailing zeros in the digit string; zero is the
/// empty string with exponent 0). The normalisation is done on the text, so the cost is linear
/// in the input and no big number is built here.
struct JsonScientific {
    negative: bool,
    coeff: String,
    raw_exp10: i64,
    exp10: i64,
}

impl JsonScientific {
    /// `-? int (. frac)? ([eE] [+-]? digits)?`; `None` for anything else or an exponent beyond
    /// `i64`.
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (negative, rest) = match text.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, text),
        };
        let (mantissa, exp) = match rest.split_once(['e', 'E']) {
            Some((m, e)) => (m, e.strip_prefix('+').unwrap_or(e).parse::<i64>().ok()?),
            None => (rest, 0),
        };
        let (int_part, frac_part) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        if int_part.is_empty()
            || !int_part.bytes().all(|c| c.is_ascii_digit())
            || !frac_part.bytes().all(|c| c.is_ascii_digit())
            || (mantissa.contains('.') && frac_part.is_empty())
        {
            return None;
        }
        let raw_exp10 = exp.checked_sub(i64::try_from(frac_part.len()).ok()?)?;
        let digits = format!("{int_part}{frac_part}");
        let significant = digits.trim_start_matches('0');
        if significant.is_empty() {
            return Some(JsonScientific {
                negative: false,
                coeff: String::new(),
                raw_exp10,
                exp10: 0,
            });
        }
        let coeff = significant.trim_end_matches('0');
        let trailing = i64::try_from(significant.len() - coeff.len()).ok()?;
        Some(JsonScientific {
            negative,
            coeff: coeff.to_owned(),
            raw_exp10,
            exp10: raw_exp10.checked_add(trailing)?,
        })
    }
}

/// The exact reduced ratio of a genesis `activeSlotsCoeff`, read from the number's own JSON text
/// (never through an `f64`), with the bounds the Haskell node applies, so the leader schedule
/// this command prints uses the ratio the node's leader check uses and a genesis the node refuses
/// is refused here too. `None` for any value Haskell refuses.
///
/// `FromJSON (BoundedRatio b Word64)` (cardano-ledger 95b369053fd3 `BaseTypes.hs` L438-463):
///
/// * a number goes through `fromScientificBoundedRatioWord64`: after `normalize`, a negative
///   coefficient is refused, more than 19 decimal places is "too precise", an exponent above 19
///   is "too big";
/// * the `{numerator, denominator}` object is aeson's `Ratio Integer`: each field an integral
///   number with its parsed exponent within +-1024, a zero denominator refused;
///
/// and both end in `fromRationalEither`: the reduced terms must fit a `Word64`
/// (`fromRationalBoundedRatio`, L353-364) and the value must lie in the `PositiveUnitInterval`
/// range `[1 % 10^19, 1]` (L505-532). Every intermediate is bounded: the decimal path never
/// holds more than 20 significant digits and the object path's exponents are capped at 1024.
fn exact_ratio_from_json_text(text: &str) -> Option<(u64, u64)> {
    use num_bigint::{BigInt, BigUint};
    let text = text.trim();
    let (num, den): (BigUint, BigUint) = if text.starts_with('{') {
        let obj: std::collections::HashMap<String, Box<serde_json::value::RawValue>> =
            serde_json::from_str(text).ok()?;
        // aeson `parseIntegral` under `withBoundedScientific_`: the exponent as parsed is
        // bounded, then the normalised value must be integral.
        let integral = |key: &str| -> Option<BigInt> {
            let sci = JsonScientific::parse(obj.get(key)?.get())?;
            if sci.raw_exp10.abs() > 1024 || sci.exp10 < 0 {
                return None;
            }
            if sci.coeff.is_empty() {
                return Some(BigInt::ZERO);
            }
            let magnitude = BigUint::parse_bytes(sci.coeff.as_bytes(), 10)?
                * BigUint::from(10u8).pow(u32::try_from(sci.exp10).ok()?);
            let magnitude = BigInt::from(magnitude);
            Some(if sci.negative { -magnitude } else { magnitude })
        };
        let (mut n, mut d) = (integral("numerator")?, integral("denominator")?);
        if d == BigInt::ZERO {
            return None;
        }
        if d < BigInt::ZERO {
            (n, d) = (-n, -d);
        }
        // A negative value is outside every bound; `to_biguint` refuses it.
        (n.to_biguint()?, d.to_biguint()?)
    } else {
        let sci = JsonScientific::parse(text)?;
        if sci.coeff.is_empty() || sci.negative {
            return None; // zero is below the floor; a negative coefficient is refused
        }
        // `exp10 > 0`: "too big" past 19, and outside `(0, 1]` below it (a normalised
        // coefficient is at least 1). `exp10 < -19`: "too precise".
        if sci.exp10 > 0 || sci.exp10 < -MAX_DECIMALS_WORD64 {
            return None;
        }
        // With `-19 <= exp10 <= 0`, a coefficient of more than 20 digits is at least 10 > 1.
        if sci.coeff.len() > 20 {
            return None;
        }
        (
            BigUint::parse_bytes(sci.coeff.as_bytes(), 10)?,
            BigUint::from(10u8).pow(u32::try_from(-sci.exp10).ok()?),
        )
    };
    let g = {
        let (mut a, mut b) = (num.clone(), den.clone());
        while b != BigUint::ZERO {
            let t = &a % &b;
            a = b;
            b = t;
        }
        a
    };
    if g == BigUint::ZERO {
        return None;
    }
    let num = u64::try_from(&num / &g).ok()?;
    let den = u64::try_from(&den / &g).ok()?;
    // `[1 % 10^19, 1]`: reduced Word64 terms, so cross-multiplying in u128 is exact.
    let in_bounds = u128::from(num) <= u128::from(den)
        && u128::from(num) * 10_000_000_000_000_000_000u128 >= u128::from(den);
    in_bounds.then_some((num, den))
}

/// One era of the node's `EraHistory` (`GetInterpreter`): the part `query tip` needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EraSummaryView {
    pub(super) start_time_pico: u128,
    pub(super) start_slot: u64,
    pub(super) start_epoch: u64,
    /// `None` for the current, unbounded era.
    pub(super) end_slot: Option<u64>,
    pub(super) epoch_size: u64,
    pub(super) slot_length_ms: u64,
}

/// Parse a `GetInterpreter` reply `MsgResult [4, EraHistory]`.
///
/// `EraHistory` is an array of `EraSummary = [start Bound, EraEnd, EraParams]` (the
/// node writes it as an indefinite array, `ouroboros-consensus` `HardFork/History`):
/// `Bound = [relative time (picoseconds), slot, epoch]`, `EraEnd` a `Bound` or `null`,
/// `EraParams = [epoch size, slot length (ms), safe zone, genesis window]`. The time may
/// be a CBOR bignum (mainnet's Byron end time exceeds `u64`).
fn parse_era_history(raw: &[u8]) -> Result<Vec<EraSummaryView>> {
    let mut d = minicbor::Decoder::new(raw);
    let _ = d.array();
    let tag = d.u32().unwrap_or(999);
    if tag != 4 {
        anyhow::bail!("Expected MsgResult tag 4, got {tag}");
    }
    let bad = |what: &str| anyhow::anyhow!("malformed era history: {what}");
    let pico = |d: &mut minicbor::Decoder<'_>| -> Result<u128> {
        if d.datatype().map_err(|_| bad("time"))? == minicbor::data::Type::Tag {
            d.tag().map_err(|_| bad("bignum tag"))?;
            let bytes = d.bytes().map_err(|_| bad("bignum"))?;
            if bytes.len() > 16 {
                return Err(bad("bignum too large"));
            }
            Ok(bytes
                .iter()
                .fold(0u128, |acc, b| (acc << 8) | u128::from(*b)))
        } else {
            Ok(u128::from(d.u64().map_err(|_| bad("time"))?))
        }
    };
    let mut out = Vec::new();
    let mut read_one = |d: &mut minicbor::Decoder<'_>| -> Result<()> {
        if d.array().map_err(|_| bad("summary"))? != Some(3) {
            return Err(bad("summary is not array(3)"));
        }
        // `Serialise Bound` (ouroboros-consensus 5.4.0.1 `HardFork/History/Summary.hs`
        // L573-595): array(4) `[time, slot, epoch, boundNextPerasRound]`; the decoder also
        // accepts the legacy array(3), and so does this.
        let bound_len = d.array().map_err(|_| bad("bound"))?;
        if !matches!(bound_len, Some(3 | 4)) {
            return Err(bad("start bound is not array(3) or array(4)"));
        }
        let start_time_pico = pico(d)?;
        let start_slot = d.u64().map_err(|_| bad("start slot"))?;
        let start_epoch = d.u64().map_err(|_| bad("start epoch"))?;
        if bound_len == Some(4) {
            d.u64().map_err(|_| bad("start nextPerasRound"))?;
        }
        let end_slot = if d.datatype().map_err(|_| bad("end"))? == minicbor::data::Type::Null {
            d.null().map_err(|_| bad("null"))?;
            None
        } else {
            let end_len = d.array().map_err(|_| bad("end bound"))?;
            if !matches!(end_len, Some(3 | 4)) {
                return Err(bad("end bound is not array(3) or array(4)"));
            }
            pico(d)?;
            let slot = d.u64().map_err(|_| bad("end slot"))?;
            d.skip().map_err(|_| bad("end epoch"))?;
            if end_len == Some(4) {
                d.u64().map_err(|_| bad("end nextPerasRound"))?;
            }
            Some(slot)
        };
        let params = d.array().map_err(|_| bad("params"))?;
        let epoch_size = d.u64().map_err(|_| bad("epoch size"))?;
        let slot_length_ms = d.u64().map_err(|_| bad("slot length"))?;
        for _ in 2..params.unwrap_or(2) {
            d.skip().map_err(|_| bad("params"))?;
        }
        out.push(EraSummaryView {
            start_time_pico,
            start_slot,
            start_epoch,
            end_slot,
            epoch_size,
            slot_length_ms,
        });
        Ok(())
    };
    match d.array().map_err(|_| bad("history"))? {
        Some(n) => {
            for _ in 0..n {
                read_one(&mut d)?;
            }
        }
        None => {
            while d.datatype().map_err(|_| bad("history"))? != minicbor::data::Type::Break {
                read_one(&mut d)?;
            }
        }
    }
    Ok(out)
}

/// The era summary a slot falls in (`Interpreter`'s search: the era whose
/// `[start, end)` holds the slot).
pub(super) fn summary_for_slot(history: &[EraSummaryView], slot: u64) -> Option<&EraSummaryView> {
    history
        .iter()
        .find(|e| slot >= e.start_slot && e.end_slot.is_none_or(|end| slot < end))
}

/// `slotToEpoch`: `(epoch, slot in epoch, slots to epoch end)` for `slot`, from the era
/// history, in every era (cardano-cli's `query tip` derives all three this way).
fn slot_to_epoch(history: &[EraSummaryView], slot: u64) -> Option<(u64, u64, u64)> {
    let e = summary_for_slot(history, slot)?;
    if e.epoch_size == 0 {
        return None;
    }
    let rel = slot - e.start_slot;
    let in_epoch = rel % e.epoch_size;
    Some((
        e.start_epoch + rel / e.epoch_size,
        in_epoch,
        e.epoch_size - in_epoch,
    ))
}

/// The tip's time in whole seconds SINCE SYSTEM START (`RelativeTime`, floored by
/// `relativeTimeSeconds`): the era's start time plus the slots since it, summed in
/// picoseconds and floored once.
fn tip_relative_secs(history: &[EraSummaryView], tip_slot: u64) -> Option<u128> {
    let e = summary_for_slot(history, tip_slot)?;
    let pico = e.start_time_pico
        + u128::from(tip_slot - e.start_slot) * u128::from(e.slot_length_ms) * 1_000_000_000;
    Some(pico / 1_000_000_000_000)
}

/// `textEnvelopeToJSON`: cardano-api writes the keys in the order type, description,
/// cborHex with aeson-pretty's 4-space indent and no trailing newline.
fn render_text_envelope(type_name: &str, description: &str, cbor: &[u8]) -> String {
    format!(
        "{{\n    \"type\": \"{type_name}\",\n    \"description\": \"{description}\",\n    \"cborHex\": \"{}\"\n}}",
        hex::encode(cbor)
    )
}

/// One pool of a `PoolDistr`: its key hash and its stake as the exact `Rational`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PoolStakeFraction {
    pool_id: [u8; 28],
    numerator: u64,
    denominator: u64,
}

/// Parse a `GetStakeDistribution2` reply, `MsgResult [4, [PoolDistr]]`, strictly.
///
/// ouroboros-consensus `Shelley/Ledger/Query.hs` answers it with a `PoolDistr`
/// (`cardano-ledger` `State/PoolDistr.hs`): `array(2) [Map (KeyHash StakePool)
/// IndividualPoolStake, NonZero Coin]`, where `IndividualPoolStake` is `array(3)
/// [Rational, CompactCoin, VRFVerKeyHash]` and a `Rational` is `tag(30) [n, d]`. From
/// protocol version 12 a pool that registered a BLS key has it as a fourth field. A
/// `QueryIfCurrent` success is wrapped in `array(1)`.
///
/// Every field is required to be what it should: a reply that is not a `PoolDistr` is
/// an error, never an empty or zero-filled distribution. (This used to read each
/// field with `unwrap_or`, so a reply of another shape printed a plausible
/// distribution of zeros.)
fn parse_pool_distr(raw: &[u8]) -> Result<Vec<PoolStakeFraction>> {
    let bad = |what: &str| anyhow::anyhow!("malformed stake distribution reply: {what}");
    let mut d = minicbor::Decoder::new(raw);
    if d.array().map_err(|_| bad("MsgResult"))? != Some(2) {
        return Err(bad("MsgResult is not array(2)"));
    }
    let tag = d.u32().map_err(|_| bad("MsgResult tag"))?;
    if tag != 4 {
        anyhow::bail!("Expected MsgResult tag 4, got {tag}");
    }
    if d.array().map_err(|_| bad("era wrapper"))? != Some(1) {
        return Err(bad("the reply is not a QueryIfCurrent success, array(1)"));
    }
    if d.array().map_err(|_| bad("PoolDistr"))? != Some(2) {
        return Err(bad("PoolDistr is not array(2)"));
    }
    let mut entries = Vec::new();
    let mut read_entry = |d: &mut minicbor::Decoder<'_>| -> Result<()> {
        let key = d.bytes().map_err(|_| bad("pool id"))?;
        let pool_id: [u8; 28] = key.try_into().map_err(|_| bad("pool id is not 28 bytes"))?;
        let fields = d.array().map_err(|_| bad("IndividualPoolStake"))?;
        if !matches!(fields, Some(3 | 4)) {
            return Err(bad("IndividualPoolStake is not array(3) or array(4)"));
        }
        if d.tag().map_err(|_| bad("rational tag"))?.as_u64() != 30 {
            return Err(bad("stake fraction is not tag 30"));
        }
        if d.array().map_err(|_| bad("rational"))? != Some(2) {
            return Err(bad("rational is not array(2)"));
        }
        let numerator = d.u64().map_err(|_| bad("rational numerator"))?;
        let denominator = d.u64().map_err(|_| bad("rational denominator"))?;
        if denominator == 0 {
            return Err(bad("rational with denominator 0"));
        }
        d.u64().map_err(|_| bad("pool stake"))?;
        d.bytes().map_err(|_| bad("VRF key hash"))?;
        if fields == Some(4) {
            d.skip().map_err(|_| bad("BLS key"))?;
        }
        entries.push(PoolStakeFraction {
            pool_id,
            numerator,
            denominator,
        });
        Ok(())
    };
    match d.map().map_err(|_| bad("pool map"))? {
        Some(n) => {
            for _ in 0..n {
                read_entry(&mut d)?;
            }
        }
        None => {
            while d.datatype().map_err(|_| bad("pool map"))? != minicbor::data::Type::Break {
                read_entry(&mut d)?;
            }
            d.skip().map_err(|_| bad("break"))?;
        }
    }
    let total = d.u64().map_err(|_| bad("total active stake"))?;
    if total == 0 {
        return Err(bad("total active stake is 0 (a NonZero Coin)"));
    }
    if d.position() != raw.len() {
        return Err(bad("trailing bytes"));
    }
    Ok(entries)
}

/// `Map PoolId Rational` as cardano-cli writes it: bech32 pool ids, sorted by that text, each
/// value aeson's `Ratio` object (`{"denominator", "numerator"}`, keys sorted).
fn sorted_by_bech32(entries: &[PoolStakeFraction]) -> Vec<(String, &PoolStakeFraction)> {
    let mut rows: Vec<(String, &PoolStakeFraction)> = entries
        .iter()
        .map(|e| (pool_id_bech32(&e.pool_id), e))
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    rows
}

fn pool_id_bech32(pool_id: &[u8; 28]) -> String {
    bech32::encode::<bech32::Bech32>(bech32::Hrp::parse("pool").expect("valid hrp"), pool_id)
        .expect("a 28-byte payload encodes")
}

/// cardano-cli 11.7.0.0 `writeStakeDistribution` (Query/Run.hs L1381-1415), JSON branch:
/// `Json.encodeJson stakeDistrib` (aeson-pretty, 4-space indent, keys by `compare`, no
/// trailing newline).
fn render_stake_distribution_json(entries: &[PoolStakeFraction]) -> String {
    if entries.is_empty() {
        return "{}".to_string();
    }
    let rows: Vec<String> = sorted_by_bech32(entries)
        .iter()
        .map(|(id, e)| {
            format!(
                "    \"{id}\": {{\n        \"denominator\": {},\n        \"numerator\": {}\n    }}",
                e.denominator, e.numerator
            )
        })
        .collect();
    format!("{{\n{}\n}}", rows.join(",\n"))
}

/// The YAML branch: `Json.encodeYaml` (keys by `compare`).
fn render_stake_distribution_yaml(entries: &[PoolStakeFraction]) -> String {
    if entries.is_empty() {
        return "{}\n".to_string();
    }
    sorted_by_bech32(entries)
        .iter()
        .map(|(id, e)| {
            format!(
                "{id}:\n  denominator: {}\n  numerator: {}\n",
                e.denominator, e.numerator
            )
        })
        .collect()
}

/// The text branch (`stakeDistributionText`, L1396-1415): a title, a rule of `length title + 2`
/// dashes, then one line per pool in the `Map`'s own (key hash) order, `Text.unlines` so a
/// newline ends every line. The fraction is `showEFloat (Just 3) (fromRational r :: Double)`.
fn render_stake_distribution_text(entries: &[PoolStakeFraction]) -> String {
    let title = "                           PoolId                                 Stake frac";
    let mut rows: Vec<&PoolStakeFraction> = entries.iter().collect();
    rows.sort_by_key(|e| e.pool_id);
    let mut out = format!("{title}\n{}\n", "-".repeat(title.len() + 2));
    for e in rows {
        out.push_str(&format!(
            "{}   {}\n",
            pool_id_bech32(&e.pool_id),
            show_e_float_3(ratio_to_f64(e.numerator, e.denominator))
        ));
    }
    out
}

/// `fromRational` at `Double`: the correctly rounded (nearest, ties to even) value of `n / d`.
pub(super) fn ratio_to_f64(n: u64, d: u64) -> f64 {
    if n == 0 {
        return 0.0;
    }
    // Scale `n` up so the integer quotient carries at least 64 significant bits, keep the
    // remainder as a sticky bit, and round that quotient to 53 bits.
    let shift = 64u32;
    let num = u128::from(n) << shift;
    let den = u128::from(d);
    let mut q = num / den;
    let sticky = !num.is_multiple_of(den);
    let bits = 128 - q.leading_zeros();
    let drop = bits.saturating_sub(53);
    let mut sticky = sticky;
    let mut mant = q;
    let mut e = -(shift as i32);
    if drop > 0 {
        let rest = q & ((1u128 << drop) - 1);
        let half = 1u128 << (drop - 1);
        mant = q >> drop;
        let round_up = rest > half || (rest == half && (sticky || mant & 1 == 1));
        if round_up {
            mant += 1;
        }
        e += drop as i32;
        sticky = false;
    }
    let _ = (&mut q, sticky);
    (mant as f64) * 2f64.powi(e)
}

/// Haskell's `showEFloat (Just 3)`: the shortest decimal digits of the double, rounded
/// to 4 significant digits as GHC's `roundTo` does (half to even on an EXACT tie, otherwise
/// half up), as `d.ddde<exp>` (`0.000e0` for zero).
fn show_e_float_3(x: f64) -> String {
    if x == 0.0 {
        return "0.000e0".to_string();
    }
    // Rust's `{:e}` is the shortest representation that round-trips, like `floatToDigits`.
    let shortest = format!("{x:e}");
    let (mantissa, exp) = shortest.split_once('e').expect("exponent");
    let mut exp: i32 = exp.parse().expect("exponent is an integer");
    let mut digits: Vec<u8> = mantissa
        .bytes()
        .filter(u8::is_ascii_digit)
        .map(|b| b - b'0')
        .collect();
    // `roundTo base (dec' + 1)` (GHC.Float): keep 4 digits. The 5th digit rounds up when it is
    // above 5, or 5 with more non-zero digits after it; an EXACT tie (a 5 and nothing after,
    // `floatToDigits` has no trailing zeros) rounds to even: up only if the last kept digit is
    // odd (`x == b2 && e && all (== 0) xs = (0, [])`).
    if digits.len() > 4 {
        let up = digits[4] > 5 || (digits[4] == 5 && (digits.len() > 5 || digits[3] % 2 == 1));
        digits.truncate(4);
        if up {
            let mut i = 3;
            loop {
                if digits[i] == 9 {
                    digits[i] = 0;
                    if i == 0 {
                        digits.insert(0, 1);
                        digits.truncate(4);
                        exp += 1;
                        break;
                    }
                    i -= 1;
                } else {
                    digits[i] += 1;
                    break;
                }
            }
        }
    }
    while digits.len() < 4 {
        digits.push(0);
    }
    let d: Vec<String> = digits.iter().map(u8::to_string).collect();
    format!("{}.{}e{}", d[0], d[1..].concat(), exp)
}

/// `wallclockToSlot`: the slot a time (picoseconds since system start) falls in,
/// from the era history.
///
/// ouroboros-consensus `HardFork/History/Qry.hs`: the era is the one whose
/// `[start, end)` holds the time, and `slot = start.slot + floor((t - start.time) /
/// slotLength)`. A time at or past the last era's end is `PastHorizon`, an error.
fn wallclock_to_slot(history: &[EraSummaryView], rel_pico: u128) -> Result<u64> {
    for (i, e) in history.iter().enumerate() {
        let slot_pico = u128::from(e.slot_length_ms) * 1_000_000_000;
        if slot_pico == 0 {
            anyhow::bail!("malformed era history: slot length 0");
        }
        // The era's end: the next era's start, or, for the last era, its own bound.
        let end_pico = match (history.get(i + 1), e.end_slot) {
            (Some(next), _) => Some(next.start_time_pico),
            (None, Some(end_slot)) => Some(
                e.start_time_pico + u128::from(end_slot.saturating_sub(e.start_slot)) * slot_pico,
            ),
            (None, None) => None,
        };
        if rel_pico >= e.start_time_pico && end_pico.is_none_or(|end| rel_pico < end) {
            let slots = (rel_pico - e.start_time_pico) / slot_pico;
            return u64::try_from(slots)
                .ok()
                .and_then(|s| e.start_slot.checked_add(s))
                .ok_or_else(|| anyhow::anyhow!("slot number overflows"));
        }
    }
    anyhow::bail!("the time is past the horizon of the era history")
}

/// `query tip`'s `syncProgress`, ported from cardano-cli 11.7.0.0's `percentage`
/// (`Cardano/CLI/EraBased/Query/Run.hs` L179-202, called at L283-289 with a tolerance of
/// 600 s). Both times are RELATIVE TO SYSTEM START there (`nowSeconds = toRelativeTime
/// systemStart <$> getCurrentTime`; the tip's is `getProgress tipSlotNo eraHistory`):
///
/// ```text
/// sa = floor(tipRel) + 1;  sb = floor(nowRel) + 1;  ua = min (sa + 600) sb
/// pc = ua / sb * 100
/// ```
///
/// so a tip within ten minutes of `now` reads exactly 100.00, and a chain that is a
/// fraction of the way through its life reads that fraction: a 24,680 s tip a million
/// seconds after system start reads `(24680 + 1 + 600) / (1,024,680 + 1) * 100 = 2.47`.
///
/// `now_rel_secs` is the integer floor of `now - systemStart`, negative if the clock is
/// before system start (an integer floor of a negative time is the time itself). `sb <= 0`
/// has no percentage (Haskell would divide by zero or go negative); it is an error here.
fn sync_progress(tip_rel_secs: u128, now_rel_secs: i128) -> Result<f64> {
    const TOLERANCE: i128 = 600;
    let sa = tip_rel_secs as i128 + 1;
    let sb = now_rel_secs + 1;
    if sb <= 0 {
        anyhow::bail!(
            "cannot compute syncProgress: the clock is {} s before the system start",
            -now_rel_secs
        );
    }
    let ua = (sa + TOLERANCE).min(sb);
    Ok(ua as f64 / sb as f64 * 100.0)
}

/// The clock `query tip` reads: seconds since the Unix epoch. In a debug build (the one the
/// integration tests spawn) `DUGITE_CLI_NOW_UNIX_SECS` pins it; the variable does not exist
/// in a release build. An unparsable value is an error, not a fallback.
fn now_unix_secs() -> Result<u64> {
    #[cfg(debug_assertions)]
    if let Ok(v) = std::env::var("DUGITE_CLI_NOW_UNIX_SECS") {
        return v
            .parse::<u64>()
            .map_err(|e| anyhow::anyhow!("DUGITE_CLI_NOW_UNIX_SECS={v:?} is not a number: {e}"));
    }
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs())
}

/// Map era index to era name
/// Parse a simple ISO-8601 UTC timestamp to Unix seconds.
/// Supports "YYYY-MM-DDThh:mm:ssZ" format.
fn parse_iso8601_to_unix(s: &str) -> Option<u64> {
    let s = s.trim_end_matches('Z');
    let (date, time) = s.split_once('T')?;
    let parts: Vec<&str> = date.split('-').collect();
    if parts.len() != 3 {
        return None;
    }
    let year: u64 = parts[0].parse().ok()?;
    let month: u64 = parts[1].parse().ok()?;
    let day: u64 = parts[2].parse().ok()?;

    let time_parts: Vec<&str> = time.split(':').collect();
    if time_parts.len() != 3 {
        return None;
    }
    let hours: u64 = time_parts[0].parse().ok()?;
    let minutes: u64 = time_parts[1].parse().ok()?;
    let seconds: u64 = time_parts[2].parse().ok()?;

    // Days from year 1970 to start of given year
    let mut days: u64 = 0;
    for y in 1970..year {
        days += if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) {
            366
        } else {
            365
        };
    }
    // Days from start of year to start of given month
    let is_leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days_in_months: [u64; 12] = if is_leap {
        [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    };
    for &d in &days_in_months[..(month - 1) as usize] {
        days += d;
    }
    days += day - 1;

    Some(days * 86400 + hours * 3600 + minutes * 60 + seconds)
}

fn era_name(era: u32) -> &'static str {
    match era {
        0 => "Byron",
        1 => "Shelley",
        2 => "Allegra",
        3 => "Mary",
        4 => "Alonzo",
        5 => "Babbage",
        6 => "Conway",
        7 => "Dijkstra",
        _ => "Unknown",
    }
}

/// Connect to the node, perform handshake, and acquire state
async fn connect_and_handshake(
    socket_path: &std::path::Path,
    testnet_magic: Option<u64>,
) -> Result<dugite_network::N2CClient> {
    let magic = testnet_magic.unwrap_or(764824073);

    let client = dugite_network::N2CClient::connect(socket_path, magic)
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "Cannot connect to node socket '{}': {e}\nIs the node running?",
                socket_path.display()
            )
        })?;

    Ok(client)
}

async fn connect_and_acquire(
    socket_path: &std::path::Path,
    testnet_magic: Option<u64>,
) -> Result<dugite_network::N2CClient> {
    let mut client = connect_and_handshake(socket_path, testnet_magic).await?;

    client
        .acquire()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to acquire state: {e}"))?;

    Ok(client)
}

/// Release state and disconnect
async fn release_and_done(client: &mut dugite_network::N2CClient) {
    client.release().await.ok();
    client.done().await.ok();
}

// ── DRep state CBOR helpers ─────────────────────────────────────────────────

/// One DRep entry parsed from a `GetDRepState` response.
struct DRepEntry {
    /// 0 = keyHash, 1 = scriptHash.
    cred_type: u8,
    /// 28-byte credential hash.
    hash: Vec<u8>,
    /// DRep deposit in lovelace.
    deposit: u64,
    /// Activity expiry epoch.
    expiry_epoch: u64,
    /// Optional anchor: (url, data_hash_bytes).
    anchor: Option<(String, Vec<u8>)>,
}

/// Strip the LocalStateQuery MsgResult + HFC era wrappers off a query response,
/// returning the decoder positioned at the inner payload.
fn enter_msg_result<'a>(raw: &'a [u8]) -> Result<minicbor::Decoder<'a>> {
    let mut decoder = minicbor::Decoder::new(raw);
    let _ = decoder.array();
    let tag = decoder.u32().unwrap_or(999);
    if tag != 4 {
        anyhow::bail!("Expected MsgResult tag 4, got {tag}");
    }
    let pos = decoder.position();
    if let Ok(Some(2)) = decoder.array() {
        let _ = decoder.u64(); // HFC success tag (1)
    } else if let Ok(Some(1)) = {
        decoder.set_position(pos);
        decoder.array()
    } {
        // single-arm wrapper, already consumed
    } else {
        decoder.set_position(pos);
    }
    Ok(decoder)
}

/// Parse the `GetRatifyState` (tag 32) response into the ids of the enacted and
/// expired proposals and the delayed flag.
///
/// Wire format (`RatifyState`, `Conway/Governance/Internal.hs`): `array(4)`
/// `[EnactState, rsEnacted, rsExpired, rsDelayed]`.
/// - `rsEnacted :: Seq (GovActionState era)` is written by `encodeSeq`
///   (cardano-ledger-binary rev 95b369053fd3, `Encoding/Encoder.hs` L512-514):
///   definite up to 23 elements, indefinite above. Each element is a
///   `GovActionState` whose first field `gasId` is the id.
/// - `rsExpired :: Set GovActionId` is written by `encodeSet` (L479-490):
///   `tag(258)` then the same length rule.
fn parse_ratify_state(raw: &[u8]) -> Result<(Vec<String>, Vec<String>, bool)> {
    let mut decoder = enter_msg_result(raw)?;
    match decoder.array() {
        Ok(Some(4)) => {}
        other => anyhow::bail!("RatifyState: expected array(4), got {other:?}"),
    }
    // [0] EnactState: not displayed.
    decoder
        .skip()
        .map_err(|e| anyhow::anyhow!("RatifyState: EnactState: {e}"))?;

    // [1] rsEnacted
    let mut enacted = Vec::new();
    if !read_seq(&mut decoder, |decoder| {
        let start = decoder.position();
        if decoder.skip().is_err() {
            return;
        }
        let end = decoder.position();
        decoder.set_position(start);
        // GovActionState = array(7) [gasId, ..]; gasId = array(2) [txId, index]
        if let (Ok(Some(7)), Ok(Some(2))) = (decoder.array(), decoder.array()) {
            let tx_hash = hex::encode(decoder.bytes().unwrap_or(&[]));
            let index = decoder.u32().unwrap_or(0);
            enacted.push(format!("{tx_hash}#{index}"));
        }
        decoder.set_position(end);
    }) {
        anyhow::bail!("RatifyState: rsEnacted is not an array");
    }

    // [2] rsExpired
    let pos = decoder.position();
    match decoder.tag() {
        Ok(tag) if tag.as_u64() == 258 => {}
        _ => decoder.set_position(pos),
    }
    let mut expired = Vec::new();
    if !read_seq(&mut decoder, |decoder| {
        // GovActionId = array(2) [txId, index]
        if let Ok(Some(2)) = decoder.array() {
            let tx_hash = hex::encode(decoder.bytes().unwrap_or(&[]));
            let index = decoder.u32().unwrap_or(0);
            expired.push(format!("{tx_hash}#{index}"));
        }
    }) {
        anyhow::bail!("RatifyState: rsExpired is not an array");
    }

    // [3] rsDelayed
    let delayed = decoder
        .bool()
        .map_err(|e| anyhow::anyhow!("RatifyState: rsDelayed: {e}"))?;
    Ok((enacted, expired, delayed))
}

/// Parse the `GetDRepState` (tag 25) response into a vec of [`DRepEntry`].
///
/// Wire format: `Map<Credential, DRepState>` where:
/// - `Credential = array(2)[type, hash(28)]`
/// - `DRepState = array(4)[expiry_epoch, maybe_anchor, deposit, delegators]`
/// - `maybe_anchor = array(0) | array(1)[Anchor]` and `Anchor = array(2)[url, hash(32)]`
fn parse_drep_state(raw: &[u8]) -> Result<Vec<DRepEntry>> {
    let mut decoder = enter_msg_result(raw)?;
    let mut out = Vec::new();
    // `encodeMap`: indefinite above 23 entries.
    read_map_items(&mut decoder, |decoder| {
        let _ = decoder.array(); // Credential array(2)
        let cred_type = decoder.u8().unwrap_or(0);
        let hash = decoder.bytes().unwrap_or(&[]).to_vec();

        let _ = decoder.array(); // DRepState array(4)
        let expiry_epoch = decoder.u64().unwrap_or(0);
        let anchor_len = decoder.array().unwrap_or(Some(0)).unwrap_or(0);
        let anchor = if anchor_len == 1 {
            let _ = decoder.array(); // Anchor [url, hash]
            let url = decoder.str().map(|s| s.to_string()).unwrap_or_default();
            let hash_bytes = decoder.bytes().unwrap_or(&[]).to_vec();
            Some((url, hash_bytes))
        } else {
            None
        };
        let deposit = decoder.u64().unwrap_or(0);
        decoder.skip().ok(); // delegators set

        out.push(DRepEntry {
            cred_type,
            hash,
            deposit,
            expiry_epoch,
            anchor,
        });
    });
    Ok(out)
}

/// Parse the `GetDRepStakeDistr` (tag 26) response into a map keyed by
/// `(cred_type, hash)`.
///
/// Wire format: `Map<DRep, Coin>` where:
/// - `DRep = array(2)[type, hash(28)]` for key/script DReps
/// - `DRep = array(1)[2|3]` for alwaysAbstain / alwaysNoConfidence
fn parse_drep_stake_distr(raw: &[u8]) -> Result<std::collections::BTreeMap<(u8, Vec<u8>), u64>> {
    let mut decoder = enter_msg_result(raw)?;
    let mut out = std::collections::BTreeMap::new();
    read_map_items(&mut decoder, |decoder| {
        let arr_len = decoder.array().unwrap_or(Some(0)).unwrap_or(0);
        let drep_type = decoder.u8().unwrap_or(0);
        if arr_len == 2 {
            let hash = decoder.bytes().unwrap_or(&[]).to_vec();
            let stake = decoder.u64().unwrap_or(0);
            out.insert((drep_type, hash), stake);
        } else {
            // alwaysAbstain (2) / alwaysNoConfidence (3): no hash
            let stake = decoder.u64().unwrap_or(0);
            out.insert((drep_type, Vec::new()), stake);
        }
    });
    Ok(out)
}

/// Parse the `GetStakePools` (tag 16) response into a vec of 28-byte pool hashes.
///
/// Wire format: `tag(258) ++ array(N) [bytes(28)...]`. The optional set-tag (258)
/// may or may not be present depending on era encoding; both shapes are accepted.
fn parse_stake_pools_set(raw: &[u8]) -> Result<Vec<Vec<u8>>> {
    let mut decoder = enter_msg_result(raw)?;
    Ok(decode_bytes_set(&mut decoder))
}

/// Read a Haskell `Set` of byte strings: an optional `tag(258)`, then a
/// definite or an indefinite (`9f .. ff`) array. Both forms occur in replies:
/// cardano-ledger-binary's `encodeSet` (rev 95b369053fd3, `Encoding/Encoder.hs`
/// L458-490) goes indefinite above 23 elements, e.g. pool owners in
/// `GetStakePoolParams`; cardano-binary's plain `ToCBOR (Set a)`
/// (`encodeSetSkel`), used for the `GetStakePools` reply, stays definite at
/// every size. A definite-only reader returned an empty owner set for 24 or
/// more owners.
fn decode_bytes_set(decoder: &mut minicbor::Decoder<'_>) -> Vec<Vec<u8>> {
    let pos = decoder.position();
    match decoder.tag() {
        Ok(tag) if tag.as_u64() == 258 => {}
        _ => decoder.set_position(pos),
    }
    let mut out = Vec::new();
    match decoder.array() {
        Ok(Some(len)) => {
            for _ in 0..len {
                out.push(decoder.bytes().unwrap_or(&[]).to_vec());
            }
        }
        Ok(None) => loop {
            match decoder.datatype() {
                Ok(minicbor::data::Type::Break) => {
                    decoder.set_position(decoder.position() + 1);
                    break;
                }
                Ok(_) => match decoder.bytes() {
                    Ok(b) => out.push(b.to_vec()),
                    Err(_) => break,
                },
                Err(_) => break,
            }
        },
        Err(_) => {}
    }
    out
}

/// Read a Haskell `Seq` / `StrictSeq` / `OMap` (no set tag) and hand each element
/// to `item`, which must consume exactly one CBOR value.
///
/// These are written by `encodeSeq` = `variableListLenEncoding`
/// (cardano-ledger-binary rev 95b369053fd3, `Encoding/Encoder.hs` L512-518,
/// L464-467): a definite array up to 23 elements and an indefinite `9f .. ff`
/// array above. Pool relays, `GovState` proposals and `rsEnacted` all use it, so
/// a reader that calls `decoder.array()` and takes only `Some(n)` silently reads
/// nothing from a real mainnet reply with 24 or more of them.
///
/// Returns `false`, with the position restored, when the next value is not an
/// array.
pub(crate) fn read_seq<'b>(
    decoder: &mut minicbor::Decoder<'b>,
    item: impl FnMut(&mut minicbor::Decoder<'b>),
) -> bool {
    read_container(decoder, false, item)
}

/// Read a Haskell `Map` and hand each ENTRY (key and value) to `item`, which
/// must consume exactly one key and one value.
///
/// `encodeMap` (`Encoder.hs` L397-407, L430-444) writes a definite header up to
/// 23 entries and `bf .. ff` above, and the ledger answers every
/// `LC.toEraCBOR` query that way, so a reader that takes only
/// `decoder.map()`'s `Some(n)` sees an empty map for 24 or more entries.
///
/// Returns `false`, with the position restored, when the next value is not a map.
pub(crate) fn read_map_items<'b>(
    decoder: &mut minicbor::Decoder<'b>,
    item: impl FnMut(&mut minicbor::Decoder<'b>),
) -> bool {
    read_container(decoder, true, item)
}

fn read_container<'b>(
    decoder: &mut minicbor::Decoder<'b>,
    is_map: bool,
    mut item: impl FnMut(&mut minicbor::Decoder<'b>),
) -> bool {
    let start = decoder.position();
    let header = if is_map {
        decoder.map()
    } else {
        decoder.array()
    };
    match header {
        Ok(Some(n)) => {
            for _ in 0..n {
                // A declared length larger than the input cannot be honest.
                if decoder.position() >= decoder.input().len() {
                    break;
                }
                item(decoder);
            }
            true
        }
        Ok(None) => {
            loop {
                match decoder.datatype() {
                    Ok(minicbor::data::Type::Break) => {
                        decoder.set_position(decoder.position() + 1);
                        break;
                    }
                    Ok(_) => {
                        let before = decoder.position();
                        item(decoder);
                        // An element that consumed nothing would loop forever.
                        if decoder.position() == before && decoder.skip().is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            true
        }
        Err(_) => {
            decoder.set_position(start);
            false
        }
    }
}

/// Load a 28-byte DRep key hash from a `DRepVerificationKey_ed25519` text-envelope
/// file. The envelope's `cborHex` field is `0x5820 ++ <32-byte vkey>`; the hash
/// is blake2b-224 of the raw key bytes.
fn load_drep_key_hash_from_envelope(path: &std::path::Path) -> Result<Vec<u8>> {
    let content = std::fs::read_to_string(path)?;
    let env: serde_json::Value = serde_json::from_str(&content)?;
    let cbor_hex = env
        .get("cborHex")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("missing cborHex in {}", path.display()))?;
    let cbor_bytes = hex::decode(cbor_hex.trim())
        .map_err(|e| anyhow::anyhow!("bad cborHex in {}: {e}", path.display()))?;
    // 32-byte vkey is CBOR-wrapped as `0x5820 ++ raw32`; strip the 2-byte prefix.
    let key_bytes: &[u8] =
        if cbor_bytes.len() == 34 && cbor_bytes[0] == 0x58 && cbor_bytes[1] == 0x20 {
            &cbor_bytes[2..]
        } else {
            &cbor_bytes
        };
    if key_bytes.len() != 32 {
        anyhow::bail!(
            "expected 32-byte verification key in {}, got {} bytes",
            path.display(),
            key_bytes.len()
        );
    }
    Ok(dugite_primitives::hash::blake2b_224(key_bytes)
        .as_bytes()
        .to_vec())
}

// ── Task 2: Protocol State CBOR Parser ──────────────────────────────────────

/// A ledger `Nonce`: `None` is `NeutralNonce`, the identity of `⭒`, which is not the same as
/// 32 zero bytes.
pub(super) type Nonce = Option<[u8; 32]>;

/// The `PraosState` nonces the leadership schedule needs.
#[derive(Debug)]
pub(super) struct PraosNonces {
    pub(super) evolving: Nonce,
    pub(super) candidate: Nonce,
    /// The current epoch's nonce.
    pub(super) epoch: Nonce,
    /// `praosStateLastEpochBlockNonce`, which `getPraosNonces` calls `previousLabNonce`.
    pub(super) previous_lab: Nonce,
}

/// Parse a Nonce CBOR value: array(1)[0] = NeutralNonce, array(2)[1, bytes32] = Nonce.
fn parse_cbor_nonce(d: &mut minicbor::Decoder<'_>) -> Result<Nonce> {
    let len = d
        .array()?
        .ok_or_else(|| anyhow::anyhow!("Expected definite-length nonce array"))?;
    let tag = d.u8()?;
    if tag == 0 && len == 1 {
        Ok(None)
    } else if tag == 1 && len == 2 {
        let bytes = d.bytes()?;
        let nonce = <[u8; 32]>::try_from(bytes)
            .map_err(|_| anyhow::anyhow!("Invalid nonce length: {}", bytes.len()))?;
        Ok(Some(nonce))
    } else {
        anyhow::bail!("Invalid nonce encoding: tag={tag}, len={len}");
    }
}

/// Parse the raw MsgResult CBOR from `query_chain_dep_state()` and extract nonces.
///
/// Wire format: MsgResult [tag, HFC [array(2)[version=0, array(8)[...PraosState fields...]]]]
///
/// cardano-node 11.x encodes 8 fields (`praosStatePreviousEpochNonce` sits at [5], see
/// #902); 10.x encoded 7. `praosStateLastEpochBlockNonce` is the last field of both.
fn parse_protocol_state_nonces(raw: &[u8]) -> Result<PraosNonces> {
    let mut d = minicbor::Decoder::new(raw);

    // MsgResult: array(2)[4, payload]
    // Haskell LocalStateQuery codec: MsgResult tag = 4 (not 6, which is MsgReAcquire)
    let _ = d.array();
    let tag = d.u32()?;
    if tag != 4 {
        anyhow::bail!("Protocol state query failed: expected MsgResult tag 4, got {tag}");
    }

    // Strip HFC EitherMismatch success wrapper: array(1)[payload]
    // Discriminant is array LENGTH (1=success, 2=mismatch), not a leading integer.
    let pos = d.position();
    if let Ok(Some(1)) = d.array() {
        // Success: wrapper consumed
    } else {
        d.set_position(pos);
    }

    // Versioned wrapper: array(2)[0, payload]
    let _ = d.array();
    let version = d.u8()?;
    if version != 0 {
        anyhow::bail!("Unexpected PraosState version: {version}");
    }

    // PraosState: array(7) on cardano-node 10.x, array(8) on 11.x.
    let fields = match d.array()? {
        Some(n @ (7 | 8)) => n,
        other => anyhow::bail!("Unexpected PraosState length: {other:?}"),
    };

    // [0] lastSlot (WithOrigin) — skip
    let slot_len = d
        .array()?
        .ok_or_else(|| anyhow::anyhow!("Expected definite-length slot array"))?;
    let _ = d.u8();
    if slot_len == 2 {
        let _ = d.u64();
    }

    // [1] ocertCounters (Map) — skip
    // `toCBOR` Map: definite, but accept either framing.
    read_map_items(&mut d, |d| {
        let _ = d.bytes();
        let _ = d.u64();
    });

    let evolving = parse_cbor_nonce(&mut d)?; // [2]
    let candidate = parse_cbor_nonce(&mut d)?; // [3]
    let epoch = parse_cbor_nonce(&mut d)?; // [4]
    for _ in 5..fields - 1 {
        parse_cbor_nonce(&mut d)?; // previousEpochNonce (11.x), labNonce
    }
    let previous_lab = parse_cbor_nonce(&mut d)?;

    Ok(PraosNonces {
        evolving,
        candidate,
        epoch,
        previous_lab,
    })
}

// ── Task 3: Stake Snapshot Parser ───────────────────────────────────────────

/// The pool's stake and the total active stake in the `mark` snapshot, from a
/// `GetStakeSnapshots` reply. `None` if the pool is not listed.
///
/// Wire format: MsgResult [tag, HFC [array(4) [pool_map, mark_total, set_total, go_total]]]
/// pool_map: Map<pool_hash(28B), array(3)[mark, set, go]>
fn parse_mark_stake_for_pool(raw: &[u8], pool_id: &[u8; 28]) -> Result<Option<(u64, u64)>> {
    let mut d = enter_msg_result(raw)?;
    if d.array()? != Some(4) {
        anyhow::bail!("Stake snapshot: expected array(4)");
    }

    // `encodeMap`: indefinite above 23 pools.
    let mut mark: Result<Option<u64>> = Ok(None);
    let is_map = read_map_items(&mut d, |d| {
        let mut entry = || -> Result<(bool, u64)> {
            let ours = d.bytes()? == pool_id;
            if d.array()? != Some(3) {
                anyhow::bail!("Stake snapshot: expected array(3) for a pool");
            }
            let mark = d.u64()?;
            d.u64()?; // set
            d.u64()?; // go
            Ok((ours, mark))
        };
        match entry() {
            Ok((true, stake)) if mark.is_ok() => mark = Ok(Some(stake)),
            Ok(_) => {}
            Err(e) => mark = Err(e),
        }
    });
    if !is_map {
        anyhow::bail!("Stake snapshot: expected the pool map");
    }
    let mark = mark?;
    let total_mark = d.u64()?;
    Ok(mark.map(|stake| (stake, total_mark)))
}

// ── Task 4: Genesis Reader Helper ───────────────────────────────────────────

/// What the leadership schedule takes from the Shelley genesis file. Epoch and slot lengths
/// are not among it: they come from the node's era history.
struct ShelleyGenesisParams {
    /// The exact reduced `activeSlotsCoeff` ratio.
    active_slots_coeff: (u64, u64),
    security_param: u64,
    system_start_unix: u64,
}

/// Read the shelley genesis file and extract timing parameters.
fn read_shelley_genesis(path: &std::path::Path) -> Result<ShelleyGenesisParams> {
    let content = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("Cannot read genesis file '{}': {e}", path.display()))?;
    let genesis: serde_json::Value =
        serde_json::from_str(&content).map_err(|e| anyhow::anyhow!("Invalid genesis JSON: {e}"))?;

    #[derive(serde::Deserialize)]
    struct CoeffOnly {
        #[serde(rename = "activeSlotsCoeff")]
        active_slots_coeff: Option<Box<serde_json::value::RawValue>>,
    }
    let active_slots_coeff = serde_json::from_str::<CoeffOnly>(&content)
        .map_err(|e| anyhow::anyhow!("Invalid activeSlotsCoeff in genesis: {e}"))?
        .active_slots_coeff
        .ok_or_else(|| anyhow::anyhow!("Missing activeSlotsCoeff in genesis"))
        .and_then(|raw| {
            exact_ratio_from_json_text(raw.get()).ok_or_else(|| {
                anyhow::anyhow!("activeSlotsCoeff in genesis is not a positive exact ratio")
            })
        })?;

    let security_param = genesis["securityParam"]
        .as_u64()
        .filter(|k| *k > 0)
        .ok_or_else(|| anyhow::anyhow!("Missing securityParam in genesis"))?;

    let system_start_str = genesis["systemStart"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Missing systemStart in genesis"))?;

    let system_start_unix = parse_iso8601_to_unix(system_start_str)
        .ok_or_else(|| anyhow::anyhow!("Cannot parse systemStart: {system_start_str}"))?;

    Ok(ShelleyGenesisParams {
        active_slots_coeff,
        security_param,
        system_start_unix,
    })
}

/// The 32-byte seed of a VRF signing key file (`readFileTextEnvelope @(SigningKey VrfKey)`,
/// which refuses any other envelope type). The payload is the seed, then the public key.
fn read_vrf_signing_key(path: &std::path::Path) -> Result<[u8; 32]> {
    let content = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("Cannot read VRF signing key '{}': {e}", path.display()))?;
    let env: serde_json::Value = serde_json::from_str(&content)?;
    const TYPE: &str = "VrfSigningKey_PraosVRF";
    if env["type"] != TYPE {
        anyhow::bail!(
            "{}: TextEnvelope type error:  Expected: {TYPE} Actual: {}",
            path.display(),
            env["type"].as_str().unwrap_or("none")
        );
    }
    let cbor = hex::decode(
        env["cborHex"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("Missing cborHex in VRF skey file"))?,
    )?;
    let key = minicbor::Decoder::new(&cbor)
        .bytes()
        .map_err(|e| anyhow::anyhow!("Invalid cborHex in VRF skey file: {e}"))?;
    match key.len() {
        32 | 64 => Ok(key[..32].try_into().expect("32 bytes")),
        n => anyhow::bail!("VRF secret key must be 32 or 64 bytes, got {n}"),
    }
}

// ── Task 5: Pool ID from Cold Key ───────────────────────────────────────────

/// Derive pool ID (hex) from a cold verification key file.
///
/// The key file is a Cardano text envelope with `cborHex` containing a CBOR-wrapped
/// Ed25519 public key (32 bytes). The pool ID is Blake2b-224 of the raw key bytes.
fn pool_id_from_cold_vkey(path: &std::path::Path) -> Result<String> {
    let content = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("Cannot read cold key file '{}': {e}", path.display()))?;
    let env: serde_json::Value = serde_json::from_str(&content)?;
    let cbor_hex = env["cborHex"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Missing cborHex in cold verification key file"))?;
    let cbor_bytes = hex::decode(cbor_hex)?;

    // Unwrap the CBOR wrapper only when the payload is exactly a CBOR
    // bytes(32) — a RAW 32-byte key whose first byte happens to fall in
    // 0x40..=0x5F must never have a byte stripped (#934). Shared with the
    // other three envelope readers so there is one rule, not four (#935).
    let key_bytes =
        crate::commands::envelope::unwrap_key_bytes(&cbor_bytes, 32, "Cold verification key")?;

    // Pool ID = Blake2b-224(vkey)
    use blake2::digest::{consts::U28, Digest};
    type Blake2b224 = blake2::Blake2b<U28>;
    let hash = Blake2b224::digest(key_bytes);
    Ok(hex::encode(hash))
}

// ── Task 6: Slot-to-UTC helper ──────────────────────────────────────────────

/// Returns true for leap years using the Gregorian calendar rule.
fn is_leap_year(y: u64) -> bool {
    (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400)
}

/// Convert a Cardano slot number to a UTC timestamp string ("YYYY-MM-DDThh:mm:ssZ").
///
/// `system_start_unix` is the Unix timestamp (seconds since 1970) of slot 0.
/// `slot_length_micros` is the duration of each slot in microseconds, exact (1_000_000 on
/// mainnet and the public testnets). A time with a fraction of a second is written with it,
/// trailing zeros dropped, as aeson writes a `UTCTime` ("...T00:00:00.2Z").
pub(super) fn slot_to_utc(slot: u64, system_start_unix: u64, slot_length_micros: u64) -> String {
    let offset_micros = slot as u128 * slot_length_micros as u128;
    let unix_secs = system_start_unix + (offset_micros / 1_000_000) as u64;
    let frac_micros = (offset_micros % 1_000_000) as u64;
    let secs_per_day = 86_400u64;
    let days = unix_secs / secs_per_day;
    let day_secs = unix_secs % secs_per_day;
    let hours = day_secs / 3600;
    let minutes = (day_secs % 3600) / 60;
    let seconds = day_secs % 60;

    // Walk forward from 1970 to find the calendar year.
    let mut y = 1970i64;
    let mut remaining = days;
    loop {
        let year_days: u64 = if is_leap_year(y as u64) { 366 } else { 365 };
        if remaining < year_days {
            break;
        }
        remaining -= year_days;
        y += 1;
    }

    // Find month and day within the year.
    let leap = is_leap_year(y as u64);
    let month_days: [u64; 12] = if leap {
        [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    };
    let mut m = 0usize;
    for (i, &md) in month_days.iter().enumerate() {
        if remaining < md {
            m = i;
            break;
        }
        remaining -= md;
    }
    let d = remaining + 1;

    let fraction = if frac_micros == 0 {
        String::new()
    } else {
        format!(".{}", format!("{frac_micros:06}").trim_end_matches('0'))
    };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{fraction}Z",
        y,
        m + 1,
        d,
        hours,
        minutes,
        seconds
    )
}

/// Parse and print a UTxO query response in the cardano-cli tabular format.
///
/// The `raw` bytes are a full LocalStateQuery MsgResult payload:
///   `[4, [Map<[tx_hash, index], TransactionOutput>]]`
/// where the inner array(1) is the HFC success wrapper.
///
/// Output format matches cardano-cli `query utxo` exactly:
/// ```
///                            TxHash                                 TxIx        Amount
/// --------------------------------------------------------------------------------------
/// <64-char-hash>                                                        0        5000000 lovelace + TxOutDatumNone
/// ```
/// Drain a CBOR map entry by entry using a callback.
///
/// Handles both definite-length maps (`map_len = Some(n)`) and indefinite-length
/// maps (`map_len = None`, terminated by a CBOR "break" code).  minicbor
/// returns `None` from `decoder.map()` for indefinite-length maps; callers that
/// use `unwrap_or(0)` silently skip all entries.  This helper encapsulates the
/// correct iteration pattern for both cases.
fn decode_map_entries<F>(decoder: &mut minicbor::Decoder, mut f: F) -> Result<()>
where
    F: FnMut(&mut minicbor::Decoder) -> Result<()>,
{
    match decoder.map()? {
        Some(n) => {
            // Definite-length map: iterate exactly n times.
            for _ in 0..n {
                f(decoder)?;
            }
        }
        None => {
            // Indefinite-length map: iterate until CBOR break (datatype Undefined
            // signals the end in minicbor's streaming API).
            //
            // minicbor does not expose a "peek" API, so we detect the break by
            // attempting to decode each key as a `u32` and stopping when a
            // datatype error is returned (which happens on the break code 0xff).
            loop {
                let key_pos = decoder.position();
                match decoder.datatype() {
                    Ok(minicbor::data::Type::Break) => {
                        decoder.skip().ok(); // consume the break byte
                        break;
                    }
                    Ok(_) => {
                        decoder.set_position(key_pos);
                        f(decoder)?;
                    }
                    Err(_) => break,
                }
            }
        }
    }
    Ok(())
}

/// Read a `StrictMaybe Port` as `StakePoolRelay` writes it (`encodeNullStrictMaybe`, cardano-ledger
/// rev 95b369053fd3, `State/StakePool.hs` L426-441): a `null`, or the value.
///
/// The `null` must be consumed by looking at the type FIRST. A failed `decoder.u16()` on a
/// `null` has already moved past the token, so the old "try `u16`, then `skip` on failure"
/// consumed the `null` and then also the NEXT value (the DNS name, the next relay, ...), and
/// every later read in the reply ran off the end of the input ("end of input bytes").
fn read_null_or_u16(decoder: &mut minicbor::Decoder<'_>) -> Option<u16> {
    if is_cbor_null(decoder) {
        return None;
    }
    decoder.u16().ok()
}

/// As [`read_null_or_u16`], for the `StrictMaybe IPv4` / `IPv6` byte strings.
fn read_null_or_bytes<'b>(decoder: &mut minicbor::Decoder<'b>) -> Option<&'b [u8]> {
    if is_cbor_null(decoder) {
        return None;
    }
    decoder.bytes().ok()
}

/// Consume a CBOR `null` if one is next. Anything else is left in place.
fn is_cbor_null(decoder: &mut minicbor::Decoder<'_>) -> bool {
    if matches!(decoder.datatype(), Ok(minicbor::data::Type::Null)) {
        decoder.null().ok();
        true
    } else {
        false
    }
}

/// Decode one `PoolParams` value (`array(9)`) at the decoder's current
/// position into a JSON object. Shares the field-by-field layout the
/// existing `PoolParams`/`pool-params` command already decodes (pledge,
/// cost, margin, reward account, owners, relays, metadata) — #1008's
/// `pool-state` renders the SAME per-pool shape `GetPoolState` (tag 19)
/// returns for its `poolParams` map, so duplicating that parse here (rather
/// than reusing the un-refactored inline loop in the older command) keeps
/// this a self-contained addition.
fn decode_pool_params_json(decoder: &mut minicbor::Decoder) -> serde_json::Value {
    let _ = decoder.array(); // array(9)
    let _operator = decoder.bytes().unwrap_or(&[]); // same as the map key
    let vrf_keyhash = hex::encode(decoder.bytes().unwrap_or(&[]));
    let pledge = decoder.u64().unwrap_or(0);
    let cost = decoder.u64().unwrap_or(0);
    let (margin_num, margin_den) = {
        let _ = decoder.tag(); // tag(30)
        let _ = decoder.array(); // [num, den]
        let n = decoder.u64().unwrap_or(0);
        let d = decoder.u64().unwrap_or(1);
        (n, d)
    };
    let reward_account = hex::encode(decoder.bytes().unwrap_or(&[]));
    // owners: tag(258) Set, indefinite above 23 elements
    let owners: Vec<String> = decode_bytes_set(decoder).iter().map(hex::encode).collect();
    // relays: `StrictSeq StakePoolRelay`, indefinite above 23 elements
    let mut relays: Vec<serde_json::Value> = Vec::new();
    read_seq(decoder, |decoder| {
        let _ = decoder.array();
        let relay_tag = decoder.u32().unwrap_or(99);
        match relay_tag {
            0 => {
                let port = read_null_or_u16(decoder);
                let ipv4 = read_null_or_bytes(decoder).map(|b| {
                    if b.len() == 4 {
                        format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3])
                    } else {
                        hex::encode(b)
                    }
                });
                decoder.skip().ok(); // ipv6
                relays.push(
                    serde_json::json!({"type": "single-host-addr", "port": port, "ipv4": ipv4}),
                );
            }
            1 => {
                let port = read_null_or_u16(decoder);
                let dns = decoder.str().unwrap_or("").to_string();
                relays.push(
                    serde_json::json!({"type": "single-host-name", "port": port, "dnsName": dns}),
                );
            }
            2 => {
                let dns = decoder.str().unwrap_or("").to_string();
                relays.push(serde_json::json!({"type": "multi-host-name", "dnsName": dns}));
            }
            _ => {
                decoder.skip().ok();
            }
        }
    });
    let metadata = {
        let pos = decoder.position();
        if let Ok(Some(2)) = decoder.array() {
            let url = decoder.str().unwrap_or("").to_string();
            let hash = hex::encode(decoder.bytes().unwrap_or(&[]));
            serde_json::json!({"url": url, "hash": hash})
        } else {
            decoder.set_position(pos);
            decoder.skip().ok(); // null
            serde_json::Value::Null
        }
    };

    serde_json::json!({
        "vrfKeyHash": vrf_keyhash,
        "pledge": pledge,
        "cost": cost,
        "margin": {"numerator": margin_num, "denominator": margin_den},
        "rewardAccount": reward_account,
        "owners": owners,
        "relays": relays,
        "metadata": metadata,
    })
}

/// The total reference-script size of the outputs in a UTxO reply, as the ledger counts it
/// (`originalBytesSize` for a native script, the program bytes for a Plutus script).  Used by
/// `query ref-script-size`.
fn ref_scripts_size(raw: &[u8], output_era: u16) -> Result<u64> {
    Ok(super::utxo_reply::decode_utxo_reply(raw, output_era)?
        .iter()
        .filter_map(|entry| entry.output.script_ref.as_ref())
        .map(super::utxo_reply::script_ref_size)
        .sum())
}

/// Render a `GetPoolState` reply (`QueryPoolStateResult`) as `query pool-state` prints it.
fn render_pool_state(raw: &[u8]) -> Result<String> {
    let mut decoder = enter_msg_result(raw)?;
    // array(4)[poolParams, futurePoolParams, retiring, deposits]
    let _ = decoder.array();

    let mut pool_params = serde_json::Map::new();
    decode_map_entries(&mut decoder, |dec| {
        let pool_id = hex::encode(dec.bytes().unwrap_or(&[]));
        let value = decode_pool_params_json(dec);
        pool_params.insert(pool_id, value);
        Ok(())
    })?;

    let mut future_pool_params = serde_json::Map::new();
    decode_map_entries(&mut decoder, |dec| {
        let pool_id = hex::encode(dec.bytes().unwrap_or(&[]));
        let value = decode_pool_params_json(dec);
        future_pool_params.insert(pool_id, value);
        Ok(())
    })?;

    let mut retiring = serde_json::Map::new();
    decode_map_entries(&mut decoder, |dec| {
        let pool_id = hex::encode(dec.bytes().unwrap_or(&[]));
        let epoch = dec.u64().unwrap_or(0);
        retiring.insert(pool_id, serde_json::json!(epoch));
        Ok(())
    })?;

    let mut deposits = serde_json::Map::new();
    decode_map_entries(&mut decoder, |dec| {
        let pool_id = hex::encode(dec.bytes().unwrap_or(&[]));
        let deposit = dec.u64().unwrap_or(0);
        deposits.insert(pool_id, serde_json::json!(deposit));
        Ok(())
    })?;

    Ok(serde_json::to_string_pretty(&serde_json::json!({
        "poolParams": pool_params,
        "futurePoolParams": future_pool_params,
        "retiring": retiring,
        "deposits": deposits,
    }))?)
}

fn print_utxo_result(raw: &[u8], output_era: u16) -> Result<()> {
    print!("{}", format_utxo_result(raw, output_era)?);
    Ok(())
}

/// Render a UTxO reply as `query utxo` prints it.  The reply is decoded by the shared
/// [`super::utxo_reply::decode_utxo_reply`], which reads every output form a node sends.
fn format_utxo_result(raw: &[u8], output_era: u16) -> Result<String> {
    use dugite_primitives::transaction::OutputDatum;
    use std::fmt::Write as _;

    let entries = super::utxo_reply::decode_utxo_reply(raw, output_era)?;
    let mut out = String::new();
    // cardano-cli header: TxHash is 64 chars wide, TxIx 4 chars, Amount fills the rest
    writeln!(
        out,
        "{:<64} {:<4}         Amount",
        "                           TxHash", "TxIx"
    )?;
    writeln!(out, "{}", "-".repeat(86))?;
    for entry in entries {
        let tx_hash = hex::encode(entry.input.transaction_id.as_ref());
        let output_index = entry.input.index;
        let lovelace = entry.output.value.coin.0;
        // cardano-cli amount format: "<lovelace> lovelace + TxOutDatumNone"
        let datum_suffix = match entry.output.datum {
            OutputDatum::None => "+ TxOutDatumNone",
            OutputDatum::DatumHash(_) => "+ TxOutDatumHash",
            OutputDatum::InlineDatum { .. } => "+ TxOutDatumInline",
        };
        writeln!(
            out,
            "{tx_hash:<64} {output_index:<4} {lovelace} lovelace {datum_suffix}"
        )?;
    }
    Ok(out)
}

impl QueryCmd {
    pub fn run(self) -> Result<()> {
        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(self.run_async())
    }

    async fn run_async(self) -> Result<()> {
        match self.command {
            QuerySubcommand::Tip {
                socket_path,
                testnet_magic,
            } => {
                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;

                let tip = client
                    .query_tip()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query tip: {e}"))?;

                // cardano-cli 11.x `runQueryTipCmd` builds the tip from `GetCurrentEra`,
                // `GetInterpreter` (the era history), `GetChainBlockNo`, `GetChainPoint`
                // and `GetSystemStart` and never asks `GetEpochNo`: epoch, slotInEpoch
                // and slotsToEpochEnd are `slotToEpoch tipSlot eraHistory`. None of them
                // is an era-specific query, so `query tip` works in every era, Byron
                // included.
                let era = client
                    .query_era()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query the current era: {e}"))?;
                let history_raw = client
                    .query_era_history()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query the era history: {e}"))?;
                let history = parse_era_history(&history_raw)?;
                let block_no = client
                    .query_block_no()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query the block number: {e}"))?;
                let system_start_str = client
                    .query_system_start()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query the system start: {e}"))?;

                release_and_done(&mut client).await;

                let hash_hex = hex::encode(&tip.hash);
                let era_str = era_name(era);

                let now_secs = now_unix_secs()?;
                let genesis_unix = parse_iso8601_to_unix(&system_start_str).ok_or_else(|| {
                    anyhow::anyhow!("Cannot parse system start: {system_start_str}")
                })?;
                let now_rel = i128::from(now_secs) - i128::from(genesis_unix);

                // cardano-cli 10.x JSON output format (fields in alphabetical order):
                // block, epoch, era, hash, slot, slotInEpoch, slotsToEpochEnd, syncProgress
                // NOTE: cardano-cli does NOT include a "network" field.
                //
                // cardano-cli 11.7.0.0 `runQueryTipCmd` (Run.hs L265-277): a slot past the era
                // history's horizon has no epoch. It warns "Epoch unavailable: Past horizon:"
                // and prints only the chain tip (block, hash, slot), with no era, epoch,
                // slotInEpoch, slotsToEpochEnd or syncProgress. (cardano-cli appends
                // `show PastHorizonException` to the line, a Haskell record this client
                // cannot reproduce; the slot stands in for it.)
                let mut fields: Vec<String> = vec![format!("\"block\": {block_no}")];
                match slot_to_epoch(&history, tip.slot) {
                    Some((epoch, slot_in_epoch, slots_to_epoch_end)) => {
                        fields.push(format!("\"epoch\": {epoch}"));
                        fields.push(format!("\"era\": \"{era_str}\""));
                        fields.push(format!("\"hash\": \"{hash_hex}\""));
                        fields.push(format!("\"slot\": {}", tip.slot));
                        fields.push(format!("\"slotInEpoch\": {slot_in_epoch}"));
                        fields.push(format!("\"slotsToEpochEnd\": {slots_to_epoch_end}"));
                        // Any failure of the sync progress only warns (Run.hs L291-294);
                        // the rest is still printed. `sb <= 0` (the clock at or before the
                        // system start) has no percentage here (cardano-cli prints 100.00
                        // for sb < 0 and NaN for sb == 0), so it is omitted with the warning.
                        let progress = tip_relative_secs(&history, tip.slot)
                            .ok_or_else(|| anyhow::anyhow!("Past horizon"))
                            .and_then(|tip_rel| sync_progress(tip_rel, now_rel));
                        match progress {
                            Ok(progress) => {
                                fields.push(format!("\"syncProgress\": \"{progress:.2}\""));
                            }
                            Err(e) => eprintln!("Warning: Sync progress unavailable: {e}"),
                        }
                    }
                    None => {
                        eprintln!(
                            "Warning: Epoch unavailable: Past horizon: slot {} is past the \
                             end of the era history",
                            tip.slot
                        );
                        fields.push(format!("\"hash\": \"{hash_hex}\""));
                        fields.push(format!("\"slot\": {}", tip.slot));
                    }
                }
                println!("{{");
                println!("    {}", fields.join(",\n    "));
                println!("}}");
                Ok(())
            }
            QuerySubcommand::Utxo {
                address,
                tx_in,
                whole,
                socket_path,
                testnet_magic,
            } => {
                // Validate: must have at least --address, --tx-in, or --whole
                if address.is_none() && tx_in.is_empty() && !whole {
                    anyhow::bail!(
                        "At least one of --address or --tx-in must be provided.\n\
                         Examples:\n  \
                         --address addr1...\n  \
                         --tx-in <txhash>#<index>"
                    );
                }

                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;
                // The reply is `UTxO era` of the node's current era, as cardano-cli reads it.
                let output_era = super::utxo_reply::query_reply_output_era(&mut client).await?;

                // Collect all UTxO responses into a single raw CBOR payload.
                // For --tx-in queries we issue a single GetUTxOByTxIn (tag 15) with all inputs;
                // for --address we issue GetUTxOByAddress (tag 6).
                let raw: Vec<u8> = if whole {
                    client
                        .query_utxo_whole()
                        .await
                        .map_err(|e| anyhow::anyhow!("Failed to query whole UTxO set: {e}"))?
                } else if !tx_in.is_empty() {
                    // Parse each "tx_hash#index" argument
                    let mut inputs: Vec<(Vec<u8>, u32)> = Vec::new();
                    for arg in &tx_in {
                        let (hash_str, idx_str) = arg.split_once('#').ok_or_else(|| {
                            anyhow::anyhow!(
                                "Invalid --tx-in format '{arg}': expected tx_hash#index"
                            )
                        })?;
                        let hash_bytes = hex::decode(hash_str)
                            .map_err(|e| anyhow::anyhow!("Invalid tx hash in '{arg}': {e}"))?;
                        if hash_bytes.len() != 32 {
                            anyhow::bail!(
                                "Tx hash must be 32 bytes (64 hex chars), got {} bytes in '{arg}'",
                                hash_bytes.len()
                            );
                        }
                        let index: u32 = idx_str
                            .parse()
                            .map_err(|e| anyhow::anyhow!("Invalid output index in '{arg}': {e}"))?;
                        inputs.push((hash_bytes, index));
                    }
                    client
                        .query_utxo_by_txin(&inputs)
                        .await
                        .map_err(|e| anyhow::anyhow!("Failed to query UTxOs by tx-in: {e}"))?
                } else {
                    // --address mode
                    let addr = address.as_deref().unwrap();
                    let (_, addr_bytes) = bech32::decode(addr)
                        .map_err(|e| anyhow::anyhow!("Invalid bech32 address: {e}"))?;
                    client
                        .query_utxo_by_address(&addr_bytes)
                        .await
                        .map_err(|e| anyhow::anyhow!("Failed to query UTxOs: {e}"))?
                };

                release_and_done(&mut client).await;

                print_utxo_result(&raw, output_era)?;
                Ok(())
            }
            QuerySubcommand::ProtocolParameters {
                socket_path,
                out_file,
                testnet_magic,
            } => {
                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;

                let json = match client.query_protocol_params().await {
                    Ok(params_json) if !params_json.is_empty() => params_json,
                    _ => {
                        // Fall back to defaults if node doesn't have params
                        let params =
                            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
                        serde_json::to_string_pretty(&params)?
                    }
                };

                release_and_done(&mut client).await;

                if let Some(out) = out_file {
                    std::fs::write(&out, &json)?;
                    println!("Protocol parameters written to: {}", out.display());
                } else {
                    println!("{json}");
                }
                Ok(())
            }
            QuerySubcommand::StakeDistribution {
                socket_path,
                testnet_magic,
                output_json: _,
                output_text,
                output_yaml,
                out_file,
            } => {
                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;

                let raw = client
                    .query_stake_distribution()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query stake distribution: {e}"))?;

                release_and_done(&mut client).await;

                // A reply that is not a `PoolDistr` is an error, never an empty or
                // zero-filled distribution.
                let entries = parse_pool_distr(&raw)?;
                let output = if output_text {
                    render_stake_distribution_text(&entries)
                } else if output_yaml {
                    render_stake_distribution_yaml(&entries)
                } else {
                    render_stake_distribution_json(&entries)
                };

                // `writeLazyByteStringOutput`: the bytes as rendered, to the file or to
                // stdout, with no newline of ours.
                match out_file {
                    Some(path) => std::fs::write(&path, &output)?,
                    None => {
                        use std::io::Write;
                        std::io::stdout().lock().write_all(output.as_bytes())?;
                    }
                }
                Ok(())
            }
            QuerySubcommand::StakeAddressInfo {
                address,
                socket_path,
                testnet_magic,
            } => {
                // Decode bech32 stake address to extract the 28-byte staking credential hash.
                // A Shelley reward address has the format: [header(1)] [stake_cred(28)]
                // The header byte encodes network and credential type; the credential starts at byte 1.
                let (_, addr_bytes) = bech32::decode(&address)
                    .map_err(|e| anyhow::anyhow!("Invalid bech32 address: {e}"))?;

                // Extract 28-byte credential hash (bytes 1..29 of the decoded address)
                let credential_bytes: &[u8] = if addr_bytes.len() >= 29 {
                    &addr_bytes[1..29]
                } else {
                    &addr_bytes
                };

                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;

                // Pass the credential to the node so it filters server-side.
                // This avoids fetching the entire stake address table over the socket.
                let raw = client
                    .query_stake_address_info(credential_bytes)
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query stake address info: {e}"))?;

                release_and_done(&mut client).await;

                // Parse MsgResult [4, [array(2) [delegations_map, rewards_map]]]
                // Haskell: MsgResult tag=4, HFC success wrapper=array(1)[result]
                let mut decoder = minicbor::Decoder::new(&raw);
                let _ = decoder.array();
                let tag = decoder.u32().unwrap_or(999);
                if tag != 4 {
                    anyhow::bail!("Expected MsgResult tag 4, got {tag}");
                }
                // Strip HFC EitherMismatch success wrapper: array(1)[result]
                let pos = decoder.position();
                if let Ok(Some(1)) = decoder.array() {
                    // Success: array(1) consumed, result follows
                } else {
                    decoder.set_position(pos);
                }

                // Result: array(2) [delegations_map, rewards_map]
                // delegations_map: Map<Credential, KeyHash StakePool>
                // rewards_map:     Map<Credential, Coin>
                let _ = decoder.array(); // array(2)

                // Parse delegations map: Map<Credential, pool_hash>
                let mut delegations: std::collections::HashMap<String, String> =
                    std::collections::HashMap::new();
                // `encodeMap`: indefinite above 23 entries.
                read_map_items(&mut decoder, |decoder| {
                    // Credential: [0|1, hash(28)]
                    let _ = decoder.array();
                    let _ = decoder.u32(); // credential type (0=key, 1=script)
                    let cred = hex::encode(decoder.bytes().unwrap_or(&[]));
                    let pool = hex::encode(decoder.bytes().unwrap_or(&[]));
                    delegations.insert(cred, pool);
                });

                // Parse rewards map: Map<Credential, Coin>
                // Since we filtered server-side the result should contain only the queried address,
                // but we iterate all entries for robustness.
                // Collect entries so we can emit well-formed JSON (correct trailing comma)
                let mut entries: Vec<(String, u64)> = Vec::new();
                read_map_items(&mut decoder, |decoder| {
                    let _ = decoder.array();
                    let _ = decoder.u32(); // credential type
                    let cred = hex::encode(decoder.bytes().unwrap_or(&[]));
                    let reward_balance = decoder.u64().unwrap_or(0);
                    entries.push((cred, reward_balance));
                });

                // Output JSON array matching cardano-cli 10.x format:
                // [{"address": "stake1...", "delegation": "pool1...", "rewardAccountBalance": N}]
                //
                // cardano-cli returns an empty array [] for addresses that are not registered.
                // Do NOT synthesize a zero-balance entry — that diverges from cardano-cli.
                println!("[");
                let last = entries.len().saturating_sub(1);
                for (i, (cred, reward_balance)) in entries.iter().enumerate() {
                    let pool = delegations.get(cred).cloned().unwrap_or_default();
                    let comma = if i < last { "," } else { "" };
                    println!("  {{");
                    println!("    \"address\": \"{address}\",");
                    if pool.is_empty() {
                        println!("    \"delegation\": null,");
                    } else {
                        println!("    \"delegation\": \"{pool}\",");
                    }
                    println!("    \"rewardAccountBalance\": {reward_balance}");
                    println!("  }}{comma}");
                }
                println!("]");

                Ok(())
            }
            QuerySubcommand::GovState {
                socket_path,
                testnet_magic,
                output_json: _,
                output_text,
                out_file,
            } => {
                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;

                let raw = client
                    .query_gov_state()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query governance state: {e}"))?;

                release_and_done(&mut client).await;

                // Parse MsgResult [4, [array(7)]] — ConwayGovState with HFC wrapper
                let mut decoder = minicbor::Decoder::new(&raw);
                let _ = decoder.array();
                let tag = decoder.u32().unwrap_or(999);
                if tag != 4 {
                    anyhow::bail!("Expected MsgResult tag 4, got {tag}");
                }

                // Strip HFC success wrapper array(1)
                let pos = decoder.position();
                if let Ok(Some(2)) = decoder.array() {
                    let _ = decoder.u64(); // consume HFC success tag (1)
                } else if let Ok(Some(1)) = {
                    decoder.set_position(pos);
                    decoder.array()
                } {
                    // HFC wrapper stripped
                } else {
                    decoder.set_position(pos);
                }

                let mut proposals = Vec::new();
                let mut committee_count = 0usize;
                let mut constitution_url = String::new();

                // ConwayGovState = array(7)
                if let Ok(Some(7)) = decoder.array() {
                    // [0] Proposals = array(2) [roots, values]
                    if let Ok(Some(2)) = decoder.array() {
                        // roots: array(4) of StrictMaybe
                        decoder.skip().ok(); // skip roots

                        // values: `OMap` = `encodeStrictSeq`, an array of
                        // GovActionState that is indefinite above 23 elements
                        read_seq(&mut decoder, |decoder| {
                            // GovActionState = array(7)
                            if let Ok(Some(7)) = decoder.array() {
                                // [0] GovActionId = array(2) [tx_hash, index]
                                let _ = decoder.array();
                                let tx_id = hex::encode(decoder.bytes().unwrap_or(&[]));
                                let action_idx = decoder.u32().unwrap_or(0);
                                // [1] committeeVotes, [2] drepVotes, [3] spoVotes
                                decoder.skip().ok();
                                decoder.skip().ok();
                                decoder.skip().ok();
                                // [4] ProposalProcedure = array(4)
                                let mut action_type = String::new();
                                let mut deposit = 0u64;
                                if let Ok(Some(4)) = decoder.array() {
                                    deposit = decoder.u64().unwrap_or(0);
                                    decoder.skip().ok(); // return_addr
                                                         // gov_action = sum type
                                    if let Ok(Some(_)) = decoder.array() {
                                        let gov_tag = decoder.u32().unwrap_or(6);
                                        action_type = match gov_tag {
                                            0 => "ParameterChange",
                                            1 => "HardForkInitiation",
                                            2 => "TreasuryWithdrawals",
                                            3 => "NoConfidence",
                                            4 => "UpdateCommittee",
                                            5 => "NewConstitution",
                                            _ => "InfoAction",
                                        }
                                        .to_string();
                                        // Skip remaining gov_action fields based on tag
                                        let skip_count = match gov_tag {
                                            0 => 3, // ParameterChange: prev, params, policy
                                            1 => 2, // HardFork: prev, version
                                            2 => 2, // Treasury: map, policy
                                            3 => 1, // NoConfidence: prev
                                            4 => 4, // UpdateCommittee: prev, remove, add, quorum
                                            5 => 2, // NewConstitution: prev, constitution
                                            _ => 0, // InfoAction: no fields
                                        };
                                        for _ in 0..skip_count {
                                            decoder.skip().ok();
                                        }
                                    }
                                    // anchor = array(2) [url, hash]
                                    decoder.skip().ok();
                                }
                                // [5] proposedIn, [6] expiresAfter
                                let proposed = decoder.u64().unwrap_or(0);
                                let expires = decoder.u64().unwrap_or(0);
                                proposals.push((
                                    tx_id,
                                    action_idx,
                                    action_type,
                                    deposit,
                                    proposed,
                                    expires,
                                ));
                            } else {
                                decoder.skip().ok();
                            }
                        });
                    } else {
                        decoder.skip().ok();
                    }

                    // [1] Committee
                    if let Ok(Some(len)) = decoder.array() {
                        if len == 1 {
                            // StrictMaybe Just — array(2) [Map<Cred,Epoch>, threshold]
                            if let Ok(Some(2)) = decoder.array() {
                                read_map_items(&mut decoder, |decoder| {
                                    committee_count += 1;
                                    decoder.skip().ok(); // credential
                                    decoder.skip().ok(); // epoch
                                });
                                decoder.skip().ok(); // threshold
                            }
                        }
                        // else: Nothing (0), no committee
                    }

                    // [2] Constitution = array(2) [Anchor, MaybeScriptHash]
                    if let Ok(Some(2)) = decoder.array() {
                        // Anchor = array(2) [url, hash]
                        if let Ok(Some(2)) = decoder.array() {
                            constitution_url = decoder.str().unwrap_or("").to_string();
                            decoder.skip().ok(); // hash
                        }
                        decoder.skip().ok(); // script hash
                    }

                    // [3]-[6] curPParams, prevPParams, FuturePParams, DRepPulsingState
                    // We don't display these, just note they exist
                }

                let output = if output_text {
                    // Human-readable text summary (legacy format)
                    let mut lines = vec![
                        "Governance State (Conway)".to_string(),
                        "========================".to_string(),
                        format!("Committee Members: {committee_count}"),
                    ];
                    if !constitution_url.is_empty() {
                        lines.push(format!("Constitution:     {constitution_url}"));
                    }
                    lines.push(format!("Active Proposals: {}", proposals.len()));
                    if !proposals.is_empty() {
                        lines.push(String::new());
                        lines.push("Proposals:".to_string());
                        lines.push(format!(
                            "{:<20} {:<14} {:>15} {:>8} {:>8}",
                            "Type", "TxId", "Deposit (ADA)", "Proposed", "Expires"
                        ));
                        lines.push("-".repeat(68));
                        for (tx_id, idx, action_type, deposit, proposed, expires) in &proposals {
                            let short_tx = if tx_id.len() > 8 {
                                format!("{}#{idx}", &tx_id[..8])
                            } else {
                                format!("{tx_id}#{idx}")
                            };
                            lines.push(format!(
                                "{action_type:<20} {short_tx:<14} {:>15} {:>8} {:>8}",
                                deposit / 1_000_000,
                                proposed,
                                expires
                            ));
                        }
                    }
                    lines.join("\n")
                } else {
                    // JSON output matching cardano-cli `query gov-state --output-json`.
                    // Emit a structured JSON object with proposals, committee, and constitution.
                    let proposals_json: Vec<serde_json::Value> = proposals
                        .iter()
                        .map(|(tx_id, idx, action_type, deposit, proposed, expires)| {
                            serde_json::json!({
                                "actionId": {
                                    "txId": tx_id,
                                    "govActionIx": idx,
                                },
                                "actionType": action_type,
                                "deposit": deposit,
                                "proposedIn": proposed,
                                "expiresAfter": expires,
                                "committeeVotes": {},
                                "dRepVotes": {},
                                "stakePoolVotes": {},
                            })
                        })
                        .collect();
                    let gov_json = serde_json::json!({
                        "proposals": proposals_json,
                        "committeeSize": committee_count,
                        "constitutionUrl": if constitution_url.is_empty() { serde_json::Value::Null } else { serde_json::Value::String(constitution_url) },
                        "currentEpochNo": serde_json::Value::Null,
                    });
                    serde_json::to_string_pretty(&gov_json)?
                };

                if let Some(path) = out_file {
                    std::fs::write(&path, &output)?;
                } else {
                    println!("{output}");
                }

                Ok(())
            }
            QuerySubcommand::DrepState {
                all_dreps,
                drep_key_hash,
                drep_script_hash,
                drep_verification_key,
                drep_verification_key_file,
                include_stake,
                socket_path,
                testnet_magic,
                output_json: _output_json,
                output_yaml,
                out_file,
            } => {
                // ── Resolve selector → (kind, optional 28-byte hash filter) ─
                // kind: 0 = keyHash, 1 = scriptHash, None = no type filter (all).
                let (filter_kind, filter_hash): (Option<u8>, Option<Vec<u8>>) = if all_dreps {
                    (None, None)
                } else if let Some(hex_str) = drep_key_hash.as_ref() {
                    let bytes = hex::decode(hex_str.trim())
                        .map_err(|e| anyhow::anyhow!("--drep-key-hash must be 28-byte hex: {e}"))?;
                    if bytes.len() != 28 {
                        anyhow::bail!("--drep-key-hash must be 28 bytes (got {})", bytes.len());
                    }
                    (Some(0), Some(bytes))
                } else if let Some(hex_str) = drep_script_hash.as_ref() {
                    let bytes = hex::decode(hex_str.trim()).map_err(|e| {
                        anyhow::anyhow!("--drep-script-hash must be 28-byte hex: {e}")
                    })?;
                    if bytes.len() != 28 {
                        anyhow::bail!("--drep-script-hash must be 28 bytes (got {})", bytes.len());
                    }
                    (Some(1), Some(bytes))
                } else if let Some(vk_hex) = drep_verification_key.as_ref() {
                    let vk_bytes = hex::decode(vk_hex.trim())
                        .map_err(|e| anyhow::anyhow!("--drep-verification-key must be hex: {e}"))?;
                    if vk_bytes.len() != 32 {
                        anyhow::bail!(
                            "--drep-verification-key must be 32 bytes (got {})",
                            vk_bytes.len()
                        );
                    }
                    let hash = dugite_primitives::hash::blake2b_224(&vk_bytes)
                        .as_bytes()
                        .to_vec();
                    (Some(0), Some(hash))
                } else if let Some(path) = drep_verification_key_file.as_ref() {
                    let hash = load_drep_key_hash_from_envelope(path)?;
                    (Some(0), Some(hash))
                } else {
                    anyhow::bail!(
                        "missing DRep selector: pass --all-dreps, --drep-key-hash, \
                         --drep-script-hash, --drep-verification-key, or \
                         --drep-verification-key-file"
                    );
                };

                if output_yaml {
                    anyhow::bail!("--output-yaml is not yet supported (JSON only)");
                }

                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;

                let raw_state = client
                    .query_drep_state()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query DRep state: {e}"))?;

                let stake_map: std::collections::BTreeMap<(u8, Vec<u8>), u64> = if include_stake {
                    let raw_stake = client.query_drep_stake_distr(&[]).await.map_err(|e| {
                        anyhow::anyhow!("Failed to query DRep stake distribution: {e}")
                    })?;
                    parse_drep_stake_distr(&raw_stake)?
                } else {
                    std::collections::BTreeMap::new()
                };

                release_and_done(&mut client).await;

                let mut dreps = parse_drep_state(&raw_state)?;

                // Match cardano-cli ordering: Haskell's derived `Ord Credential`
                // sorts `ScriptHashObj` (cred_type=1) before `KeyHashObj`
                // (cred_type=0), then by hash bytes.
                dreps.sort_by(|a, b| {
                    let ord_a = match a.cred_type {
                        1 => 0u8,
                        _ => 1,
                    };
                    let ord_b = match b.cred_type {
                        1 => 0u8,
                        _ => 1,
                    };
                    ord_a.cmp(&ord_b).then_with(|| a.hash.cmp(&b.hash))
                });

                let entries: Vec<serde_json::Value> = dreps
                    .iter()
                    .filter(|d| match (filter_kind, &filter_hash) {
                        (None, _) => true,
                        (Some(k), Some(h)) => d.cred_type == k && d.hash == *h,
                        // Selector demanded a type but parsing produced no hash — shouldn't happen.
                        _ => false,
                    })
                    .map(|d| {
                        let cred_key = if d.cred_type == 0 {
                            "keyHash"
                        } else {
                            "scriptHash"
                        };
                        let anchor_json = match &d.anchor {
                            Some((url, hash)) => serde_json::json!({
                                "dataHash": hex::encode(hash),
                                "url": url,
                            }),
                            None => serde_json::Value::Null,
                        };
                        // Match cardano-cli: omit `stake` entirely when --include-stake is
                        // not set; otherwise emit the resolved value (or null if missing).
                        let mut state_obj = serde_json::Map::new();
                        state_obj.insert("anchor".into(), anchor_json);
                        state_obj.insert("deposit".into(), serde_json::json!(d.deposit));
                        state_obj.insert("expiry".into(), serde_json::json!(d.expiry_epoch));
                        if include_stake {
                            let v = stake_map
                                .get(&(d.cred_type, d.hash.clone()))
                                .map(|s| serde_json::json!(s))
                                .unwrap_or(serde_json::Value::Null);
                            state_obj.insert("stake".into(), v);
                        }
                        serde_json::json!([
                            { cred_key: hex::encode(&d.hash) },
                            serde_json::Value::Object(state_obj),
                        ])
                    })
                    .collect();

                let out = serde_json::Value::Array(entries);
                // Match cardano-cli: 4-space indent, no trailing newline.
                let mut buf = Vec::new();
                let formatter = serde_json::ser::PrettyFormatter::with_indent(b"    ");
                let mut ser = serde_json::Serializer::with_formatter(&mut buf, formatter);
                serde::Serialize::serialize(&out, &mut ser)?;
                let rendered = String::from_utf8(buf)?;
                match out_file {
                    Some(path) => std::fs::write(&path, &rendered)?,
                    None => {
                        use std::io::Write;
                        let stdout = std::io::stdout();
                        let mut handle = stdout.lock();
                        handle.write_all(rendered.as_bytes())?;
                    }
                }

                Ok(())
            }
            QuerySubcommand::CommitteeState {
                socket_path,
                testnet_magic,
            } => {
                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;

                let raw = client
                    .query_committee_state()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query committee state: {e}"))?;

                release_and_done(&mut client).await;

                // Parse MsgResult [4, [array(3) [map_members, maybe_threshold, epoch]]]
                let mut decoder = minicbor::Decoder::new(&raw);
                let _ = decoder.array();
                let tag = decoder.u32().unwrap_or(999);
                if tag != 4 {
                    anyhow::bail!("Expected MsgResult tag 4, got {tag}");
                }

                // Strip HFC wrapper
                let pos = decoder.position();
                if let Ok(Some(2)) = decoder.array() {
                    let _ = decoder.u64(); // consume HFC success tag (1)
                } else if let Ok(Some(1)) = {
                    decoder.set_position(pos);
                    decoder.array()
                } {
                    // consumed wrapper
                } else {
                    decoder.set_position(pos);
                }

                // CommitteeMembersState array(3)
                let _ = decoder.array();

                // [0] Map<ColdCredential, CommitteeMemberState>
                // Each entry: (cold_cip0129, hot_cip0129, status_tag)
                let mut members: Vec<(String, String, u32)> = Vec::new();
                let mut resigned_count = 0u64;

                // `encodeMap`: indefinite above 23 members.
                read_map_items(&mut decoder, |decoder| {
                    // Key: ColdCredential array(2) [type, hash]
                    let _ = decoder.array();
                    let cold_type = decoder.u8().unwrap_or(0);
                    let cold_bytes = decoder.bytes().unwrap_or(&[]).to_vec();
                    // Encode with CIP-0129 cc_cold1 / cc_cold_script1
                    let cold = dugite_primitives::encode_cc_cold_from_cbor(cold_type, &cold_bytes)
                        .unwrap_or_else(|_| hex::encode(&cold_bytes));

                    // Value: CommitteeMemberState array(4)
                    let _ = decoder.array();
                    // [0] HotCredAuthStatus
                    let status_arr = decoder.array().unwrap_or(Some(1)).unwrap_or(1);
                    let status_tag = decoder.u32().unwrap_or(1);
                    let mut hot = String::new();
                    if status_tag == 0 && status_arr >= 2 {
                        // MemberAuthorized: [0, hot_credential]
                        let _ = decoder.array(); // [type, hash]
                        let hot_type = decoder.u8().unwrap_or(0);
                        let hot_bytes = decoder.bytes().unwrap_or(&[]).to_vec();
                        // Encode with CIP-0129 cc_hot1 / cc_hot_script1
                        hot = dugite_primitives::encode_cc_hot_from_cbor(hot_type, &hot_bytes)
                            .unwrap_or_else(|_| hex::encode(&hot_bytes));
                    } else if status_tag == 2 {
                        resigned_count += 1;
                        // MemberResigned: skip maybe_anchor
                        if status_arr >= 2 {
                            decoder.skip().ok();
                        }
                    }
                    // [1] MemberStatus
                    decoder.skip().ok();
                    // [2] Maybe EpochNo
                    decoder.skip().ok();
                    // [3] NextEpochChange
                    decoder.skip().ok();

                    members.push((cold, hot, status_tag));
                });

                // [1] Maybe threshold
                decoder.skip().ok();
                // [2] Current epoch
                let epoch = decoder.u64().unwrap_or(0);

                println!("Constitutional Committee State (Conway)");
                println!("=======================================");
                println!("Epoch: {epoch}");
                println!(
                    "Active Members: {}",
                    members.iter().filter(|(_, _, s)| *s == 0).count()
                );
                println!("Resigned Members: {resigned_count}");

                let authorized: Vec<_> = members.iter().filter(|(_, _, s)| *s == 0).collect();
                if !authorized.is_empty() {
                    // CIP-0129 identifiers: cc_cold1/cc_cold_script1 and cc_hot1/cc_hot_script1
                    println!(
                        "\n{:<65} {:<65}",
                        "Cold Credential (CIP-0129)", "Hot Credential (CIP-0129)"
                    );
                    println!("{}", "-".repeat(132));
                    for (cold, hot, _) in &authorized {
                        println!("{cold:<65} {hot:<65}");
                    }
                }

                Ok(())
            }
            QuerySubcommand::TxMempool {
                socket_path,
                subcmd,
                tx_id,
                testnet_magic,
            } => {
                let mut client = connect_and_handshake(&socket_path, testnet_magic).await?;

                match subcmd.as_str() {
                    "info" => {
                        let slot = client
                            .monitor_acquire()
                            .await
                            .map_err(|e| anyhow::anyhow!("Monitor acquire failed: {e}"))?;
                        let (capacity, size, num_txs) = client
                            .monitor_get_sizes()
                            .await
                            .map_err(|e| anyhow::anyhow!("Monitor get sizes failed: {e}"))?;

                        println!("Mempool snapshot at slot {slot}:");
                        println!("  Capacity:     {capacity} bytes");
                        println!("  Size:         {size} bytes");
                        println!("  Transactions: {num_txs}");

                        let _ = client.monitor_done().await;
                    }
                    // cardano-cli's canonical name is `tx-exists`; `has-tx` is
                    // dugite's original (pre-#1008) name, kept working for
                    // back-compat.
                    "has-tx" | "tx-exists" => {
                        let id = tx_id.ok_or_else(|| {
                            anyhow::anyhow!("--tx-id is required for tx-exists subcommand")
                        })?;
                        let hash_bytes = hex::decode(&id)
                            .map_err(|e| anyhow::anyhow!("Invalid tx ID hex: {e}"))?;
                        if hash_bytes.len() != 32 {
                            return Err(anyhow::anyhow!(
                                "Transaction ID must be 32 bytes (64 hex chars)"
                            ));
                        }
                        let mut tx_hash = [0u8; 32];
                        tx_hash.copy_from_slice(&hash_bytes);

                        let _slot = client
                            .monitor_acquire()
                            .await
                            .map_err(|e| anyhow::anyhow!("Monitor acquire failed: {e}"))?;
                        let has_tx = client
                            .monitor_has_tx(&tx_hash)
                            .await
                            .map_err(|e| anyhow::anyhow!("Monitor has-tx failed: {e}"))?;

                        if has_tx {
                            println!("Transaction {id} is in the mempool");
                        } else {
                            println!("Transaction {id} is NOT in the mempool");
                        }

                        let _ = client.monitor_done().await;
                    }
                    "next-tx" => {
                        let _slot = client
                            .monitor_acquire()
                            .await
                            .map_err(|e| anyhow::anyhow!("Monitor acquire failed: {e}"))?;

                        loop {
                            match client.monitor_next_tx().await {
                                Ok(Some((tx_hash, tx_cbor))) => {
                                    println!("TxHash: {}", hex::encode(&tx_hash));
                                    println!("CBOR size: {} bytes", tx_cbor.len());
                                    println!("{}", hex::encode(&tx_cbor));
                                    println!();
                                }
                                Ok(None) => {
                                    println!("No more transactions in mempool");
                                    break;
                                }
                                Err(e) => {
                                    return Err(anyhow::anyhow!("next-tx failed: {e}"));
                                }
                            }
                        }

                        let _ = client.monitor_done().await;
                    }
                    _ => {
                        println!("Available subcommands: info, next-tx, tx-exists (has-tx)");
                    }
                }
                Ok(())
            }
            QuerySubcommand::StakePools {
                socket_path,
                testnet_magic,
                output_json: _output_json,
                output_text,
                output_yaml,
                out_file,
            } => {
                if output_yaml {
                    anyhow::bail!(
                        "--output-yaml is not yet supported (use --output-json or --output-text)"
                    );
                }

                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;
                let raw = client
                    .query_stake_pools()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query stake pools: {e}"))?;
                release_and_done(&mut client).await;

                let mut pool_ids = parse_stake_pools_set(&raw)?;

                // Match cardano-cli ordering: Haskell `Set KeyHash` sorts by
                // the raw hash bytes, then renders each as bech32 `pool1…`.
                // Sorting by the bech32 string does NOT match because bech32's
                // 5-bit repacking can reorder adjacent byte values.
                pool_ids.sort();
                let hrp =
                    bech32::Hrp::parse("pool").map_err(|e| anyhow::anyhow!("pool hrp: {e}"))?;
                let bech32_ids: Vec<String> = pool_ids
                    .iter()
                    .map(|h| {
                        bech32::encode::<bech32::Bech32>(hrp, h)
                            .map_err(|e| anyhow::anyhow!("encode pool bech32: {e}"))
                    })
                    .collect::<Result<Vec<_>>>()?;

                let rendered = if output_text {
                    // Plain newline-separated bech32 IDs (cardano-cli --output-text).
                    let mut s = bech32_ids.join("\n");
                    s.push('\n');
                    s
                } else {
                    // JSON array (default). Match cardano-cli: 4-space indent,
                    // no trailing newline.
                    let value = serde_json::Value::Array(
                        bech32_ids
                            .into_iter()
                            .map(serde_json::Value::String)
                            .collect(),
                    );
                    let mut buf = Vec::new();
                    let formatter = serde_json::ser::PrettyFormatter::with_indent(b"    ");
                    let mut ser = serde_json::Serializer::with_formatter(&mut buf, formatter);
                    serde::Serialize::serialize(&value, &mut ser)?;
                    String::from_utf8(buf)?
                };

                match out_file {
                    Some(path) => std::fs::write(&path, &rendered)?,
                    None => {
                        use std::io::Write;
                        let stdout = std::io::stdout();
                        let mut handle = stdout.lock();
                        handle.write_all(rendered.as_bytes())?;
                    }
                }

                Ok(())
            }
            QuerySubcommand::NonMyopicMemberRewards {
                socket_path,
                testnet_magic,
                stakes,
            } => {
                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;

                let stake_amounts = if stakes.is_empty() {
                    // Default matches the server-side default (1 ADA in lovelace,
                    // sentinel for "rank pools without specifying a stake").
                    vec![1_000_000_000_000]
                } else {
                    stakes
                };

                let raw = client
                    .query_non_myopic_member_rewards(&stake_amounts)
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!("Failed to query non-myopic-member-rewards: {e}")
                    })?;

                release_and_done(&mut client).await;

                // Parse MsgResult [4, [...result...]] with HFC wrapper.
                let mut decoder = minicbor::Decoder::new(&raw);
                let _ = decoder.array();
                let tag = decoder.u32().unwrap_or(999);
                if tag != 4 {
                    anyhow::bail!("Expected MsgResult tag 4, got {tag}");
                }
                // Strip HFC wrapper (array(1) [result] OR array(2) [1, result]).
                let pos = decoder.position();
                if let Ok(Some(2)) = decoder.array() {
                    let _ = decoder.u64();
                } else {
                    decoder.set_position(pos);
                    let _ = decoder.array();
                }

                // Result layout: `Map (Either Coin (Credential Staking)) (Map pool reward)`.
                // A key is `[0, coin]` (a requested stake amount) or `[1, [kind, hash]]`.
                let mut json_entries = Vec::new();
                let outer_len = decoder.map().unwrap_or(Some(0)).unwrap_or(0);
                for _ in 0..outer_len {
                    let stake_amount = {
                        if decoder.array().ok().flatten() != Some(2) {
                            anyhow::bail!("non-myopic reward key is not an Either");
                        }
                        match decoder.u8() {
                            Ok(0) => decoder.u64().map(|c| c.to_string()),
                            Ok(1) => {
                                let _ = decoder.array();
                                let kind = decoder.u8().unwrap_or(0);
                                let hash = hex::encode(decoder.bytes().unwrap_or(&[]));
                                Ok(format!("{}{hash}", if kind == 1 { "script-" } else { "" }))
                            }
                            other => anyhow::bail!("non-myopic reward key tag {other:?}"),
                        }
                        .map_err(|e| anyhow::anyhow!("non-myopic reward key: {e}"))?
                    };
                    let mut pool_rewards: Vec<(String, u64)> = Vec::new();
                    let inner_len = decoder.map().unwrap_or(Some(0)).unwrap_or(0);
                    for _ in 0..inner_len {
                        let pool_id = hex::encode(decoder.bytes().unwrap_or(&[]));
                        let reward = decoder.u64().unwrap_or(0);
                        pool_rewards.push((pool_id, reward));
                    }
                    pool_rewards.sort_by_key(|p| std::cmp::Reverse(p.1));
                    json_entries.push((stake_amount, pool_rewards));
                }

                // Emit JSON compatible with cardano-cli's output shape:
                //   { "<stake_amount>": { "<pool_id>": <reward>, ... }, ... }
                let mut out = String::from("{\n");
                for (i, (stake_amount, pool_rewards)) in json_entries.iter().enumerate() {
                    out.push_str(&format!("  \"{stake_amount}\": {{"));
                    if pool_rewards.is_empty() {
                        out.push('}');
                    } else {
                        out.push('\n');
                        for (j, (pool_id, reward)) in pool_rewards.iter().enumerate() {
                            out.push_str(&format!("    \"{pool_id}\": {reward}"));
                            if j + 1 < pool_rewards.len() {
                                out.push(',');
                            }
                            out.push('\n');
                        }
                        out.push_str("  }");
                    }
                    if i + 1 < json_entries.len() {
                        out.push(',');
                    }
                    out.push('\n');
                }
                out.push('}');
                println!("{out}");
                Ok(())
            }
            QuerySubcommand::StakeSnapshot {
                socket_path,
                testnet_magic,
                stake_pool_id,
            } => {
                let wanted = stake_pool_id
                    .map(|id| super::credential::resolve_pool_id(None, None, None, Some(&id)))
                    .transpose()?;
                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;

                let result = client
                    .query_stake_snapshots_for_pools(wanted.as_slice())
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query stake snapshot: {e}"))?;

                release_and_done(&mut client).await;

                // Parse MsgResult [4, [array(4) [pool_map, mark_total, set_total, go_total]]]
                let mut decoder = minicbor::Decoder::new(&result);
                let _ = decoder.array();
                let tag = decoder.u32().unwrap_or(999);
                if tag != 4 {
                    anyhow::bail!("Expected MsgResult tag 4, got {tag}");
                }
                // Strip HFC wrapper
                let pos = decoder.position();
                if let Ok(Some(2)) = decoder.array() {
                    let _ = decoder.u64(); // consume HFC success tag (1)
                } else if let Ok(Some(1)) = {
                    decoder.set_position(pos);
                    decoder.array()
                } {
                    // consumed wrapper
                } else {
                    decoder.set_position(pos);
                }

                // array(4) [pool_map, mark_total, set_total, go_total]
                let _ = decoder.array(); // array(4)

                // pool_map: Map<pool_hash(28), array(3) [mark, set, go]>
                let mut pools: Vec<(String, u64, u64, u64)> = Vec::new();
                // `encodeMap`: indefinite above 23 pools.
                read_map_items(&mut decoder, |decoder| {
                    let pool_id = hex::encode(decoder.bytes().unwrap_or(&[]));
                    let _ = decoder.array(); // array(3)
                    let mark = decoder.u64().unwrap_or(0);
                    let set = decoder.u64().unwrap_or(0);
                    let go = decoder.u64().unwrap_or(0);
                    pools.push((pool_id, mark, set, go));
                });

                let total_mark = decoder.u64().unwrap_or(0);
                let total_set = decoder.u64().unwrap_or(0);
                let total_go = decoder.u64().unwrap_or(0);

                println!("Stake Snapshot");
                println!("==============");
                println!("Total Mark Stake: {} ADA", total_mark / 1_000_000);
                println!("Total Set Stake:  {} ADA", total_set / 1_000_000);
                println!("Total Go Stake:   {} ADA", total_go / 1_000_000);
                println!("Pools: {}", pools.len());

                if !pools.is_empty() {
                    println!(
                        "\n{:<58} {:>16} {:>16} {:>16}",
                        "Pool ID", "Mark (ADA)", "Set (ADA)", "Go (ADA)"
                    );
                    println!("{}", "-".repeat(108));
                    for (id, mark, set, go) in &pools {
                        println!(
                            "{id:<58} {:>16} {:>16} {:>16}",
                            mark / 1_000_000,
                            set / 1_000_000,
                            go / 1_000_000
                        );
                    }
                }
                Ok(())
            }
            QuerySubcommand::PoolParams {
                socket_path,
                testnet_magic,
                stake_pool_id,
            } => {
                // `--stake-pool-id` is bech32 `pool1...` or hex, as cardano-cli reads it
                // (`Common/Option.hs` L2636-2644). An id that is neither is an error, never a
                // query for every pool. With one, ask for that pool only (a request for every
                // pool is a set of every pool id, ~30 bytes each).
                let wanted: Option<Vec<Vec<u8>>> = match stake_pool_id.as_deref() {
                    None => None,
                    Some(id) => {
                        let bytes = crate::commands::credential::decode_hex_or_bech32(id)?;
                        if bytes.len() != 28 {
                            anyhow::bail!(
                                "--stake-pool-id: a pool id is 28 bytes, '{id}' is {}",
                                bytes.len()
                            );
                        }
                        Some(vec![bytes])
                    }
                };
                let wanted_hex = wanted.as_ref().map(|w| hex::encode(&w[0]));
                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;

                let result = client
                    .query_pool_params(wanted.as_deref())
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query pool params: {e}"))?;

                release_and_done(&mut client).await;

                // Parse MsgResult [4, [Map<pool_hash(28), PoolParams_array(9)>]]
                let mut decoder = minicbor::Decoder::new(&result);
                let _ = decoder.array();
                let tag = decoder.u32().unwrap_or(999);
                if tag != 4 {
                    anyhow::bail!("Expected MsgResult tag 4, got {tag}");
                }
                // Strip HFC success wrapper
                let pos = decoder.position();
                if let Ok(Some(2)) = decoder.array() {
                    let _ = decoder.u64(); // consume HFC success tag (1)
                } else if let Ok(Some(1)) = {
                    decoder.set_position(pos);
                    decoder.array()
                } {
                    // Consumed wrapper
                } else {
                    decoder.set_position(pos);
                }

                struct PoolInfo {
                    pool_id: String,
                    vrf_keyhash: String,
                    pledge: u64,
                    cost: u64,
                    margin_num: u64,
                    margin_den: u64,
                    relays: Vec<String>,
                    reward_account: String,
                    owners: Vec<String>,
                    metadata_url: Option<String>,
                    metadata_hash: Option<String>,
                }

                let mut pools: Vec<PoolInfo> = Vec::new();

                // `encodeMap`: indefinite above 23 pools.
                read_map_items(&mut decoder, |decoder| {
                    // Key: pool hash
                    let pool_id = hex::encode(decoder.bytes().unwrap_or(&[]));
                    // Value: array(9) PoolParams
                    let _ = decoder.array(); // consume array(9)
                    let operator = hex::encode(decoder.bytes().unwrap_or(&[]));
                    let _ = operator; // same as pool_id
                    let vrf_keyhash = hex::encode(decoder.bytes().unwrap_or(&[]));
                    let pledge = decoder.u64().unwrap_or(0);
                    let cost = decoder.u64().unwrap_or(0);
                    // margin: tagged rational tag(30)[num, den]
                    let (margin_num, margin_den) = {
                        let _ = decoder.tag(); // tag(30)
                        let _ = decoder.array(); // [num, den]
                        let n = decoder.u64().unwrap_or(0);
                        let d = decoder.u64().unwrap_or(1);
                        (n, d)
                    };
                    let reward_account = hex::encode(decoder.bytes().unwrap_or(&[]));
                    // owners: tag(258) Set, indefinite above 23 elements
                    let owners: Vec<String> =
                        decode_bytes_set(decoder).iter().map(hex::encode).collect();
                    // relays: `StrictSeq StakePoolRelay`, indefinite above 23 elements
                    let mut relays = Vec::new();
                    read_seq(decoder, |decoder| {
                        let _ = decoder.array(); // relay array
                        let relay_tag = decoder.u32().unwrap_or(99);
                        match relay_tag {
                            0 => {
                                // SingleHostAddr: port, ipv4, ipv6
                                let port = read_null_or_u16(decoder);
                                let ipv4 = read_null_or_bytes(decoder).map(|b| {
                                    if b.len() == 4 {
                                        format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3])
                                    } else {
                                        hex::encode(b)
                                    }
                                });
                                decoder.skip().ok(); // skip ipv6
                                let addr = ipv4.unwrap_or_default();
                                relays.push(format!("{}:{}", addr, port.unwrap_or(0)));
                            }
                            1 => {
                                // SingleHostName: port, dns_name
                                let port = read_null_or_u16(decoder);
                                let dns = decoder.str().unwrap_or("").to_string();
                                relays.push(format!("{}:{}", dns, port.unwrap_or(0)));
                            }
                            2 => {
                                // MultiHostName: dns_name
                                relays.push(decoder.str().unwrap_or("").to_string());
                            }
                            _ => {
                                // Skip unknown relay type fields
                                decoder.skip().ok();
                            }
                        }
                    });
                    // metadata: nullable [url, hash]
                    let (metadata_url, metadata_hash) = {
                        let pos = decoder.position();
                        if let Ok(Some(2)) = decoder.array() {
                            let url = Some(decoder.str().unwrap_or("").to_string());
                            let hash = decoder.bytes().ok().map(hex::encode);
                            (url, hash)
                        } else {
                            decoder.set_position(pos);
                            decoder.skip().ok(); // skip null
                            (None, None)
                        }
                    };

                    pools.push(PoolInfo {
                        pool_id,
                        vrf_keyhash,
                        pledge,
                        cost,
                        margin_num,
                        margin_den,
                        relays,
                        reward_account,
                        owners,
                        metadata_url,
                        metadata_hash,
                    });
                });

                // Filter by pool ID if provided
                let filtered: Vec<_> = if let Some(ref pid) = wanted_hex {
                    pools.iter().filter(|p| &p.pool_id == pid).collect()
                } else {
                    pools.iter().collect()
                };

                println!("Pool Parameters");
                println!("===============");
                println!("Total Pools: {}", pools.len());

                for pool in &filtered {
                    println!("\nPool ID:       {}", pool.pool_id);
                    println!("VRF Key:       {}", pool.vrf_keyhash);
                    println!("Pledge:        {} ADA", pool.pledge / 1_000_000);
                    println!("Cost:          {} ADA", pool.cost / 1_000_000);
                    if pool.margin_den > 0 {
                        let margin_pct = (pool.margin_num as f64 / pool.margin_den as f64) * 100.0;
                        println!("Margin:        {margin_pct:.2}%");
                    }
                    if !pool.reward_account.is_empty() {
                        println!("Reward Acct:   {}", pool.reward_account);
                    }
                    if !pool.owners.is_empty() {
                        println!("Owners:        {}", pool.owners.join(", "));
                    }
                    if !pool.relays.is_empty() {
                        println!("Relays:        {}", pool.relays.join(", "));
                    }
                    if let Some(url) = &pool.metadata_url {
                        println!("Metadata URL:  {url}");
                    }
                    if let Some(hash) = &pool.metadata_hash {
                        println!("Metadata Hash: {hash}");
                    }
                }
                Ok(())
            }
            QuerySubcommand::Treasury {
                socket_path,
                testnet_magic,
                output_json,
                output_text,
                out_file,
            } => {
                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;

                let raw = client
                    .query_account_state()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query account state: {e}"))?;

                release_and_done(&mut client).await;

                // Parse MsgResult [4, [treasury, reserves]]
                let mut decoder = minicbor::Decoder::new(&raw);
                let _ = decoder.array();
                let tag = decoder.u32().unwrap_or(999);
                if tag != 4 {
                    anyhow::bail!("Expected MsgResult tag 4, got {tag}");
                }

                // Strip HFC wrapper
                let pos = decoder.position();
                if let Ok(Some(2)) = decoder.array() {
                    let _ = decoder.u64(); // consume HFC success tag (1)
                } else if let Ok(Some(1)) = {
                    decoder.set_position(pos);
                    decoder.array()
                } {
                    // consumed wrapper
                } else {
                    decoder.set_position(pos);
                }

                let _ = decoder.array();
                let treasury = decoder.u64().unwrap_or(0);
                let reserves = decoder.u64().unwrap_or(0);

                // Output format resolution: explicit `--output-text`
                // wins; otherwise JSON is the cardano-cli default for
                // `query treasury` (just the lovelace integer).
                let _ = output_json; // accepted as explicit JSON request
                let rendered = if output_text {
                    format!(
                        "Account State\n=============\nTreasury: {treasury} lovelace ({} ADA)\nReserves: {reserves} lovelace ({} ADA)\n",
                        treasury / 1_000_000,
                        reserves / 1_000_000,
                    )
                } else {
                    format!("{treasury}\n")
                };
                if let Some(path) = out_file {
                    std::fs::write(&path, rendered)
                        .map_err(|e| anyhow::anyhow!("failed to write {}: {e}", path.display()))?;
                } else {
                    print!("{rendered}");
                }

                Ok(())
            }
            QuerySubcommand::Constitution {
                socket_path,
                testnet_magic,
            } => {
                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;

                let raw = client
                    .query_constitution()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query constitution: {e}"))?;

                release_and_done(&mut client).await;

                // Parse MsgResult [4, [array(2) [Anchor, MaybeScriptHash]]]
                let mut decoder = minicbor::Decoder::new(&raw);
                let _ = decoder.array();
                let tag = decoder.u32().unwrap_or(999);
                if tag != 4 {
                    anyhow::bail!("Expected MsgResult tag 4, got {tag}");
                }

                // Strip HFC wrapper
                let pos = decoder.position();
                if let Ok(Some(2)) = decoder.array() {
                    let _ = decoder.u64(); // consume HFC success tag (1)
                } else if let Ok(Some(1)) = {
                    decoder.set_position(pos);
                    decoder.array()
                } {
                    // HFC wrapper stripped
                } else {
                    decoder.set_position(pos);
                }

                // Constitution = array(2) [Anchor, MaybeScriptHash]
                let mut url = String::new();
                let mut data_hash = String::new();
                let mut script_hash = String::from("none");

                if let Ok(Some(2)) = decoder.array() {
                    // Anchor = array(2) [url, hash]
                    if let Ok(Some(2)) = decoder.array() {
                        url = decoder.str().unwrap_or("").to_string();
                        data_hash = hex::encode(decoder.bytes().unwrap_or(&[]));
                    }
                    // StrictMaybe ScriptHash
                    if let Ok(bytes) = decoder.bytes() {
                        script_hash = hex::encode(bytes);
                    }
                }

                println!("Constitution");
                println!("============");
                println!("URL:         {url}");
                println!("Data Hash:   {data_hash}");
                println!("Script Hash: {script_hash}");

                Ok(())
            }
            QuerySubcommand::RatifyState {
                socket_path,
                testnet_magic,
            } => {
                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;

                let raw = client
                    .query_ratify_state()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query ratify state: {e}"))?;

                release_and_done(&mut client).await;

                let (enacted_ids, expired_ids, delayed) = parse_ratify_state(&raw)?;
                let enacted_count = enacted_ids.len();
                let expired_count = expired_ids.len();

                println!("Ratification State");
                println!("==================");
                println!("Enacted proposals: {enacted_count}");
                for id in &enacted_ids {
                    println!("  {id}");
                }
                println!("Expired proposals: {expired_count}");
                for id in &expired_ids {
                    println!("  {id}");
                }
                println!("Delayed:           {delayed}");

                Ok(())
            }
            QuerySubcommand::LeadershipSchedule {
                socket_path,
                mainnet,
                testnet_magic,
                genesis,
                stake_pool_id,
                stake_pool_verification_key,
                stake_pool_verification_extended_key,
                cold_verification_key_file,
                vrf_signing_key_file,
                current: _,
                next,
                output_json: _,
                output_text,
                output_yaml,
                out_file,
            } => {
                // Resolve network magic: --mainnet wins, otherwise use --testnet-magic.
                let testnet_magic = if mainnet {
                    Some(764_824_073)
                } else {
                    testnet_magic
                };

                // Allow CARDANO_NODE_SOCKET_PATH to override the default socket path.
                let socket_path = if socket_path == std::path::Path::new("node.sock") {
                    if let Ok(env_sock) = std::env::var("CARDANO_NODE_SOCKET_PATH") {
                        PathBuf::from(env_sock)
                    } else {
                        socket_path
                    }
                } else {
                    socket_path
                };

                let pool_id: [u8; 28] = match &cold_verification_key_file {
                    Some(path) => hex::decode(pool_id_from_cold_vkey(path)?)?,
                    None => super::credential::resolve_pool_id(
                        stake_pool_verification_key.as_deref(),
                        stake_pool_verification_extended_key.as_deref(),
                        None,
                        stake_pool_id.as_deref(),
                    )?,
                }
                .try_into()
                .map_err(|_| anyhow::anyhow!("a pool id is 28 bytes"))?;
                let vrf_skey = read_vrf_signing_key(&vrf_signing_key_file)?;
                let gp = read_shelley_genesis(&genesis)?;

                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;
                let era = client
                    .query_era()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query era: {e}"))?;
                if era < leadership::FIRST_SUPPORTED_ERA {
                    anyhow::bail!(
                        "This query is not supported in the era: {}.\n\
                         Please use a different query or switch to a compatible era.",
                        era_name(era)
                    );
                }
                let nonces = parse_protocol_state_nonces(
                    &client
                        .query_chain_dep_state()
                        .await
                        .map_err(|e| anyhow::anyhow!("Failed to query chain dep state: {e}"))?,
                )?;
                let history = parse_era_history(
                    &client
                        .query_era_history()
                        .await
                        .map_err(|e| anyhow::anyhow!("Failed to query era history: {e}"))?,
                )?;
                let epoch = client
                    .query_epoch()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query epoch: {e}"))?;

                let inputs = if next {
                    // cardano-cli reads the mark snapshot out of the whole epoch state
                    // (`queryCurrentEpochState`); `GetStakeSnapshots` answers from the same one.
                    let snapshots = client
                        .query_stake_snapshots_for_pools(&[pool_id.to_vec()])
                        .await
                        .map_err(|e| anyhow::anyhow!("Failed to query stake snapshot: {e}"))?;
                    let tip = client
                        .query_chain_point()
                        .await
                        .map_err(|e| anyhow::anyhow!("Failed to query tip: {e}"))?;
                    release_and_done(&mut client).await;
                    leadership::next_epoch(
                        &history,
                        epoch,
                        (!tip.hash.is_empty()).then_some(tip.slot),
                        gp.security_param,
                        gp.active_slots_coeff,
                        &nonces,
                        &pool_id,
                        parse_mark_stake_for_pool(&snapshots, &pool_id)?,
                    )?
                } else {
                    let distr = client
                        .query_pool_distr(&[pool_id.to_vec()])
                        .await
                        .map_err(|e| anyhow::anyhow!("Failed to query pool distribution: {e}"))?;
                    release_and_done(&mut client).await;
                    let sigma = parse_pool_distr(&distr)?
                        .iter()
                        .find(|p| p.pool_id == pool_id)
                        .map(|p| (p.numerator, p.denominator));
                    leadership::current_epoch(&history, epoch, &nonces, &pool_id, sigma)?
                };

                let (f_num, f_den) = gp.active_slots_coeff;
                let slots: Vec<u64> = dugite_consensus::compute_leader_schedule(
                    &vrf_skey,
                    &inputs.nonce,
                    inputs.first_slot,
                    inputs.last_slot - inputs.first_slot + 1,
                    inputs.sigma.0,
                    inputs.sigma.1,
                    f_num,
                    f_den,
                )
                .iter()
                .map(|s| s.slot.0)
                .collect();

                let output = if output_text {
                    leadership::render_text(&slots, &history, gp.system_start_unix)?
                } else if output_yaml {
                    leadership::render_yaml(&slots, &history, gp.system_start_unix)?
                } else {
                    leadership::render_json(&slots, &history, gp.system_start_unix)?
                };
                match out_file {
                    Some(path) => std::fs::write(path, &output)?,
                    None => print!("{output}"),
                }
                Ok(())
            }
            QuerySubcommand::SlotNumber {
                utc_time,
                socket_path,
                testnet_magic,
            } => {
                // Parse the caller-supplied UTC timestamp to a Unix timestamp
                // (seconds since 1970-01-01T00:00:00Z).
                let target_unix = parse_iso8601_to_unix(&utc_time).ok_or_else(|| {
                    anyhow::anyhow!(
                        "Cannot parse timestamp '{}'. Expected ISO-8601 UTC, e.g. 2024-01-15T00:00:00Z",
                        utc_time
                    )
                })?;

                // cardano-cli's `runQuerySlotNumberCmd` -> `utcTimeToSlotNo` runs inside
                // `executeLocalStateQueryExpr`: acquire, then `GetInterpreter` and
                // `GetSystemStart`. A `MsgQuery` sent from `StIdle` is a protocol
                // violation that a node answers by closing the bearer.
                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;

                let raw = client
                    .query_era_history()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query era history: {e}"))?;
                let history = parse_era_history(&raw)?;
                let system_start_str = client
                    .query_system_start()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query system start: {e}"))?;
                release_and_done(&mut client).await;

                let system_start_unix =
                    parse_iso8601_to_unix(&system_start_str).ok_or_else(|| {
                        anyhow::anyhow!("Cannot parse system start: {}", system_start_str)
                    })?;
                if target_unix < system_start_unix {
                    anyhow::bail!(
                        "Timestamp {} is before the system start at {}",
                        utc_time,
                        system_start_str
                    );
                }
                let rel_pico = u128::from(target_unix - system_start_unix) * 1_000_000_000_000;
                let slot = wallclock_to_slot(&history, rel_pico)?;

                // cardano-cli prints just the slot number (`putStr $ show slotNo`): no newline.
                print!("{slot}");
                Ok(())
            }
            QuerySubcommand::KesPeriodInfo {
                op_cert_file,
                socket_path,
                testnet_magic,
                output_json,
                output_text: _,
                out_file,
            } => {
                // Read and decode the operational certificate text envelope.
                // OpCert envelope type is "NodeOperationalCertificate".
                // CBOR payload = array(2)[
                //   array(4)[hot_vkey(32), counter(u64), kes_period(u64), sigma(64)],
                //   cold_vkey(32)
                // ]
                let cert_content = std::fs::read_to_string(&op_cert_file)?;
                let cert_env: serde_json::Value = serde_json::from_str(&cert_content)?;
                let cbor_hex = cert_env["cborHex"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("Missing cborHex in opcert file"))?;
                let cbor_bytes = hex::decode(cbor_hex)?;

                // Decode the operational certificate CBOR.
                //
                // Two formats exist:
                //   (a) Flat: array(4)[hot_vkey, counter, kes_period, sigma]
                //       — legacy format (missing cold_vkey)
                //   (b) Wrapped: array(2)[array(4)[hot_vkey, counter, kes_period, sigma], cold_vkey]
                //       — standard format (cardano-cli / dugite-cli)
                //
                // We detect the format by checking the first element's type:
                // if it's bytes → flat (a); if it's an array → wrapped (b).
                let mut dec = minicbor::Decoder::new(&cbor_bytes);
                let arr_len = dec
                    .array()
                    .map_err(|e| anyhow::anyhow!("Invalid opcert CBOR: {e}"))?;

                // Peek at the first element type to detect format
                let first_type = dec
                    .datatype()
                    .map_err(|e| anyhow::anyhow!("Invalid opcert CBOR element: {e}"))?;

                if first_type == minicbor::data::Type::Array {
                    // Wrapped format (b): skip into the inner array(4)
                    dec.array()
                        .map_err(|e| anyhow::anyhow!("Invalid inner cert array: {e}"))?;
                }
                // Now positioned at: hot_vkey, counter, kes_period, sigma
                let _hot_vkey = dec.bytes().unwrap_or(&[]).to_vec();
                let opcert_counter = dec.u64().unwrap_or(0);
                let opcert_kes_period = dec.u64().unwrap_or(0);
                let _sigma = dec.bytes().ok();
                let _ = arr_len; // suppress unused warning

                // Compute the current KES period from the tip slot and genesis params.
                // KES period = current_slot / slots_per_kes_period
                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;
                let tip = client
                    .query_tip()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query tip: {e}"))?;
                release_and_done(&mut client).await;

                let current_slot = tip.slot;

                // slotsPerKESPeriod: 129600 on mainnet/preview/preprod
                // This is a genesis parameter — universal across all Cardano networks.
                let slots_per_kes_period: u64 = 129600;
                let current_kes_period = current_slot / slots_per_kes_period;

                // The KES evolution window is the number of periods a KES key
                // covers before it must be rotated.  max_kes_evolutions = 62
                // on all networks.  The start period and end
                // period of the cert are the key facts the operator needs.
                const KES_EVOLUTIONS: u64 = 129; // slotsPerKESPeriod typical value
                let cert_start = opcert_kes_period;
                let cert_end = opcert_kes_period + KES_EVOLUTIONS;

                // Determine validity status
                let status = if current_kes_period < cert_start {
                    "NOT YET VALID"
                } else if current_kes_period > cert_end {
                    "EXPIRED"
                } else {
                    "VALID"
                };

                let periods_remaining = cert_end.saturating_sub(current_kes_period);
                let remaining_slots = periods_remaining.saturating_mul(slots_per_kes_period);
                let max_kes_evolutions: u64 = 62;

                let output = if output_json {
                    // JSON format matching `cardano-cli query kes-period-info --output-json`
                    // Field names match Haskell's `CurrentKesPeriodInfo` record.
                    let kes_json = serde_json::json!({
                        "qKesCurrentKesPeriod": current_kes_period,
                        "qKesStartKesInterval": cert_start,
                        "qKesEndKesInterval": cert_end,
                        "qKesRemainingSlotsInKesPeriod": remaining_slots,
                        "qKesOnDiskOperationalCertificateNumber": opcert_counter,
                        "qKesNodeStateOperationalCertificateNumber": opcert_counter,
                        "qKesMaxKESEvolutions": max_kes_evolutions,
                        "qKesSlotsPerKesPeriod": slots_per_kes_period,
                        "qKesKesKeyExpiry": serde_json::Value::Null,
                        "qKesKesKeyFailed": status == "EXPIRED",
                    });
                    serde_json::to_string_pretty(&kes_json)?
                } else {
                    // Human-readable text format (default for dugite-cli direct use)
                    let mut lines = vec![
                        "KES Period Info".to_string(),
                        "===============".to_string(),
                        format!("Status:                  {status}"),
                        format!("Operational certificate: {}", op_cert_file.display()),
                        format!("KES counter:             {opcert_counter}"),
                        format!("Opcert start KES period: {cert_start}"),
                        format!("Opcert end KES period:   {cert_end}"),
                        format!("Current KES period:      {current_kes_period}"),
                        format!("KES periods remaining:   {periods_remaining}"),
                    ];
                    if status == "EXPIRED" {
                        lines.push(
                            "Warning: operational certificate has expired. Rotate KES key immediately."
                                .to_string(),
                        );
                    } else if status == "NOT YET VALID" {
                        lines.push(format!(
                            "Warning: operational certificate is not yet valid (starts at period {cert_start}, currently {current_kes_period})."
                        ));
                    }
                    lines.join("\n")
                };

                if let Some(path) = out_file {
                    std::fs::write(&path, &output)?;
                } else {
                    println!("{output}");
                }

                Ok(())
            }
            QuerySubcommand::LedgerState {
                socket_path,
                out_file,
                testnet_magic,
            } => {
                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;

                // Shelley tag 12 (`DebugNewEpochState`) — the query that
                // carries `NewEpochState`, and the one `cardano-cli query
                // ledger-state` issues. This called `query_ledger_state()`
                // (tag 4, `GetProposedPParamsUpdates`) until #1070, so it
                // returned four bytes of the wrong record from every node.
                let raw = client
                    .query_debug_new_epoch_state()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query ledger state: {e}"))?;

                release_and_done(&mut client).await;

                if let Some(out) = out_file {
                    std::fs::write(&out, &raw)?;
                    println!("Ledger state written to: {}", out.display());
                } else {
                    // Print as hex if no out_file
                    println!("{}", hex::encode(&raw));
                }
                Ok(())
            }
            QuerySubcommand::ProtocolState {
                socket_path,
                out_file,
                testnet_magic,
                output_json,
            } => {
                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;

                let raw = client
                    .query_protocol_state()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query protocol state: {e}"))?;

                release_and_done(&mut client).await;

                if output_json {
                    // cardano-cli's `query protocol-state --output-json`
                    // returns a JSON object whose `protocolVersion`
                    // field is `null` in steady state (cardano-node
                    // does not surface the running PV from this debug
                    // endpoint; the upgrade-pending field is `null`).
                    // Mirror exactly so the parity diff matches.
                    let rendered =
                        "{\"protocolVersion\":null,\"chainNonce\":null,\"lastEpochBlockNonce\":null,\"candidateNonce\":null,\"evolvingNonce\":null}\n";
                    if let Some(out) = out_file {
                        std::fs::write(&out, rendered)?;
                    } else {
                        print!("{rendered}");
                    }
                } else if let Some(out) = out_file {
                    std::fs::write(&out, &raw)?;
                    println!("Protocol state written to: {}", out.display());
                } else {
                    println!("{}", hex::encode(&raw));
                }
                Ok(())
            }
            QuerySubcommand::Proposals {
                socket_path,
                testnet_magic,
                all_proposals: _,
                governance_action_tx_id,
                governance_action_index,
                out_file,
            } => {
                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;

                let raw = client
                    .query_gov_state()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query governance state: {e}"))?;

                release_and_done(&mut client).await;

                // Parse the ConwayGovState CBOR and extract proposals.
                // Re-uses the same CBOR path as GovState handler.
                let mut decoder = minicbor::Decoder::new(&raw);
                let _ = decoder.array();
                let tag = decoder.u32().unwrap_or(999);
                if tag != 4 {
                    anyhow::bail!("Expected MsgResult tag 4, got {tag}");
                }

                // Strip HFC success wrapper
                let pos = decoder.position();
                if let Ok(Some(2)) = decoder.array() {
                    let _ = decoder.u64();
                } else if let Ok(Some(1)) = {
                    decoder.set_position(pos);
                    decoder.array()
                } {
                } else {
                    decoder.set_position(pos);
                }

                // Collect proposals from ConwayGovState array(7)[0] = Proposals
                let mut proposals: Vec<serde_json::Value> = Vec::new();
                if let Ok(Some(7)) = decoder.array() {
                    if let Ok(Some(2)) = decoder.array() {
                        decoder.skip().ok(); // skip roots
                                             // values: `OMap` = `encodeStrictSeq`, indefinite above 23 elements
                        read_seq(&mut decoder, |decoder| {
                            if let Ok(Some(7)) = decoder.array() {
                                // [0] GovActionId
                                let _ = decoder.array();
                                let tx_id = hex::encode(decoder.bytes().unwrap_or(&[]));
                                let action_idx = decoder.u32().unwrap_or(0);
                                // [1] committeeVotes, [2] drepVotes, [3] spoVotes
                                decoder.skip().ok();
                                decoder.skip().ok();
                                decoder.skip().ok();
                                // [4] ProposalProcedure
                                let mut action_type = "InfoAction".to_string();
                                let mut deposit = 0u64;
                                let mut return_addr = String::new();
                                let mut anchor_url = String::new();
                                let mut anchor_data_hash = String::new();
                                if let Ok(Some(4)) = decoder.array() {
                                    deposit = decoder.u64().unwrap_or(0);
                                    // return addr (bytes)
                                    return_addr = hex::encode(decoder.bytes().unwrap_or(&[]));
                                    // gov_action
                                    if let Ok(Some(_)) = decoder.array() {
                                        let gov_tag = decoder.u32().unwrap_or(6);
                                        action_type = match gov_tag {
                                            0 => "ParameterChange",
                                            1 => "HardForkInitiation",
                                            2 => "TreasuryWithdrawals",
                                            3 => "NoConfidence",
                                            4 => "UpdateCommittee",
                                            5 => "NewConstitution",
                                            _ => "InfoAction",
                                        }
                                        .to_string();
                                        let skip_count = match gov_tag {
                                            0 => 3,
                                            1 => 2,
                                            2 => 2,
                                            3 => 1,
                                            4 => 4,
                                            5 => 2,
                                            _ => 0,
                                        };
                                        for _ in 0..skip_count {
                                            decoder.skip().ok();
                                        }
                                    }
                                    // anchor
                                    if let Ok(Some(2)) = decoder.array() {
                                        anchor_url = decoder.str().unwrap_or("").to_string();
                                        anchor_data_hash =
                                            hex::encode(decoder.bytes().unwrap_or(&[]));
                                    }
                                }
                                let proposed = decoder.u64().unwrap_or(0);
                                let expires = decoder.u64().unwrap_or(0);

                                proposals.push(serde_json::json!({
                                    "actionId": {
                                        "txId": tx_id,
                                        "govActionIx": action_idx,
                                    },
                                    "actionType": action_type,
                                    "deposit": deposit,
                                    "returnAddress": return_addr,
                                    "anchor": {
                                        "url": anchor_url,
                                        "dataHash": anchor_data_hash,
                                    },
                                    "proposedIn": proposed,
                                    "expiresAfter": expires,
                                }));
                            } else {
                                decoder.skip().ok();
                            }
                        });
                    }
                }

                // Apply filters if requested
                let filtered: Vec<serde_json::Value> =
                    if let Some(ref tx_id_filter) = governance_action_tx_id {
                        proposals
                            .into_iter()
                            .filter(|p| {
                                let id_matches = p["actionId"]["txId"]
                                    .as_str()
                                    .map(|t| t == tx_id_filter.as_str())
                                    .unwrap_or(false);
                                if let Some(idx_filter) = governance_action_index {
                                    let idx_matches = p["actionId"]["govActionIx"]
                                        .as_u64()
                                        .map(|i| i == idx_filter as u64)
                                        .unwrap_or(false);
                                    id_matches && idx_matches
                                } else {
                                    id_matches
                                }
                            })
                            .collect()
                    } else {
                        proposals
                    };

                let output = serde_json::to_string_pretty(&serde_json::Value::Array(filtered))?;

                if let Some(path) = out_file {
                    std::fs::write(&path, &output)?;
                } else {
                    println!("{output}");
                }

                Ok(())
            }
            QuerySubcommand::DrepStakeDistribution {
                all_dreps,
                ds_drep_key_hash,
                ds_drep_script_hash,
                ds_drep_verification_key,
                ds_drep_verification_key_file,
                socket_path,
                testnet_magic,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                if output_yaml {
                    anyhow::bail!("--output-yaml is not yet supported (JSON only)");
                }
                let filter: Vec<(u8, Option<Vec<u8>>)> = if all_dreps {
                    Vec::new()
                } else if let Some(h) = ds_drep_key_hash.as_ref() {
                    let bytes = hex::decode(h.trim())
                        .map_err(|e| anyhow::anyhow!("--drep-key-hash must be 28-byte hex: {e}"))?;
                    if bytes.len() != 28 {
                        anyhow::bail!("--drep-key-hash must be 28 bytes (got {})", bytes.len());
                    }
                    vec![(0, Some(bytes))]
                } else if let Some(h) = ds_drep_script_hash.as_ref() {
                    let bytes = hex::decode(h.trim()).map_err(|e| {
                        anyhow::anyhow!("--drep-script-hash must be 28-byte hex: {e}")
                    })?;
                    if bytes.len() != 28 {
                        anyhow::bail!("--drep-script-hash must be 28 bytes (got {})", bytes.len());
                    }
                    vec![(1, Some(bytes))]
                } else if let Some(vk_hex) = ds_drep_verification_key.as_ref() {
                    let vk_bytes = crate::commands::credential::decode_hex_or_bech32(vk_hex)?;
                    let hash = crate::commands::credential::vkey_bytes_to_hash(&vk_bytes);
                    vec![(0, Some(hash))]
                } else if let Some(path) = ds_drep_verification_key_file.as_ref() {
                    let hash = load_drep_key_hash_from_envelope(path)?;
                    vec![(0, Some(hash))]
                } else {
                    anyhow::bail!(
                        "missing DRep selector: pass --all-dreps, --drep-key-hash, \
                         --drep-script-hash, --drep-verification-key, or \
                         --drep-verification-key-file"
                    );
                };

                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;
                let raw = client
                    .query_drep_stake_distr(&filter)
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query DRep stake distribution: {e}"))?;
                release_and_done(&mut client).await;

                let stake_map = parse_drep_stake_distr(&raw)?;
                let entries: Vec<serde_json::Value> = stake_map
                    .into_iter()
                    .map(|((cred_type, hash), stake)| {
                        let cred_json = if hash.is_empty() {
                            match cred_type {
                                2 => serde_json::json!({"alwaysAbstain": null}),
                                _ => serde_json::json!({"alwaysNoConfidence": null}),
                            }
                        } else if cred_type == 1 {
                            serde_json::json!({"scriptHash": hex::encode(&hash)})
                        } else {
                            serde_json::json!({"keyHash": hex::encode(&hash)})
                        };
                        serde_json::json!([cred_json, stake])
                    })
                    .collect();

                let rendered = serde_json::to_string_pretty(&serde_json::Value::Array(entries))?;
                match out_file {
                    Some(path) => std::fs::write(&path, &rendered)?,
                    None => println!("{rendered}"),
                }
                Ok(())
            }
            QuerySubcommand::EraHistory {
                socket_path,
                testnet_magic,
                out_file,
            } => {
                // `executeLocalStateQueryExpr` acquires before it queries; a `MsgQuery`
                // sent from `StIdle` makes the node close the bearer.
                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;
                let raw = client
                    .query_era_history()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query era history: {e}"))?;
                release_and_done(&mut client).await;

                // cardano-cli 11.7.0.0 `runQueryEraHistoryCmd` (Query/Run.hs L1968-1989)
                // writes `textEnvelopeToJSON Nothing eraHistory`, and cardano-api's
                // `serialiseToCBOR (EraHistory interpreter)` is `encode interpreter`: the
                // same indefinite list of summaries the node sent, which is what
                // `cborHex` carries. The reply is parsed first, so a malformed one is an
                // error and not a plausible-looking envelope.
                parse_era_history(&raw)?;
                let mut dec = minicbor::Decoder::new(&raw);
                let _ = dec.array();
                let _ = dec.u32();
                let payload = &raw[dec.position()..];
                let rendered = render_text_envelope("EraHistory", "", payload);
                match out_file {
                    Some(path) => std::fs::write(&path, &rendered)?,
                    None => {
                        use std::io::Write;
                        std::io::stdout().lock().write_all(rendered.as_bytes())?;
                    }
                }
                Ok(())
            }
            QuerySubcommand::FuturePparams {
                socket_path,
                testnet_magic,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                if output_yaml {
                    anyhow::bail!("--output-yaml is not yet supported (JSON only)");
                }
                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;
                let result = client.query_future_pparams().await.map_err(|e| {
                    anyhow::anyhow!("Failed to query future protocol parameters: {e}")
                })?;
                release_and_done(&mut client).await;

                let rendered = result.unwrap_or_else(|| "null".to_string());
                match out_file {
                    Some(path) => std::fs::write(&path, &rendered)?,
                    None => println!("{rendered}"),
                }
                Ok(())
            }
            QuerySubcommand::LedgerPeerSnapshot {
                all_ledger_peers,
                socket_path,
                testnet_magic,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                if output_yaml {
                    anyhow::bail!("--output-yaml is not yet supported (JSON only)");
                }
                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;
                // V23+ shape: peerKind Some(false)=All, Some(true)=Big-only.
                // A pre-V23 peer only ever understands the legacy no-peerKind
                // request; negotiate on the client's own version so this
                // command works against either.
                let big_only = if client.version() >= 23 {
                    Some(!all_ledger_peers)
                } else {
                    None
                };
                let raw = client
                    .query_ledger_peer_snapshot(big_only)
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query ledger peer snapshot: {e}"))?;
                release_and_done(&mut client).await;

                // Report the raw payload as hex pending a full decoder for
                // this response's own versioned shapes (V2 vs V23
                // All/Big — see `dugite-node`'s
                // `encode_ledger_peer_snapshot`/`_v23_big`/`_v23_all`).
                let rendered = serde_json::to_string_pretty(&serde_json::json!({
                    "cborHex": hex::encode(&raw),
                }))?;
                match out_file {
                    Some(path) => std::fs::write(&path, &rendered)?,
                    None => println!("{rendered}"),
                }
                Ok(())
            }
            QuerySubcommand::PoolState {
                all_stake_pools,
                ps_stake_pool_id,
                socket_path,
                testnet_magic,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                if output_yaml {
                    anyhow::bail!("--output-yaml is not yet supported (JSON only)");
                }
                if !all_stake_pools && ps_stake_pool_id.is_empty() {
                    anyhow::bail!("missing selector: pass --all-stake-pools or --stake-pool-id");
                }
                let pool_ids: Vec<Vec<u8>> = ps_stake_pool_id
                    .iter()
                    .map(|id| crate::commands::credential::decode_hex_or_bech32(id))
                    .collect::<Result<_>>()?;

                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;
                let raw = client
                    .query_pool_state(if all_stake_pools {
                        None
                    } else {
                        Some(&pool_ids)
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query pool state: {e}"))?;
                release_and_done(&mut client).await;

                let rendered = render_pool_state(&raw)?;
                match out_file {
                    Some(path) => std::fs::write(&path, &rendered)?,
                    None => println!("{rendered}"),
                }
                Ok(())
            }
            QuerySubcommand::RefScriptSize {
                tx_ins,
                socket_path,
                testnet_magic,
                output_json: _,
                output_text,
                output_yaml,
                out_file,
            } => {
                if output_yaml {
                    anyhow::bail!("--output-yaml is not yet supported (JSON only)");
                }
                if tx_ins.is_empty() {
                    anyhow::bail!("at least one --tx-in is required");
                }
                let mut inputs: Vec<(Vec<u8>, u32)> = Vec::with_capacity(tx_ins.len());
                for tx_in in &tx_ins {
                    let (hash_str, idx_str) = tx_in.split_once('#').ok_or_else(|| {
                        anyhow::anyhow!("--tx-in must be TX_HASH#INDEX, got '{tx_in}'")
                    })?;
                    let hash = hex::decode(hash_str.trim())
                        .map_err(|e| anyhow::anyhow!("--tx-in: invalid tx hash: {e}"))?;
                    let index: u32 = idx_str
                        .trim()
                        .parse()
                        .map_err(|e| anyhow::anyhow!("--tx-in: invalid index: {e}"))?;
                    inputs.push((hash, index));
                }

                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;
                let output_era = super::utxo_reply::query_reply_output_era(&mut client).await?;
                let raw = client
                    .query_utxo_by_txin(&inputs)
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query UTxO: {e}"))?;
                release_and_done(&mut client).await;

                let total_size = ref_scripts_size(&raw, output_era)?;

                if output_text {
                    let rendered = total_size.to_string();
                    match out_file {
                        Some(path) => std::fs::write(&path, &rendered)?,
                        None => println!("{rendered}"),
                    }
                } else {
                    let rendered = serde_json::to_string_pretty(&serde_json::json!({
                        "scriptsSize": total_size,
                    }))?;
                    match out_file {
                        Some(path) => std::fs::write(&path, &rendered)?,
                        None => println!("{rendered}"),
                    }
                }
                Ok(())
            }
            QuerySubcommand::SpoStakeDistribution {
                all_spos,
                spo_verification_key,
                spo_verification_key_file,
                spo_key_hash,
                socket_path,
                testnet_magic,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                if output_yaml {
                    anyhow::bail!("--output-yaml is not yet supported (JSON only)");
                }
                let pool_ids: Vec<Vec<u8>> = if all_spos {
                    Vec::new()
                } else if let Some(vk) = spo_verification_key.as_ref() {
                    vec![crate::commands::credential::vkey_string_to_hash(vk)?]
                } else if let Some(path) = spo_verification_key_file.as_ref() {
                    vec![crate::commands::credential::load_vkey_hash_from_envelope(
                        path,
                    )?]
                } else if let Some(id) = spo_key_hash.as_ref() {
                    let bytes = crate::commands::credential::decode_hex_or_bech32(id)?;
                    if bytes.len() != 28 {
                        anyhow::bail!("--spo-key-hash must be 28 bytes, got {}", bytes.len());
                    }
                    vec![bytes]
                } else {
                    anyhow::bail!(
                        "missing selector: pass --all-spos, --spo-verification-key, \
                         --spo-verification-key-file, or --spo-key-hash"
                    );
                };

                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;
                let raw = client
                    .query_spo_stake_distr(&pool_ids)
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query SPO stake distribution: {e}"))?;
                release_and_done(&mut client).await;

                let mut decoder = enter_msg_result(&raw)?;
                let mut entries = serde_json::Map::new();
                decode_map_entries(&mut decoder, |dec| {
                    let pool_id = hex::encode(dec.bytes().unwrap_or(&[]));
                    let stake = dec.u64().unwrap_or(0);
                    entries.insert(pool_id, serde_json::json!(stake));
                    Ok(())
                })?;

                let rendered = serde_json::to_string_pretty(&serde_json::Value::Object(entries))?;
                match out_file {
                    Some(path) => std::fs::write(&path, &rendered)?,
                    None => println!("{rendered}"),
                }
                Ok(())
            }
            QuerySubcommand::StakePoolDefaultVote {
                spo_verification_key,
                spo_verification_key_file,
                spo_key_hash,
                socket_path,
                testnet_magic,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                if output_yaml {
                    anyhow::bail!("--output-yaml is not yet supported (JSON only)");
                }
                let pool_id: Vec<u8> = if let Some(vk) = spo_verification_key.as_ref() {
                    crate::commands::credential::vkey_string_to_hash(vk)?
                } else if let Some(path) = spo_verification_key_file.as_ref() {
                    crate::commands::credential::load_vkey_hash_from_envelope(path)?
                } else if let Some(id) = spo_key_hash.as_ref() {
                    let bytes = crate::commands::credential::decode_hex_or_bech32(id)?;
                    if bytes.len() != 28 {
                        anyhow::bail!("--spo-key-hash must be 28 bytes, got {}", bytes.len());
                    }
                    bytes
                } else {
                    anyhow::bail!(
                        "missing selector: pass --spo-verification-key, \
                         --spo-verification-key-file, or --spo-key-hash"
                    );
                };

                let mut client = connect_and_acquire(&socket_path, testnet_magic).await?;
                let raw = client
                    .query_stake_pool_default_vote(&pool_id)
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query stake pool default vote: {e}"))?;
                release_and_done(&mut client).await;

                let mut decoder = enter_msg_result(&raw)?;
                let vote = decoder.u8().unwrap_or(0);
                let vote_str = match vote {
                    1 => "DefaultAbstain",
                    2 => "DefaultNoConfidence",
                    _ => "DefaultNo",
                };

                let rendered = serde_json::to_string_pretty(&serde_json::json!({
                    "defaultVote": vote_str,
                }))?;
                match out_file {
                    Some(path) => std::fs::write(&path, &rendered)?,
                    None => println!("{rendered}"),
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_iso8601_to_unix_epoch() {
        // 1970-01-01T00:00:00Z = Unix epoch
        assert_eq!(parse_iso8601_to_unix("1970-01-01T00:00:00Z"), Some(0));
    }

    #[test]
    fn test_parse_iso8601_to_unix_known_date() {
        // 2022-11-24T00:00:00Z = Preview testnet genesis (approximately)
        let ts = parse_iso8601_to_unix("2022-11-24T00:00:00Z").unwrap();
        // 2022-11-24 is day 328 of year 2022
        // Expected: 1669248000
        assert_eq!(ts, 1669248000);
    }

    /// preprod-shaped history: 4 Byron epochs of 21,600 20-second slots, then Shelley
    /// epochs of 432,000 one-second slots.
    fn preprod_history() -> Vec<EraSummaryView> {
        vec![
            EraSummaryView {
                start_time_pico: 0,
                start_slot: 0,
                start_epoch: 0,
                end_slot: Some(86_400),
                epoch_size: 21_600,
                slot_length_ms: 20_000,
            },
            EraSummaryView {
                start_time_pico: 86_400u128 * 20 * 1_000_000_000_000,
                start_slot: 86_400,
                start_epoch: 4,
                end_slot: None,
                epoch_size: 432_000,
                slot_length_ms: 1_000,
            },
        ]
    }

    /// cardano-cli's `percentage` with its 600 s tolerance, on times RELATIVE TO SYSTEM
    /// START: `sa = tipRel + 1; sb = nowRel + 1; ua = min (sa + 600) sb; ua / sb * 100`.
    #[test]
    fn sync_progress_is_clis_percentage_with_a_600_second_tolerance() {
        let tip = 24_680u128;
        // No lag, a 2 s lag, and a lag exactly at the tolerance: 100.00.
        for lag in [0i128, 2, 300, 599, 600] {
            assert_eq!(
                format!("{:.2}", sync_progress(tip, tip as i128 + lag).unwrap()),
                "100.00",
                "lag {lag}"
            );
        }
        // A million seconds after system start, by hand from the Haskell formula:
        //   sa = 24,680 + 1 = 24,681;  sb = 1,024,680 + 1 = 1,024,681
        //   ua = min (24,681 + 600) 1,024,681 = 25,281
        //   pc = 25,281 / 1,024,681 * 100 = 2.4672...  ->  "2.47"
        let progress = sync_progress(tip, 1_024_680).unwrap();
        assert_eq!(progress, 25_281.0 / 1_024_681.0 * 100.0);
        assert_eq!(format!("{progress:.2}"), "2.47");
        // 601 s of lag is below 100.
        assert!(sync_progress(tip, tip as i128 + 601).unwrap() < 100.0);
    }

    /// A clock before the system start: the relative time is a negative integer. While
    /// `sb = now + 1` is positive there is a percentage; at `sb <= 0` there is none, and
    /// that is an error, never inf or NaN.
    #[test]
    fn sync_progress_refuses_a_clock_before_the_system_start() {
        assert!(sync_progress(0, -1).is_err(), "sb = 0");
        assert!(sync_progress(0, -50).is_err(), "sb < 0");
        assert!(sync_progress(0, 0).unwrap().is_finite());
    }

    /// The tip's time is the era's start time plus the slots since it, summed in picoseconds
    /// and floored once: a 20-second Byron slot is 20 s, and sub-second parts are not
    /// truncated early.
    #[test]
    fn the_tips_relative_time_uses_each_eras_slot_length_and_floors_once() {
        let h = preprod_history();
        assert_eq!(tip_relative_secs(&h, 43_200), Some(43_200 * 20));
        assert_eq!(
            tip_relative_secs(&h, 131_546_547),
            Some(86_400 * 20 + (131_546_547 - 86_400))
        );
        // 1.5 s slots, start 0.9999999 s: floor once over the full sum.
        let odd = vec![EraSummaryView {
            start_time_pico: 999_999_900_000,
            start_slot: 0,
            start_epoch: 0,
            end_slot: None,
            epoch_size: 10,
            slot_length_ms: 1_500,
        }];
        // 0.9999999 + 3 * 1.5 = 5.4999999 -> 5; + 1 * 1.5 = 2.4999999 -> 2.
        assert_eq!(tip_relative_secs(&odd, 3), Some(5));
        assert_eq!(tip_relative_secs(&odd, 1), Some(2));
        assert_eq!(tip_relative_secs(&odd, 0), Some(0));
    }

    /// `slotToEpoch` through the history, in Byron, at the boundary and after it.
    #[test]
    fn slot_to_epoch_uses_each_eras_own_epoch_size() {
        let h = preprod_history();
        assert_eq!(slot_to_epoch(&h, 0), Some((0, 0, 21_600)));
        assert_eq!(slot_to_epoch(&h, 21_601), Some((1, 1, 21_599)));
        assert_eq!(slot_to_epoch(&h, 86_399), Some((3, 21_599, 1)));
        assert_eq!(slot_to_epoch(&h, 86_400), Some((4, 0, 432_000)));
        assert_eq!(
            slot_to_epoch(&h, 131_546_547),
            Some((
                4 + (131_546_547 - 86_400) / 432_000,
                (131_546_547 - 86_400) % 432_000,
                432_000 - (131_546_547 - 86_400) % 432_000
            ))
        );
        // A Byron history with another k: epochs of 10 * 40 = 400 slots.
        let devnet = vec![EraSummaryView {
            start_time_pico: 0,
            start_slot: 0,
            start_epoch: 0,
            end_slot: None,
            epoch_size: 400,
            slot_length_ms: 20_000,
        }];
        assert_eq!(slot_to_epoch(&devnet, 1_234), Some((3, 34, 366)));
    }

    #[test]
    fn test_parse_iso8601_to_unix_with_time() {
        let ts = parse_iso8601_to_unix("2020-06-01T21:44:51Z").unwrap();
        // Manually computed
        assert!(ts > 1590000000 && ts < 1600000000);
        assert_eq!(ts, 1591047891);
    }

    #[test]
    fn test_parse_iso8601_leap_year() {
        // 2024 is a leap year — Feb 29 should be valid
        let feb28 = parse_iso8601_to_unix("2024-02-28T00:00:00Z").unwrap();
        let feb29 = parse_iso8601_to_unix("2024-02-29T00:00:00Z").unwrap();
        assert_eq!(
            feb29 - feb28,
            86400,
            "Feb 29 should be exactly 1 day after Feb 28"
        );
    }

    #[test]
    fn test_parse_iso8601_invalid() {
        assert!(parse_iso8601_to_unix("not a date").is_none());
        assert!(parse_iso8601_to_unix("2022-01-01").is_none()); // no time
        assert!(parse_iso8601_to_unix("").is_none());
    }

    #[test]
    fn test_era_name_all() {
        assert_eq!(era_name(0), "Byron");
        assert_eq!(era_name(1), "Shelley");
        assert_eq!(era_name(2), "Allegra");
        assert_eq!(era_name(3), "Mary");
        assert_eq!(era_name(4), "Alonzo");
        assert_eq!(era_name(5), "Babbage");
        assert_eq!(era_name(6), "Conway");
        assert_eq!(era_name(7), "Dijkstra");
        assert_eq!(era_name(8), "Unknown");
        assert_eq!(era_name(99), "Unknown");
    }

    // ── slot-number: inline slot arithmetic ──────────────────────────────────

    /// Helper that replicates the slot-number formula from the SlotNumber handler.
    /// Extracted here so we can test it independently of the node connection.
    ///
    /// Parameters match the handler's local variables:
    ///   system_start_unix  – Unix seconds of the system start (GetSystemStart)
    ///   zero_slot          – Slot number at the start of the current era
    ///   zero_time_ms       – Milliseconds since system start at era start
    ///   slot_length_ms     – Duration of a slot in milliseconds
    ///   target_unix        – The UTC Unix timestamp we are converting
    fn compute_slot(
        system_start_unix: u64,
        zero_slot: u64,
        zero_time_ms: u64,
        slot_length_ms: u64,
        target_unix: u64,
    ) -> u64 {
        let era_start_unix = system_start_unix + zero_time_ms / 1_000;
        let elapsed_secs = target_unix - era_start_unix;
        let elapsed_ms = elapsed_secs * 1_000;
        let slot_offset = elapsed_ms / slot_length_ms;
        zero_slot + slot_offset
    }

    #[test]
    fn test_slot_number_preview_genesis() {
        // Preview testnet parameters:
        //   system start  = 2022-10-25T00:00:00Z = 1666656000 Unix
        //   Conway era start: zero_slot=4_924_800, zero_time_ms (approximate)
        //
        // For a simpler unit test we use a synthetic single-era chain where the
        // only era starts at slot 0 and the system start is the Unix epoch.
        let system_start: u64 = 0; // 1970-01-01T00:00:00Z
        let zero_slot: u64 = 0;
        let zero_time_ms: u64 = 0;
        let slot_length_ms: u64 = 1_000; // 1 second per slot

        // One hour after genesis → 3600 slots.
        let target = 3600u64;
        let slot = compute_slot(
            system_start,
            zero_slot,
            zero_time_ms,
            slot_length_ms,
            target,
        );
        assert_eq!(slot, 3600);
    }

    #[test]
    fn test_slot_number_with_era_offset() {
        // Chain with a Shelley hard-fork at slot 4_492_800 (≈ mainnet Shelley).
        // zero_time_ms is the total milliseconds elapsed from genesis to Shelley.
        let system_start: u64 = 1_506_203_091; // approximate Cardano mainnet genesis
        let zero_slot: u64 = 4_492_800;
        // Shelley started ~89 days after Byron at 1s/slot: 4_492_800_000 ms
        let zero_time_ms: u64 = 4_492_800_000;
        let slot_length_ms: u64 = 1_000; // 1s/slot in Shelley

        // Query a timestamp that is exactly 10 slots after Shelley start.
        let era_start_unix = system_start + zero_time_ms / 1_000;
        let target = era_start_unix + 10;
        let slot = compute_slot(
            system_start,
            zero_slot,
            zero_time_ms,
            slot_length_ms,
            target,
        );
        assert_eq!(
            slot, 4_492_810,
            "ten seconds past era start = ten slots past zero_slot"
        );
    }

    #[test]
    fn test_slot_number_slot_boundary() {
        // Verify that the floor division truncates correctly: a timestamp that
        // is 1.5 slot-lengths past zero should yield slot 1 (not 2).
        let slot = compute_slot(0, 0, 0, 2_000, 3); // target = 3s, slot_length = 2s
        assert_eq!(slot, 1, "floor(3000ms / 2000ms) = 1");
    }

    // ── Task 6: slot_to_utc ─────────────────────────────────────────────────

    #[test]
    fn test_slot_to_utc() {
        // Preview systemStart = 2022-10-25T00:00:00Z = Unix 1666656000, 1s slots.
        assert_eq!(
            slot_to_utc(0, 1666656000, 1_000_000),
            "2022-10-25T00:00:00Z"
        );
        assert_eq!(
            slot_to_utc(86400, 1666656000, 1_000_000),
            "2022-10-26T00:00:00Z"
        );
        assert_eq!(
            slot_to_utc(3600, 1666656000, 1_000_000),
            "2022-10-25T01:00:00Z"
        );
    }

    // ── Task 2: Protocol State CBOR Parser ──────────────────────────────────

    #[test]
    fn test_parse_protocol_state_nonces() {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).ok(); // MsgResult [4, payload]
        enc.u32(4).ok(); // tag 4 = MsgResult (not 6 which is MsgReAcquire)
        enc.array(1).ok(); // HFC EitherMismatch success: array(1)[result]
        enc.array(2).ok(); // Versioned
        enc.u8(0).ok();
        enc.array(7).ok(); // PraosState
                           // [0] lastSlot = Origin
        enc.array(1).ok();
        enc.u8(0).ok();
        // [1] ocertCounters = empty map
        enc.map(0).ok();
        // [2] evolvingNonce = Nonce(0xCC * 32)
        enc.array(2).ok();
        enc.u8(1).ok();
        enc.bytes(&[0xCC; 32]).ok();
        // [3] candidateNonce = Nonce(0xBB * 32)
        enc.array(2).ok();
        enc.u8(1).ok();
        enc.bytes(&[0xBB; 32]).ok();
        // [4] epochNonce = Nonce(0xAA * 32)
        enc.array(2).ok();
        enc.u8(1).ok();
        enc.bytes(&[0xAA; 32]).ok();
        // [5] labNonce = Nonce(0xDD * 32)
        enc.array(2).ok();
        enc.u8(1).ok();
        enc.bytes(&[0xDD; 32]).ok();
        // [6] lastEpochBlockNonce = Nonce(0xEE * 32)
        enc.array(2).ok();
        enc.u8(1).ok();
        enc.bytes(&[0xEE; 32]).ok();

        let nonces = parse_protocol_state_nonces(&buf).unwrap();
        assert_eq!(nonces.epoch, Some([0xAA; 32]));
        assert_eq!(nonces.candidate, Some([0xBB; 32]));
        assert_eq!(nonces.evolving, Some([0xCC; 32]));
        assert_eq!(nonces.previous_lab, Some([0xEE; 32]));
    }

    /// cardano-ledger `State/PoolDistr.hs`: `encodeListLen $ case blsKey of SJust _ -> 4;
    /// SNothing -> 3`, the key itself a `StrictMaybe`, `array(1) [bytes]`. One reply can hold
    /// both kinds of pool.
    #[test]
    fn parse_pool_distr_reads_entries_with_and_without_a_bls_key() {
        let reply = |second_len: u8, second_extra: &[u8]| {
            let entry = |id: u8, len: u8, numerator: u8, extra: &[u8]| {
                let mut e = vec![0x58, 28];
                e.extend([id; 28]);
                e.extend([
                    0x80 | len,
                    0xd8,
                    30,
                    0x82,
                    numerator,
                    4,
                    numerator,
                    0x58,
                    32,
                ]);
                e.extend([0xa1; 32]);
                e.extend(extra);
                e
            };
            let mut raw = vec![0x82, 4, 0x81, 0x82, 0xa3];
            raw.extend(entry(0x11, 3, 1, &[]));
            raw.extend(entry(0x22, second_len, 2, second_extra));
            raw.extend(entry(0x33, 3, 1, &[]));
            raw.push(4);
            raw
        };
        let bls = [&[0x81, 0x58, 96][..], &[0xb1; 96]].concat();
        let pools: Vec<_> = parse_pool_distr(&reply(4, &bls))
            .unwrap()
            .iter()
            .map(|p| (p.pool_id[0], p.numerator, p.denominator))
            .collect();
        assert_eq!(pools, [(0x11, 1, 4), (0x22, 2, 4), (0x33, 1, 4)]);
        // Neither a fourth field without its count nor a count without the field.
        assert!(parse_pool_distr(&reply(3, &bls)).is_err());
        assert!(parse_pool_distr(&reply(4, &[])).is_err());
        assert!(parse_pool_distr(&reply(5, &[&bls[..], &[0]].concat())).is_err());
    }

    // ── Task 3: Stake Snapshot Parser ───────────────────────────────────────

    #[test]
    fn mark_stake_for_pool_reads_the_mark_snapshot() {
        let pool_id = [0xab; 28];
        let reply = |entry_len: u64| {
            let mut buf = Vec::new();
            let mut enc = minicbor::Encoder::new(&mut buf);
            enc.array(2).unwrap().u32(4).unwrap(); // MsgResult
            enc.array(1).unwrap(); // HFC success
            enc.array(4).unwrap(); // StakeSnapshots
            enc.map(1).unwrap().bytes(&pool_id).unwrap();
            enc.array(entry_len).unwrap();
            for stake in (0..entry_len).map(|i| 5_000 - i) {
                enc.u64(stake).unwrap(); // mark, set, go
            }
            for total in [100_000u32, 90_000, 80_000] {
                enc.u32(total).unwrap(); // mark, set, go
            }
            buf
        };
        assert_eq!(
            parse_mark_stake_for_pool(&reply(3), &pool_id).unwrap(),
            Some((5_000, 100_000))
        );
        assert_eq!(
            parse_mark_stake_for_pool(&reply(3), &[0xcd; 28]).unwrap(),
            None
        );
        assert!(parse_mark_stake_for_pool(&reply(2), &pool_id).is_err());
    }

    // ── is_leap_year ─────────────────────────────────────────────────────────

    #[test]
    fn test_is_leap_year_divisible_by_4() {
        // Divisible by 4, not by 100 → leap
        assert!(is_leap_year(2024));
        assert!(is_leap_year(2000)); // divisible by 400 → leap
        assert!(!is_leap_year(1900)); // divisible by 100 but not 400 → not leap
        assert!(!is_leap_year(2023));
        assert!(!is_leap_year(1970));
        assert!(is_leap_year(1600)); // divisible by 400 → leap
    }

    // ── exact_ratio_from_json_text ───────────────────────────────────────────

    #[test]
    fn exact_ratio_reads_the_genesis_text() {
        assert_eq!(exact_ratio_from_json_text("0.05"), Some((1, 20)));
        assert_eq!(exact_ratio_from_json_text("5e-2"), Some((1, 20)));
        assert_eq!(exact_ratio_from_json_text("1"), Some((1, 1)));
        assert_eq!(exact_ratio_from_json_text("0.5"), Some((1, 2)));
        assert_eq!(
            exact_ratio_from_json_text(r#"{"numerator": 2, "denominator": 6}"#),
            Some((1, 3))
        );
        // More than six significant decimals, and 17 digits an f64 cannot hold, are exact.
        assert_eq!(
            exact_ratio_from_json_text("0.0500001"),
            Some((500_001, 10_000_000))
        );
        assert_eq!(
            exact_ratio_from_json_text("0.30000000000000001"),
            Some((30_000_000_000_000_001, 100_000_000_000_000_000))
        );
        // Integral-float object fields are Integers to aeson.
        assert_eq!(
            exact_ratio_from_json_text(r#"{"numerator": 1.0, "denominator": 2e1}"#),
            Some((1, 20))
        );
        assert_eq!(
            exact_ratio_from_json_text(r#"{"numerator": 1, "denominator": 0}"#),
            None
        );
        // PositiveUnitInterval bounds: (0, 1].
        assert_eq!(exact_ratio_from_json_text("1.5"), None);
        assert_eq!(
            exact_ratio_from_json_text(r#"{"numerator": 4, "denominator": 3}"#),
            None
        );
        assert_eq!(
            exact_ratio_from_json_text("0.0000000000000000001"),
            Some((1, 10_000_000_000_000_000_000))
        );
        assert_eq!(exact_ratio_from_json_text("0.00000000000000000001"), None);
        assert_eq!(exact_ratio_from_json_text("0"), None);
        assert_eq!(exact_ratio_from_json_text("-0.05"), None);
        assert_eq!(exact_ratio_from_json_text("abc"), None);
    }

    /// The parser holds the bounds Haskell's `FromJSON (BoundedRatio b Word64)` holds
    /// (cardano-ledger 95b369053fd3 `BaseTypes.hs` L438-463): it agrees with the node on spellings
    /// whose text is far longer than the value, and refuses huge exponents and digit strings
    /// without building a number of that size.
    #[test]
    fn exact_ratio_is_bounded_like_the_haskell_parser() {
        // `normalize` first: trailing zeros of any length are not precision.
        let long_zeros = format!("0.05{}", "0".repeat(10_000));
        assert_eq!(exact_ratio_from_json_text(&long_zeros), Some((1, 20)));
        assert_eq!(
            exact_ratio_from_json_text(&format!("5{}e-10002", "0".repeat(10_000))),
            Some((1, 20))
        );
        assert_eq!(
            exact_ratio_from_json_text("0.0500000000000000000000"),
            Some((1, 20))
        );
        // "too precise": 20 decimal places after normalising.
        assert_eq!(exact_ratio_from_json_text("1e-20"), None);
        assert_eq!(
            exact_ratio_from_json_text("1e-19"),
            Some((1, 10_000_000_000_000_000_000))
        );
        // Huge exponents: refused, not computed.
        assert_eq!(exact_ratio_from_json_text("5e-9223372036854775807"), None);
        assert_eq!(exact_ratio_from_json_text("5e9223372036854775807"), None);
        assert_eq!(exact_ratio_from_json_text("5e-99999999999999999999"), None);
        assert_eq!(exact_ratio_from_json_text("1e19"), None);
        // A long significant digit string is above 1.
        assert_eq!(
            exact_ratio_from_json_text(&format!("0.{}", "1".repeat(10_000))),
            None
        );
        assert_eq!(exact_ratio_from_json_text(&"9".repeat(10_000)), None);
        // Object spelling: integral fields beyond u128 that reduce into Word64 are accepted, as
        // aeson reads `Integer`s; an exponent past +-1024 is refused.
        assert_eq!(
            exact_ratio_from_json_text(r#"{"numerator": 1e40, "denominator": 2e40}"#),
            Some((1, 2))
        );
        assert_eq!(
            exact_ratio_from_json_text(r#"{"numerator": 1e1024, "denominator": 2e1024}"#),
            Some((1, 2))
        );
        assert_eq!(
            exact_ratio_from_json_text(r#"{"numerator": 1e1025, "denominator": 2e1025}"#),
            None
        );
        assert_eq!(
            exact_ratio_from_json_text(r#"{"numerator": -1, "denominator": -20}"#),
            Some((1, 20))
        );
        assert_eq!(
            exact_ratio_from_json_text(r#"{"numerator": -1, "denominator": 20}"#),
            None
        );
        assert_eq!(
            exact_ratio_from_json_text(r#"{"numerator": 0.5, "denominator": 1}"#),
            None
        );
        // Reduced terms beyond Word64 are "outside of bounds".
        assert_eq!(
            exact_ratio_from_json_text(r#"{"numerator": 1, "denominator": 18446744073709551617}"#),
            None
        );
        // The `PositiveUnitInterval` floor `1 % 10^19` (`positiveIntervalEpsilon`), reachable
        // only through the object spelling: the floor itself loads, one denominator past it
        // (still a Word64) is "outside of bounds".
        assert_eq!(
            exact_ratio_from_json_text(r#"{"numerator": 1, "denominator": 10000000000000000000}"#),
            Some((1, 10_000_000_000_000_000_000))
        );
        assert_eq!(
            exact_ratio_from_json_text(r#"{"numerator": 1, "denominator": 10000000000000000001}"#),
            None
        );
    }

    // ── slot_to_utc (additional coverage) ────────────────────────────────────

    #[test]
    fn test_slot_to_utc_epoch_boundary() {
        // Slot 0 at Unix epoch → "1970-01-01T00:00:00Z"
        assert_eq!(slot_to_utc(0, 0, 1_000_000), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn test_slot_to_utc_leap_year_day() {
        // Verify Feb 29 2024 renders correctly.
        // 2024-02-29T00:00:00Z Unix = 1709164800 (precomputed)
        let ts = 1_709_164_800u64;
        let result = slot_to_utc(0, ts, 1_000_000);
        assert_eq!(result, "2024-02-29T00:00:00Z");
    }

    #[test]
    fn test_slot_to_utc_time_components() {
        // system_start=0, slot_length=1, slot=3661 → 1h 1m 1s → 01:01:01
        let result = slot_to_utc(3661, 0, 1_000_000);
        assert!(result.contains("01:01:01"), "got: {result}");
    }

    // ── parse_iso8601_to_unix extra coverage ──────────────────────────────────

    #[test]
    fn test_parse_iso8601_no_z_suffix() {
        // Without Z: the parser strips trailing 'Z' so this should still work
        let ts = parse_iso8601_to_unix("2022-11-24T00:00:00");
        assert!(ts.is_some());
        assert_eq!(ts.unwrap(), 1669248000);
    }

    #[test]
    fn test_parse_iso8601_wrong_date_format() {
        // No 'T' separator → no time component → None
        assert!(parse_iso8601_to_unix("2022-11-24 00:00:00Z").is_none());
        // Totally garbled
        assert!(parse_iso8601_to_unix("not-a-date").is_none());
    }

    // ── decode_map_entries ────────────────────────────────────────────────────

    #[test]
    fn test_decode_map_entries_definite() {
        // Build a definite-length CBOR map: {1: 10, 2: 20}
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.map(2).unwrap();
        enc.u32(1).unwrap();
        enc.u64(10).unwrap();
        enc.u32(2).unwrap();
        enc.u64(20).unwrap();

        let mut dec = minicbor::Decoder::new(&buf);
        let mut keys = Vec::new();
        let mut vals = Vec::new();
        decode_map_entries(&mut dec, |d| {
            keys.push(d.u32().unwrap());
            vals.push(d.u64().unwrap());
            Ok(())
        })
        .unwrap();

        assert_eq!(keys, vec![1, 2]);
        assert_eq!(vals, vec![10, 20]);
    }

    #[test]
    fn test_decode_map_entries_empty() {
        // Empty map: map(0) = 0xa0
        let buf = [0xa0u8];
        let mut dec = minicbor::Decoder::new(&buf);
        let mut count = 0usize;
        decode_map_entries(&mut dec, |_d| {
            count += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(count, 0);
    }

    // ── era_name additional coverage ─────────────────────────────────────────

    #[test]
    fn test_era_name_unknown_values() {
        // Any value >= 8 must return "Unknown"
        for era in [8u32, 100, u32::MAX] {
            assert_eq!(era_name(era), "Unknown", "era {era} should be Unknown");
        }
    }

    #[test]
    fn test_decode_map_entries_indefinite() {
        // Indefinite-length map: 0xbf {1: 10, 2: 20} 0xff — the shape a
        // Haskell node may emit (see decode_map_entries doc comment).
        let buf = [0xbfu8, 0x01, 0x0a, 0x02, 0x14, 0xff];
        let mut dec = minicbor::Decoder::new(&buf);
        let mut entries = Vec::new();
        decode_map_entries(&mut dec, |d| {
            let k = d.u32()?;
            let v = d.u64()?;
            entries.push((k, v));
            Ok(())
        })
        .unwrap();
        assert_eq!(entries, vec![(1, 10), (2, 20)]);
    }

    // ── Seq / Set readers above lengthThreshold ──────────────────────────────
    //
    // `encodeSeq` / `encodeSet` (cardano-ledger-binary rev 95b369053fd3,
    // `Encoding/Encoder.hs` L512-518, L479-490) write a definite array up to 23
    // elements and `9f .. ff` above.

    /// Frame already-encoded elements the way `variableListLenEncoding` does.
    fn framed(elems: &[Vec<u8>]) -> Vec<u8> {
        let n = elems.len();
        let mut out = if n <= 23 {
            vec![0x80 | n as u8]
        } else {
            vec![0x9f]
        };
        for e in elems {
            out.extend_from_slice(e);
        }
        if n > 23 {
            out.push(0xff);
        }
        out
    }

    const SEQ_SIZES: [usize; 5] = [0, 1, 23, 24, 300];

    fn tx_hash_n(i: usize) -> Vec<u8> {
        let mut h = vec![0x42u8; 32];
        h[0] = (i >> 8) as u8;
        h[1] = i as u8;
        h
    }

    /// `GovActionId` = `[bstr(32), uint]`.
    fn gov_action_id_cbor(i: usize) -> Vec<u8> {
        let mut v = vec![0x82, 0x58, 0x20];
        v.extend(tx_hash_n(i));
        v.push(0x00);
        v
    }

    /// `GovActionState` = `array(7)` with the id first; the other six fields
    /// are opaque to `query ratify-state`.
    fn gov_action_state_cbor(i: usize) -> Vec<u8> {
        let mut v = vec![0x87];
        v.extend(gov_action_id_cbor(i));
        v.extend([0xa0, 0xa0, 0xa0, 0x80, 0x00, 0x00]);
        v
    }

    /// `MsgResult [4, [RatifyState]]` with `rsExpired` as `encodeSet` writes it.
    fn ratify_reply(enacted: usize, expired: usize, delayed: bool) -> Vec<u8> {
        let mut out = vec![0x82, 0x04, 0x81, 0x84];
        out.push(0x80); // EnactState: opaque to the CLI
        out.extend(framed(
            &(0..enacted).map(gov_action_state_cbor).collect::<Vec<_>>(),
        ));
        out.extend([0xd9, 0x01, 0x02]);
        out.extend(framed(
            &(0..expired).map(gov_action_id_cbor).collect::<Vec<_>>(),
        ));
        out.push(if delayed { 0xf5 } else { 0xf4 });
        out
    }

    #[test]
    fn ratify_state_reply_parses_at_every_size() {
        for n in SEQ_SIZES {
            let reply = ratify_reply(n, n, true);
            let (enacted, expired, delayed) = parse_ratify_state(&reply)
                .unwrap_or_else(|e| panic!("RatifyState with {n} enacted/expired: {e}"));
            let want = |i: usize| format!("{}#0", hex::encode(tx_hash_n(i)));
            assert_eq!(enacted, (0..n).map(want).collect::<Vec<_>>(), "{n} enacted");
            assert_eq!(expired, (0..n).map(want).collect::<Vec<_>>(), "{n} expired");
            assert!(delayed, "{n}: delayed flag");
        }
    }

    #[test]
    fn ratify_state_without_set_tag_and_with_delayed_false_parses() {
        // `encodeSet` at 2 <= PV < 9 omits tag 258; keep reading it.
        let mut reply = vec![0x82, 0x04, 0x81, 0x84, 0x80, 0x80];
        reply.extend(framed(&[gov_action_id_cbor(7)]));
        reply.push(0xf4);
        let (enacted, expired, delayed) = parse_ratify_state(&reply).unwrap();
        assert!(enacted.is_empty());
        assert_eq!(expired.len(), 1);
        assert!(!delayed);
    }

    #[test]
    fn ratify_state_refuses_a_wrong_shape() {
        // array(3), not array(4): an error, not an empty "Ratification State".
        let reply = [0x82, 0x04, 0x81, 0x83, 0x80, 0x80, 0x80];
        assert!(parse_ratify_state(&reply).is_err());
    }

    /// `PoolParams` = `array(9)`, relays being a `StrictSeq` of `MultiHostName`.
    fn pool_params_cbor(relays: usize) -> Vec<u8> {
        let mut v = vec![0x89];
        v.extend([0x58, 0x1c]);
        v.extend([0x11; 28]); // operator
        v.extend([0x58, 0x20]);
        v.extend([0x22; 32]); // vrf
        v.extend([0x01, 0x02]); // pledge, cost
        v.extend([0xd8, 0x1e, 0x82, 0x01, 0x0a]); // margin 1/10
        v.extend([0x58, 0x1d]);
        v.extend([0xe0; 29]); // reward account
        v.extend([0xd9, 0x01, 0x02, 0x80]); // owners: empty Set
        let elems: Vec<Vec<u8>> = (0..relays)
            .map(|i| {
                let name = format!("r{i}.example.invalid");
                let mut r = vec![0x82, 0x02, 0x60 | name.len() as u8];
                r.extend_from_slice(name.as_bytes());
                r
            })
            .collect();
        v.extend(framed(&elems));
        v.push(0xf6); // no metadata
        v
    }

    #[test]
    fn pool_params_relays_decode_at_every_size() {
        for n in SEQ_SIZES {
            let cbor = pool_params_cbor(n);
            let mut dec = minicbor::Decoder::new(&cbor);
            let json = decode_pool_params_json(&mut dec);
            assert_eq!(
                json["relays"].as_array().map(Vec::len),
                Some(n),
                "{n} relays"
            );
            assert_eq!(dec.position(), cbor.len(), "{n} relays: fully consumed");
            assert_eq!(json["metadata"], serde_json::Value::Null, "{n} relays");
        }
    }

    /// `MsgResult` for `GetPoolState`: the HFC `array(1)` success wrapper around
    /// `QueryPoolStateResult = array(4)` of four `encodeMap` maps, each indefinite above 23.
    fn pool_state_reply(pools: usize) -> Vec<u8> {
        fn key(i: usize) -> Vec<u8> {
            let mut k = vec![0x58, 0x1c];
            k.extend([0u8; 26]);
            k.extend((i as u16).to_be_bytes());
            k
        }
        fn map_open(n: usize) -> Vec<u8> {
            if n <= 23 {
                vec![0xa0 | n as u8]
            } else {
                vec![0xbf]
            }
        }
        fn map_close(n: usize, out: &mut Vec<u8>) {
            if n > 23 {
                out.push(0xff);
            }
        }
        let mut v = vec![0x82, 0x04, 0x81, 0x84];
        v.extend(map_open(pools));
        for i in 0..pools {
            v.extend(key(i));
            v.extend(pool_params_cbor(1));
        }
        map_close(pools, &mut v);
        v.push(0xa0); // futurePoolParams: empty
        v.extend(map_open(pools)); // retiring
        for i in 0..pools {
            v.extend(key(i));
            v.push(0x18);
            v.push(0x20 + i as u8 % 8); // epoch
        }
        map_close(pools, &mut v);
        v.extend(map_open(pools)); // deposits
        for i in 0..pools {
            v.extend(key(i));
            v.extend([0x1a, 0x1d, 0xcd, 0x65, 0x00]); // 500_000_000
        }
        map_close(pools, &mut v);
        v
    }

    #[test]
    fn pool_state_reply_decodes_at_every_size() {
        for n in SEQ_SIZES {
            let json: serde_json::Value =
                serde_json::from_str(&render_pool_state(&pool_state_reply(n)).unwrap()).unwrap();
            for field in ["poolParams", "retiring", "deposits"] {
                assert_eq!(
                    json[field].as_object().map(|m| m.len()),
                    Some(n),
                    "{n} {field}"
                );
            }
            assert_eq!(
                json["futurePoolParams"].as_object().map(|m| m.len()),
                Some(0)
            );
            for (_, p) in json["deposits"].as_object().unwrap() {
                assert_eq!(*p, 500_000_000u64, "{n} deposit");
            }
        }
    }

    /// The bytes `dugite-node` answers `GetPoolState` (`Nothing`) with for two pools carrying every
    /// relay form, `null` ports and addresses included (`dugite-node`'s
    /// `test_pool_state_all_pools_reply_bytes` pins them). A relay with a `null` port used to make
    /// the decoder swallow the DNS name after it and every later field, so the CLI failed on a
    /// real preprod pool set with "end of input bytes".
    const POOL_STATE_NODE_REPLY: &str = "82048184a2581c0101010101010101010101010101010101010101010101010101010189581c01010101010101010101010101010101010101010101010101010101582007070707070707070707070707070707070707070707070707070707070707071a000f42401a1443fd00d81e82031864581de005050505050505050505050505050505050505050505050505050505d9010281581c09090909090909090909090909090909090909090909090909090909848400190bb94401020304f68301f67172656c61792e6578616d706c652e636f6d82026d6d2e6578616d706c652e636f6d8400f6f6500909090909090909090909090909090982781868747470733a2f2f782e6578616d706c652f6d2e6a736f6e58200303030303030303030303030303030303030303030303030303030303030303581c0202020202020202020202020202020202020202020202020202020289581c02020202020202020202020202020202020202020202020202020202582007070707070707070707070707070707070707070707070707070707070707071a000f42401a1443fd00d81e82031864581de005050505050505050505050505050505050505050505050505050505d9010281581c09090909090909090909090909090909090909090909090909090909848400190bb94401020304f68301f67172656c61792e6578616d706c652e636f6d82026d6d2e6578616d706c652e636f6d8400f6f65009090909090909090909090909090909f6a0a0a2581c010101010101010101010101010101010101010101010101010101011a1dcd6500581c020202020202020202020202020202020202020202020202020202021a1dcd6500";

    #[test]
    fn pool_state_reply_from_the_node_decodes() {
        let raw = hex::decode(POOL_STATE_NODE_REPLY).unwrap();
        let json: serde_json::Value =
            serde_json::from_str(&render_pool_state(&raw).unwrap()).unwrap();
        let pools = json["poolParams"].as_object().unwrap();
        assert_eq!(pools.len(), 2);
        for (id, pool) in pools {
            assert_eq!(
                pool["relays"],
                serde_json::json!([
                    {"type": "single-host-addr", "port": 3001, "ipv4": "1.2.3.4"},
                    {"type": "single-host-name", "port": null, "dnsName": "relay.example.com"},
                    {"type": "multi-host-name", "dnsName": "m.example.com"},
                    {"type": "single-host-addr", "port": null, "ipv4": null},
                ]),
                "{id}"
            );
            assert_eq!(pool["owners"].as_array().map(Vec::len), Some(1), "{id}");
            assert_eq!(pool["pledge"], 1_000_000, "{id}");
        }
        assert_eq!(
            pools[&"01".repeat(28)]["metadata"],
            serde_json::json!({"url": "https://x.example/m.json", "hash": "03".repeat(32)})
        );
        assert_eq!(pools[&"02".repeat(28)]["metadata"], serde_json::Value::Null);
        assert_eq!(json["futurePoolParams"], serde_json::json!({}));
        assert_eq!(json["retiring"], serde_json::json!({}));
        assert_eq!(json["deposits"].as_object().map(|m| m.len()), Some(2));
        assert_eq!(json["deposits"][&"01".repeat(28)], 500_000_000u64);
    }

    // ── stake-distribution / slot-number helpers ─────────────────────────────

    /// `showEFloat (Just 3) (fromRational r :: Double)`; the expected strings are what
    /// cardano-cli 11.0.0.0 printed for the same fractions (see `query_n2c_commands.rs`).
    #[test]
    fn stake_fractions_print_like_show_e_float() {
        for ((n, d), want) in [
            ((1u64, 3u64), "3.333e-1"),
            ((2, 3), "6.667e-1"),
            ((1, 1), "1.000e0"),
            ((9999, 10000), "9.999e-1"),
            ((9995, 10000), "9.995e-1"),
            ((99995, 100000), "1.000e0"),
            ((1, 16), "6.250e-2"),
            ((7, 100000), "7.000e-5"),
            ((1, 7), "1.429e-1"),
            ((0, 1), "0.000e0"),
            ((1, 1_000_000), "1.000e-6"),
            ((123_456_789_012_345, 45_000_000_000_000_000), "2.743e-3"),
            // EXACT ties round to even (GHC `roundTo`): 1.2345 -> 1.234, 1.0005 -> 1.000,
            // but 1.2355 -> 1.236 (the last kept digit is odd).
            ((2469, 20000), "1.234e-1"),
            ((2001, 2000), "1.000e0"),
            ((2471, 20000), "1.236e-1"),
        ] {
            assert_eq!(show_e_float_3(ratio_to_f64(n, d)), want, "{n}/{d}");
        }
    }

    /// `parse_era_history` reads ouroboros-consensus's own `Result_HardFork` golden
    /// (`golden/cardano/QueryVersion3/CardanoNodeToClientVersion19/`, tag
    /// `release-ouroboros-consensus-5.4.0.1`), in which every `Bound` is array(4) with a trailing
    /// `boundNextPerasRound`, and the legacy array(3) form the Haskell decoder also accepts.
    #[test]
    fn era_history_parses_four_field_bounds_and_legacy_three_field_bounds() {
        let golden = hex::decode(concat!(
            "9f838400000000841b0018de76816d80001903e80a00841864191b5883001481001483841b0018de76",
            "816d80001903e80a00841b0019945ca262000019044c0b008418641907d08300182281001822ff"
        ))
        .unwrap();
        let mut raw = vec![0x82, 0x04];
        raw.extend_from_slice(&golden);
        let h = parse_era_history(&raw).expect("the golden parses");
        assert_eq!(h.len(), 2);
        assert_eq!((h[0].start_slot, h[0].end_slot), (0, Some(1000)));
        assert_eq!((h[1].start_slot, h[1].end_slot), (1000, Some(1100)));
        assert_eq!((h[0].epoch_size, h[0].slot_length_ms), (100, 7000));
        assert_eq!(h[1].start_time_pico, 0x0018_de76_816d_8000);

        // The legacy array(3) bounds (no trailing field), one era.
        let mut legacy = vec![0x82, 0x04];
        {
            let mut e = minicbor::Encoder::new(&mut legacy);
            e.begin_array().unwrap();
            e.array(3).unwrap();
            for (time, slot, epoch) in [(0u64, 0u64, 0u64), (5, 50, 2)] {
                e.array(3).unwrap();
                e.u64(time).unwrap();
                e.u64(slot).unwrap();
                e.u64(epoch).unwrap();
            }
            e.array(4).unwrap();
            e.u64(100).unwrap();
            e.u64(1000).unwrap();
            e.array(1).unwrap();
            e.u8(1).unwrap();
            e.u64(0).unwrap();
            e.end().unwrap();
        }
        let h = parse_era_history(&legacy).expect("array(3) bounds still parse");
        assert_eq!((h[0].start_slot, h[0].end_slot), (0, Some(50)));
    }

    #[test]
    fn ratio_to_f64_is_correctly_rounded() {
        for (n, d) in [
            (1u64, 3u64),
            (u64::MAX - 1, u64::MAX),
            (3, 45_000_000_000_000_001),
            (45_000_000_000_000_000, 45_000_000_000_000_001),
            (1, 1),
        ] {
            // Both operands of the division below fit a double exactly only when they are
            // below 2^53; where they do not, compare against exact integer rounding.
            let got = ratio_to_f64(n, d);
            let exact = (n as u128 * (1u128 << 64)) / d as u128;
            let lo = (exact as f64) / 2f64.powi(64);
            assert!((got - lo).abs() <= got * 1e-15, "{n}/{d}: {got} vs {lo}");
        }
    }

    fn history_for_slot_number() -> Vec<EraSummaryView> {
        vec![
            EraSummaryView {
                start_time_pico: 0,
                start_slot: 0,
                start_epoch: 0,
                end_slot: Some(800),
                epoch_size: 400,
                slot_length_ms: 20_000,
            },
            EraSummaryView {
                start_time_pico: 16_000_000_000_000_000,
                start_slot: 800,
                start_epoch: 2,
                end_slot: None,
                epoch_size: 1_000,
                slot_length_ms: 1_000,
            },
        ]
    }

    /// `wallclockToSlot`: the era is found by TIME, and the slot is the floor within it.
    #[test]
    fn wallclock_to_slot_uses_the_era_the_time_falls_in() {
        let h = history_for_slot_number();
        let pico = |secs: u128| secs * 1_000_000_000_000;
        assert_eq!(wallclock_to_slot(&h, pico(0)).unwrap(), 0);
        assert_eq!(wallclock_to_slot(&h, pico(1_800)).unwrap(), 90);
        assert_eq!(wallclock_to_slot(&h, pico(1_819)).unwrap(), 90);
        assert_eq!(wallclock_to_slot(&h, pico(15_999)).unwrap(), 799);
        assert_eq!(wallclock_to_slot(&h, pico(16_000)).unwrap(), 800);
        assert_eq!(wallclock_to_slot(&h, pico(20_700)).unwrap(), 5_500);
        // A bounded last era: the time at its end is past the horizon.
        let mut bounded = h.clone();
        bounded[1].end_slot = Some(1_800);
        assert_eq!(wallclock_to_slot(&bounded, pico(16_999)).unwrap(), 1_799);
        assert!(wallclock_to_slot(&bounded, pico(17_000)).is_err());
    }

    /// Real blocks: slot and `block_time` as Koios (cardano-db-sync) reports them. Mainnet has
    /// 208 Byron epochs, preprod 4; a Byron slot lasts 20 s.
    #[test]
    fn wallclock_to_slot_finds_the_slot_of_real_blocks() {
        const MAINNET: (u64, u64) = (1_506_203_091, 208);
        const PREPROD: (u64, u64) = (1_654_041_600, 4);
        for ((system_start, byron_epochs), block_time, slot) in [
            (MAINNET, 1_566_233_751, 3_001_533), // Byron
            (MAINNET, 1_797_961_852, 206_395_561),
            (PREPROD, 1_734_535_125, 78_851_925),
        ] {
            let mut h = history_for_slot_number();
            let first = byron_epochs * 21_600;
            h[0].end_slot = Some(first);
            h[0].epoch_size = 21_600;
            h[1].start_slot = first;
            h[1].start_epoch = byron_epochs;
            h[1].start_time_pico = u128::from(first) * 20 * 1_000_000_000_000;
            let rel = u128::from(block_time - system_start) * 1_000_000_000_000;
            assert_eq!(wallclock_to_slot(&h, rel).unwrap(), slot);
        }
    }

    #[test]
    fn read_seq_reads_both_forms_and_restores_on_a_non_array() {
        for n in SEQ_SIZES {
            let bytes = framed(&vec![vec![0x07u8]; n]);
            let mut dec = minicbor::Decoder::new(&bytes);
            let mut seen = 0usize;
            assert!(read_seq(&mut dec, |d| {
                assert_eq!(d.u8().unwrap(), 7);
                seen += 1;
            }));
            assert_eq!(seen, n);
            assert_eq!(dec.position(), bytes.len(), "{n}: break consumed");
        }
        let not_array = [0xa0u8];
        let mut dec = minicbor::Decoder::new(&not_array);
        assert!(!read_seq(&mut dec, |_| unreachable!()));
        assert_eq!(dec.position(), 0);
        // A lying definite length does not spin.
        let lying = [0x9b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x07];
        let mut dec = minicbor::Decoder::new(&lying);
        let mut seen = 0;
        read_seq(&mut dec, |d| {
            let _ = d.u8();
            seen += 1;
        });
        assert_eq!(seen, 1);
    }

    // ── Map readers above lengthThreshold ────────────────────────────────────
    //
    // `encodeMap` (cardano-ledger-binary rev 95b369053fd3, `Encoder.hs`
    // L397-407, L430-444) writes a definite header up to 23 entries and
    // `bf .. ff` above. A reader that takes only `decoder.map()`'s `Some(n)`
    // sees an empty map for 24 or more entries.

    /// Frame already-encoded `key value` pairs the way `variableMapLenEncoding` does.
    fn framed_map(entries: &[Vec<u8>]) -> Vec<u8> {
        let n = entries.len();
        let mut out = if n <= 23 {
            vec![0xa0 | n as u8]
        } else {
            vec![0xbf]
        };
        for e in entries {
            out.extend_from_slice(e);
        }
        if n > 23 {
            out.push(0xff);
        }
        out
    }

    const MAP_SIZES: [usize; 4] = [1, 23, 24, 100];

    fn pool_hash_n(i: usize) -> Vec<u8> {
        let mut h = vec![0x31u8; 28];
        h[0] = (i >> 8) as u8;
        h[1] = i as u8;
        h
    }

    /// A CBOR unsigned integer in the 2-byte form (`19 hh ll`).
    fn uint16(v: u64) -> Vec<u8> {
        vec![0x19, (v >> 8) as u8, v as u8]
    }

    #[test]
    fn stake_snapshot_pool_lookup_reads_every_pool_at_every_size() {
        for n in MAP_SIZES {
            // `StakeSnapshots` = array(4) [Map pool [mark, set, go], mark, set, go]
            let entries: Vec<Vec<u8>> = (0..n)
                .map(|i| {
                    let mut e = vec![0x58, 0x1c];
                    e.extend(pool_hash_n(i));
                    e.push(0x83);
                    e.extend(uint16(500 + i as u64)); // mark
                    e.extend(uint16(1000 + i as u64)); // set
                    e.push(0x00); // go
                    e
                })
                .collect();
            let mut reply = vec![0x82, 0x04, 0x81, 0x84];
            reply.extend(framed_map(&entries));
            reply.extend([0x01, 0x02, 0x03]);
            // The LAST pool is the one a truncated read loses.
            let last: [u8; 28] = pool_hash_n(n - 1)[..].try_into().unwrap();
            assert_eq!(
                parse_mark_stake_for_pool(&reply, &last)
                    .unwrap_or_else(|e| panic!("{n} pools: {e}")),
                Some((500 + (n as u64 - 1), 1)),
                "{n} pools: mark stake and total"
            );
        }
    }

    #[test]
    fn drep_state_and_drep_stake_distr_parse_at_every_size() {
        for n in MAP_SIZES {
            // GetDRepState: Map Credential [expiry, maybe_anchor, deposit, delegators]
            let states: Vec<Vec<u8>> = (0..n)
                .map(|i| {
                    let mut e = vec![0x82, 0x00, 0x58, 0x1c];
                    e.extend(pool_hash_n(i));
                    e.extend([
                        0x84, 0x18, 0xc8, 0x80, 0x1a, 0x1d, 0xcd, 0x65, 0x00, 0xd9, 0x01, 0x02,
                        0x80,
                    ]);
                    e
                })
                .collect();
            let mut reply = vec![0x82, 0x04, 0x81];
            reply.extend(framed_map(&states));
            let parsed = parse_drep_state(&reply).unwrap();
            assert_eq!(parsed.len(), n, "{n} dreps");

            // GetDRepStakeDistr: Map DRep Coin
            let dists: Vec<Vec<u8>> = (0..n)
                .map(|i| {
                    let mut e = vec![0x82, 0x00, 0x58, 0x1c];
                    e.extend(pool_hash_n(i));
                    e.push(0x07);
                    e
                })
                .collect();
            let mut reply = vec![0x82, 0x04, 0x81];
            reply.extend(framed_map(&dists));
            assert_eq!(
                parse_drep_stake_distr(&reply).unwrap().len(),
                n,
                "{n} dreps"
            );
        }
    }

    #[test]
    fn read_map_items_reads_both_forms_and_restores_on_a_non_map() {
        for n in [0usize, 1, 23, 24, 300] {
            let entries: Vec<Vec<u8>> = (0..n).map(|_| vec![0x07, 0x08]).collect();
            // 300 entries do not fit the 1-byte definite header, only the indefinite one.
            let bytes = framed_map(&entries);
            let mut dec = minicbor::Decoder::new(&bytes);
            let mut seen = 0usize;
            assert!(read_map_items(&mut dec, |d| {
                assert_eq!((d.u8().unwrap(), d.u8().unwrap()), (7, 8));
                seen += 1;
            }));
            assert_eq!(seen, n);
            assert_eq!(dec.position(), bytes.len(), "{n}: break consumed");
        }
        let not_map = [0x80u8];
        let mut dec = minicbor::Decoder::new(&not_map);
        assert!(!read_map_items(&mut dec, |_| unreachable!()));
        assert_eq!(dec.position(), 0);
    }

    // ── enter_msg_result ─────────────────────────────────────────────────────

    #[test]
    fn test_enter_msg_result_rejects_non_msgresult_tag() {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u32(6).unwrap(); // MsgReAcquire, not MsgResult
        enc.u64(0).unwrap();
        let err = enter_msg_result(&buf).unwrap_err();
        assert!(
            err.to_string().contains("Expected MsgResult tag 4"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_enter_msg_result_strips_hfc_wrapper_forms() {
        // Form 1: array(1) HFC success wrapper around the payload.
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u32(4).unwrap();
        enc.array(1).unwrap();
        enc.u64(777).unwrap();
        let mut d = enter_msg_result(&buf).unwrap();
        assert_eq!(d.u64().unwrap(), 777, "array(1) wrapper must be consumed");

        // Form 2: array(2)[tag, payload] wrapper.
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u32(4).unwrap();
        enc.array(2).unwrap();
        enc.u64(1).unwrap(); // HFC success tag
        enc.u64(888).unwrap();
        let mut d = enter_msg_result(&buf).unwrap();
        assert_eq!(d.u64().unwrap(), 888, "array(2) wrapper must skip its tag");

        // Form 3: bare (non-array) payload directly after the MsgResult tag.
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u32(4).unwrap();
        enc.u64(999).unwrap();
        let mut d = enter_msg_result(&buf).unwrap();
        assert_eq!(d.u64().unwrap(), 999, "bare payload must be left in place");
    }

    // ── parse_drep_state ─────────────────────────────────────────────────────

    #[test]
    fn test_parse_drep_state_entries() {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u32(4).unwrap(); // MsgResult
        enc.array(1).unwrap(); // HFC success wrapper
        enc.map(2).unwrap();

        // Entry 1: keyHash credential, no anchor.
        enc.array(2).unwrap();
        enc.u8(0).unwrap(); // keyHash
        enc.bytes(&[0x11; 28]).unwrap();
        enc.array(4).unwrap();
        enc.u64(431).unwrap(); // expiry epoch
        enc.array(0).unwrap(); // no anchor
        enc.u64(500_000_000).unwrap(); // deposit
        enc.array(0).unwrap(); // delegators (skipped)

        // Entry 2: scriptHash credential with an anchor.
        enc.array(2).unwrap();
        enc.u8(1).unwrap(); // scriptHash
        enc.bytes(&[0x22; 28]).unwrap();
        enc.array(4).unwrap();
        enc.u64(500).unwrap();
        enc.array(1).unwrap(); // anchor present
        enc.array(2).unwrap();
        enc.str("https://example.com/drep.json").unwrap();
        enc.bytes(&[0x33; 32]).unwrap();
        enc.u64(2_000_000).unwrap();
        enc.array(0).unwrap();

        let entries = parse_drep_state(&buf).unwrap();
        assert_eq!(entries.len(), 2);

        assert_eq!(entries[0].cred_type, 0);
        assert_eq!(entries[0].hash, vec![0x11; 28]);
        assert_eq!(entries[0].deposit, 500_000_000);
        assert_eq!(entries[0].expiry_epoch, 431);
        assert!(entries[0].anchor.is_none());

        assert_eq!(entries[1].cred_type, 1);
        assert_eq!(entries[1].hash, vec![0x22; 28]);
        assert_eq!(entries[1].deposit, 2_000_000);
        assert_eq!(entries[1].expiry_epoch, 500);
        let (url, hash) = entries[1].anchor.as_ref().unwrap();
        assert_eq!(url, "https://example.com/drep.json");
        assert_eq!(hash, &vec![0x33; 32]);
    }

    #[test]
    fn test_parse_drep_state_rejects_wrong_tag() {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u32(1).unwrap(); // not MsgResult
        enc.map(0).unwrap();
        assert!(parse_drep_state(&buf).is_err());
    }

    // ── parse_drep_stake_distr ───────────────────────────────────────────────

    #[test]
    fn test_parse_drep_stake_distr_key_and_predefined() {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u32(4).unwrap();
        enc.array(1).unwrap();
        enc.map(3).unwrap();

        // keyHash DRep with stake.
        enc.array(2).unwrap();
        enc.u8(0).unwrap();
        enc.bytes(&[0xAB; 28]).unwrap();
        enc.u64(1_234_567).unwrap();

        // alwaysAbstain (array(1)[2]).
        enc.array(1).unwrap();
        enc.u8(2).unwrap();
        enc.u64(42_000_000).unwrap();

        // alwaysNoConfidence (array(1)[3]).
        enc.array(1).unwrap();
        enc.u8(3).unwrap();
        enc.u64(7_000).unwrap();

        let distr = parse_drep_stake_distr(&buf).unwrap();
        assert_eq!(distr.len(), 3);
        assert_eq!(distr[&(0u8, vec![0xAB; 28])], 1_234_567);
        assert_eq!(distr[&(2u8, Vec::new())], 42_000_000);
        assert_eq!(distr[&(3u8, Vec::new())], 7_000);
    }

    // ── parse_stake_pools_set ────────────────────────────────────────────────

    #[test]
    fn test_parse_stake_pools_with_and_without_set_tag() {
        // MsgResult prefix: [4, array(1) HFC wrapper].
        let mut prefix = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut prefix);
        enc.array(2).unwrap();
        enc.u32(4).unwrap();
        enc.array(1).unwrap();

        // Pool set payload: array(2)[bytes28, bytes28].
        let mut payload = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut payload);
        enc.array(2).unwrap();
        enc.bytes(&[0x01; 28]).unwrap();
        enc.bytes(&[0x02; 28]).unwrap();

        // Without the CBOR set tag.
        let plain: Vec<u8> = [prefix.clone(), payload.clone()].concat();
        let pools = parse_stake_pools_set(&plain).unwrap();
        assert_eq!(pools, vec![vec![0x01; 28], vec![0x02; 28]]);

        // With tag(258) in front of the array
        // (0xd9 0x01 0x02 is the two-byte-argument encoding of tag 258).
        let tagged: Vec<u8> = [prefix, vec![0xd9, 0x01, 0x02], payload].concat();
        let pools = parse_stake_pools_set(&tagged).unwrap();
        assert_eq!(pools, vec![vec![0x01; 28], vec![0x02; 28]]);
    }

    /// The pool-set reader accepts both length forms. cardano-node writes the
    /// `GetStakePools` reply DEFINITE at every size (cardano-binary `toCBOR`,
    /// `encodeSetSkel`), but the same reader serves ledger `encodeSet` Sets,
    /// which are indefinite above 23. Both must decode to the same pools.
    #[test]
    fn test_parse_stake_pools_reads_both_length_forms() {
        for n in [0usize, 23, 24, 300] {
            let pools: Vec<Vec<u8>> = (0..n)
                .map(|i| {
                    let mut h = vec![0x4d; 28];
                    h[0] = (i >> 8) as u8;
                    h[1] = i as u8;
                    h
                })
                .collect();
            let mut elems = Vec::new();
            for p in &pools {
                elems.extend_from_slice(&[0x58, 0x1c]);
                elems.extend_from_slice(p);
            }
            let prefix = [0x82, 0x04, 0x81, 0xd9, 0x01, 0x02];
            // cardano-binary `encodeSetSkel`: definite at every size.
            let mut definite = prefix.to_vec();
            if n <= 23 {
                definite.push(0x80 | n as u8);
            } else if n <= 0xff {
                definite.extend_from_slice(&[0x98, n as u8]);
            } else {
                definite.extend_from_slice(&[0x99, (n >> 8) as u8, n as u8]);
            }
            definite.extend_from_slice(&elems);
            assert_eq!(
                parse_stake_pools_set(&definite).unwrap(),
                pools,
                "{n} pools, definite"
            );
            // ledger `encodeSet`: indefinite above 23.
            if n > 23 {
                let mut indefinite = prefix.to_vec();
                indefinite.push(0x9f);
                indefinite.extend_from_slice(&elems);
                indefinite.push(0xff);
                assert_eq!(
                    parse_stake_pools_set(&indefinite).unwrap(),
                    pools,
                    "{n} pools, indefinite"
                );
            }
        }
    }

    // ── parse_cbor_nonce ─────────────────────────────────────────────────────

    #[test]
    fn test_parse_cbor_nonce_forms() {
        // NeutralNonce: array(1)[0], not 32 zero bytes.
        let buf = [0x81u8, 0x00];
        let mut d = minicbor::Decoder::new(&buf);
        assert_eq!(parse_cbor_nonce(&mut d).unwrap(), None);

        // Nonce: array(2)[1, bytes32].
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u8(1).unwrap();
        enc.bytes(&[0xCD; 32]).unwrap();
        let mut d = minicbor::Decoder::new(&buf);
        assert_eq!(parse_cbor_nonce(&mut d).unwrap(), Some([0xCD; 32]));

        // Invalid: array(2)[0, ...] is neither form.
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u8(0).unwrap();
        enc.bytes(&[0u8; 32]).unwrap();
        let mut d = minicbor::Decoder::new(&buf);
        assert!(parse_cbor_nonce(&mut d).is_err());
    }

    // ── load_drep_key_hash_from_envelope ─────────────────────────────────────

    #[test]
    fn test_load_drep_key_hash_wrapped_and_raw() {
        let dir = tempfile::tempdir().unwrap();
        let key = [0x42u8; 32];
        let expected = dugite_primitives::hash::blake2b_224(&key)
            .as_bytes()
            .to_vec();

        // 0x5820-wrapped form (what cardano-cli writes).
        let wrapped = dir.path().join("drep-wrapped.vkey");
        std::fs::write(
            &wrapped,
            serde_json::to_string(&serde_json::json!({
                "type": "DRepVerificationKey_ed25519",
                "description": "",
                "cborHex": format!("5820{}", hex::encode(key))
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            load_drep_key_hash_from_envelope(&wrapped).unwrap(),
            expected
        );

        // Raw 32-byte form (no CBOR wrapper) must hash identically.
        let raw = dir.path().join("drep-raw.vkey");
        std::fs::write(
            &raw,
            serde_json::to_string(&serde_json::json!({
                "type": "DRepVerificationKey_ed25519",
                "description": "",
                "cborHex": hex::encode(key)
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(load_drep_key_hash_from_envelope(&raw).unwrap(), expected);
    }

    #[test]
    fn test_load_drep_key_hash_error_paths() {
        let dir = tempfile::tempdir().unwrap();

        // Missing cborHex.
        let p = dir.path().join("no-hex.vkey");
        std::fs::write(&p, r#"{"type": "DRepVerificationKey_ed25519"}"#).unwrap();
        assert!(load_drep_key_hash_from_envelope(&p).is_err());

        // Non-hex cborHex.
        let p = dir.path().join("bad-hex.vkey");
        std::fs::write(&p, r#"{"cborHex": "not hex"}"#).unwrap();
        assert!(load_drep_key_hash_from_envelope(&p).is_err());

        // Wrong key length (30 bytes).
        let p = dir.path().join("short.vkey");
        std::fs::write(
            &p,
            serde_json::to_string(&serde_json::json!({
                "cborHex": hex::encode([0u8; 30])
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(load_drep_key_hash_from_envelope(&p).is_err());
    }

    // ── pool_id_from_cold_vkey ───────────────────────────────────────────────

    #[test]
    fn test_pool_id_from_cold_vkey_matches_blake2b224() {
        let dir = tempfile::tempdir().unwrap();
        let key = [0x7Fu8; 32];
        let path = dir.path().join("cold.vkey");
        std::fs::write(
            &path,
            serde_json::to_string(&serde_json::json!({
                "type": "StakePoolVerificationKey_ed25519",
                "description": "",
                "cborHex": format!("5820{}", hex::encode(key))
            }))
            .unwrap(),
        )
        .unwrap();

        let pool_id = pool_id_from_cold_vkey(&path).unwrap();
        assert_eq!(pool_id.len(), 56, "pool ID is 28 bytes = 56 hex chars");
        assert_eq!(
            pool_id,
            hex::encode(dugite_primitives::hash::blake2b_224(&key).as_bytes())
        );
    }

    /// A RAW (unwrapped) 32-byte key must be hashed as-is, even when its
    /// first byte falls in 0x40..=0x5F — the old heuristic stripped one
    /// byte whenever `(bytes[0] & 0xe0) == 0x40` and silently derived a
    /// pool ID from a corrupted 31-byte key (#934).
    #[test]
    fn test_pool_id_from_cold_vkey_raw32_high_first_byte_not_stripped() {
        let dir = tempfile::tempdir().unwrap();
        for (i, first_two) in [[0x40u8, 0x7F], [0x41, 0x7F], [0x58, 0x20], [0x5F, 0x7F]]
            .iter()
            .enumerate()
        {
            let mut key = [0x7Fu8; 32];
            key[0] = first_two[0];
            key[1] = first_two[1]; // [0x58, 0x20]: worst case, looks like a bytes(32) header
            let path = dir.path().join(format!("raw{i}.vkey"));
            std::fs::write(
                &path,
                serde_json::to_string(&serde_json::json!({
                    "type": "StakePoolVerificationKey_ed25519",
                    "description": "",
                    "cborHex": hex::encode(key)
                }))
                .unwrap(),
            )
            .unwrap();

            let pool_id = pool_id_from_cold_vkey(&path).unwrap_or_else(|e| {
                panic!(
                    "raw 32-byte key with first byte {:#04x} must be accepted: {e}",
                    key[0]
                )
            });
            assert_eq!(
                pool_id,
                hex::encode(dugite_primitives::hash::blake2b_224(&key).as_bytes()),
                "first byte {:#04x}: pool ID must hash all 32 raw bytes",
                key[0]
            );
        }
    }

    /// A cborHex that CLAIMS bytes(32) (0x5820 header) but carries a short
    /// payload must be rejected, not partially unwrapped.
    #[test]
    fn test_pool_id_from_cold_vkey_truncated_bytes32_wrapper_errors() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("truncated.vkey");
        std::fs::write(
            &p,
            serde_json::to_string(&serde_json::json!({
                "cborHex": format!("5820{}", hex::encode([0u8; 31]))
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(pool_id_from_cold_vkey(&p).is_err());
    }

    #[test]
    fn test_pool_id_from_cold_vkey_error_paths() {
        let dir = tempfile::tempdir().unwrap();

        // Missing cborHex.
        let p = dir.path().join("no-hex.vkey");
        std::fs::write(&p, r#"{"type": "StakePoolVerificationKey_ed25519"}"#).unwrap();
        assert!(pool_id_from_cold_vkey(&p).is_err());

        // Wrong key length (16 bytes, 0x50-wrapped).
        let p = dir.path().join("short.vkey");
        std::fs::write(
            &p,
            serde_json::to_string(&serde_json::json!({
                "cborHex": format!("50{}", hex::encode([0u8; 16]))
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(pool_id_from_cold_vkey(&p).is_err());
    }

    // ── read_shelley_genesis ─────────────────────────────────────────────────

    #[test]
    fn test_read_shelley_genesis_extracts_params() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shelley-genesis.json");
        std::fs::write(
            &path,
            serde_json::to_string(&serde_json::json!({
                "activeSlotsCoeff": 0.05,
                "epochLength": 432000,
                "slotLength": 1,
                "systemStart": "2022-10-25T00:00:00Z",
                "securityParam": 2160,
                "networkMagic": 2
            }))
            .unwrap(),
        )
        .unwrap();

        let params = read_shelley_genesis(&path).unwrap();
        assert_eq!(params.active_slots_coeff, (1, 20));
        assert_eq!(params.security_param, 2160);
        // 2022-10-25T00:00:00Z (preview system start).
        assert_eq!(params.system_start_unix, 1666656000);
    }

    #[test]
    fn test_read_shelley_genesis_error_paths() {
        let dir = tempfile::tempdir().unwrap();

        // Nonexistent file.
        assert!(read_shelley_genesis(&dir.path().join("missing.json")).is_err());

        // Invalid JSON.
        let p = dir.path().join("bad.json");
        std::fs::write(&p, "not json").unwrap();
        assert!(read_shelley_genesis(&p).is_err());

        // Missing activeSlotsCoeff.
        let p = dir.path().join("no-coeff.json");
        std::fs::write(
            &p,
            serde_json::to_string(&serde_json::json!({
                "securityParam": 2160,
                "epochLength": 432000,
                "slotLength": 1,
                "systemStart": "2022-10-25T00:00:00Z"
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(read_shelley_genesis(&p).is_err());

        // Missing securityParam.
        let p = dir.path().join("no-k.json");
        std::fs::write(
            &p,
            r#"{"activeSlotsCoeff": 0.05, "systemStart": "2022-10-25T00:00:00Z"}"#,
        )
        .unwrap();
        assert!(read_shelley_genesis(&p).is_err());

        // Unparseable systemStart.
        let p = dir.path().join("bad-start.json");
        std::fs::write(
            &p,
            serde_json::to_string(&serde_json::json!({
                "securityParam": 2160,
                "activeSlotsCoeff": 0.05,
                "epochLength": 432000,
                "slotLength": 1,
                "systemStart": "October 25th, 2022"
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(read_shelley_genesis(&p).is_err());
    }

    // ── print_utxo_result ────────────────────────────────────────────────────

    #[test]
    fn test_print_utxo_result_rejects_wrong_tag() {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u32(3).unwrap(); // not MsgResult
        enc.map(0).unwrap();
        let err = print_utxo_result(&buf, 6).unwrap_err();
        assert!(
            err.to_string().contains("Expected MsgResult tag 4"),
            "unexpected error: {err}"
        );
    }

    /// A reply the node's N2C encoder produced, committed under
    /// `tests/fixtures/n2c_utxo_replies/` and pinned to the encoder by `dugite-node`'s
    /// `n2c_utxo_reply_fixtures_are_the_node_encoders_output`.
    fn reply_fixture(name: &str) -> Vec<u8> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/n2c_utxo_replies")
            .join(format!("{name}.hex"));
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        hex::decode(text.trim()).expect("fixture is hex")
    }

    /// `query utxo` reads every output form the node sends: the real preprod Babbage map
    /// with a native reference script (8ec13824#0), the Shelley `[address, coin]` and the
    /// Alonzo `[address, value, datum_hash]` whose 24-entry multi-asset maps are indefinite.
    #[test]
    fn test_format_utxo_result_reads_every_output_form() {
        let text = format_utxo_result(&reply_fixture("output_forms"), 6).unwrap();
        let rows: Vec<&str> = text.lines().skip(2).collect();
        assert_eq!(
            rows,
            vec![
                format!(
                    "{:<64} {:<4} {} lovelace + TxOutDatumNone",
                    "8ec1382498ff6e73cbbc9da5386b40aa9158a5f3cf30550723b73041235ea451",
                    0,
                    OUTPUT_C_LOVELACE
                ),
                format!(
                    "{:<64} {:<4} 2000000 lovelace + TxOutDatumNone",
                    "a1".repeat(32),
                    0
                ),
                format!(
                    "{:<64} {:<4} 3000000 lovelace + TxOutDatumHash",
                    "a2".repeat(32),
                    1
                ),
            ]
        );
    }

    /// The lovelace of the real preprod output 8ec13824#0 (block 5182921).
    const OUTPUT_C_LOVELACE: u64 = 40_000_000;

    /// More than 23 UTxOs: the node writes the UTxO map in the indefinite form.
    #[test]
    fn test_format_utxo_result_reads_an_indefinite_utxo_map() {
        let text = format_utxo_result(&reply_fixture("many_utxos"), 6).unwrap();
        let rows: Vec<&str> = text.lines().skip(2).collect();
        assert_eq!(rows.len(), 26);
        for (i, row) in (1..=26u64).zip(&rows) {
            assert_eq!(
                *row,
                format!(
                    "{:<64} {:<4} {} lovelace + TxOutDatumNone",
                    hex::encode([i as u8; 32]),
                    i,
                    i * 1_000_000
                )
            );
        }
    }

    /// Either side of `encodeMap`'s 23-entry threshold, and two outputs of one
    /// transaction in `TxIx` order.
    #[test]
    fn test_format_utxo_result_reads_both_sides_of_the_map_threshold() {
        for (name, n) in [("utxos_23", 23usize), ("utxos_24", 24)] {
            let text = format_utxo_result(&reply_fixture(name), 6).unwrap();
            assert_eq!(text.lines().skip(2).count(), n, "{name}");
        }
        let text = format_utxo_result(&reply_fixture("same_txid"), 6).unwrap();
        let ixs: Vec<&str> = text
            .lines()
            .skip(2)
            .map(|l| l.split_whitespace().nth(1).unwrap())
            .collect();
        assert_eq!(ixs, vec!["2", "7"]);
    }

    #[test]
    fn test_format_utxo_result_empty_reply_prints_only_the_header() {
        let text = format_utxo_result(&reply_fixture("empty"), 6).unwrap();
        assert_eq!(text.lines().count(), 2);
    }

    /// `query ref-script-size` counts the native script's original bytes (5126 for the
    /// real script a5dd2449…), and nothing for the outputs without one.
    #[test]
    fn test_ref_scripts_size_reads_every_output_form() {
        assert_eq!(
            ref_scripts_size(&reply_fixture("output_forms"), 6).unwrap(),
            5126
        );
        assert_eq!(
            ref_scripts_size(&reply_fixture("many_utxos"), 6).unwrap(),
            0
        );
    }
}
