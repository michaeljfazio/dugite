use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use dugite_primitives::genesis::ratio::{parse_bounded_ratio_word64, RatioBounds};
use std::path::PathBuf;

use super::envelope::{NodeNetwork, NodeSocket, MAINNET_MAGIC};
use super::friendly::{json_value, json_yaml, write_yaml};
use super::tx_metadata::{parse_json, Json};
use super::{
    address_text, committee_state, credential, gov_state, haskell_json, kes_period_info, key_file,
    leadership, ledger_json, ledger_peers, ledger_state, leios_committee, pool_state,
    stake_address_info, utxo_output,
};

#[derive(Args, Debug)]
pub struct QueryCmd {
    #[command(subcommand)]
    command: QuerySubcommand,
}

#[derive(Subcommand, Debug)]
enum QuerySubcommand {
    /// Query the current tip
    Tip {
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
        /// Format output as JSON (default).
        #[arg(long, conflicts_with = "output_yaml")]
        output_json: bool,
        /// Format output as YAML.
        #[arg(long)]
        output_yaml: bool,
        /// Optional output file. Default is stdout.
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
    /// Query UTxOs at an address or by specific transaction input(s).
    ///
    /// One of --address, --tx-in and --whole-utxo is needed; the first two may be repeated.
    #[command(group = clap::ArgGroup::new("utxo_filter")
        .required(true)
        .args(["address", "tx_in", "whole_utxo"]))]
    Utxo {
        /// Address to query UTxOs for. May be repeated.
        #[arg(long)]
        address: Vec<String>,
        /// Specific UTxO input reference to query (format: tx_hash#index). May be repeated.
        #[arg(long = "tx-in", value_name = "TX_HASH#INDEX")]
        tx_in: Vec<String>,
        /// Return the entire UTxO set (warning: very large on mainnet)
        #[arg(long, alias = "whole")]
        whole_utxo: bool,
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
        #[command(flatten)]
        format: UtxoFormat,
        /// Optional output file. Default is stdout.
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
    /// Query protocol parameters
    ProtocolParameters {
        #[command(flatten)]
        socket: NodeSocket,
        #[arg(long)]
        out_file: Option<PathBuf>,
        #[command(flatten)]
        network: NodeNetwork,
        /// Format output as JSON (default).
        #[arg(long, conflicts_with = "output_yaml")]
        output_json: bool,
        /// Format output as YAML.
        #[arg(long)]
        output_yaml: bool,
    },
    /// Query stake distribution
    StakeDistribution {
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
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
    /// Query the delegations, the reward balance and the deposits of a stake address
    StakeAddressInfo {
        /// Stake address (bech32), of a key or of a script
        #[arg(long)]
        address: String,
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
        /// Output as JSON (the default)
        #[arg(long, conflicts_with = "output_yaml")]
        output_json: bool,
        /// Output as YAML
        #[arg(long)]
        output_yaml: bool,
        /// Write the output to a file instead of stdout
        #[arg(long)]
        out_file: Option<PathBuf>,
    },
    /// Query governance state (Conway era)
    GovState {
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
        /// Format output as JSON (default; matches cardano-cli)
        #[arg(long)]
        output_json: bool,
        /// Format output as human-readable text summary
        #[arg(long)]
        output_text: bool,
        /// Optional output file. Default is stdout.
        #[arg(long)]
        out_file: Option<PathBuf>,
        /// Format output as YAML.
        #[arg(long, conflicts_with_all = ["output_json", "output_text"])]
        output_yaml: bool,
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
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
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
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
        #[command(flatten)]
        members: CommitteeMembers,
        /// Format output as JSON (default).
        #[arg(long, conflicts_with = "output_yaml")]
        output_json: bool,
        /// Format output as YAML.
        #[arg(long)]
        output_yaml: bool,
        /// Optional output file. Default is stdout.
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
    /// Query the transaction mempool
    TxMempool {
        #[command(flatten)]
        socket: NodeSocket,
        /// What to ask. `has-tx` is an old name of `tx-exists`.
        #[arg(value_enum, default_value = "info")]
        subcmd: MempoolQuery,
        /// Transaction ID (for tx-exists)
        #[arg(value_name = "TX_ID", conflicts_with = "tx_id")]
        tx: Option<String>,
        /// Transaction ID (for tx-exists), dugite's own form
        #[arg(long)]
        tx_id: Option<String>,
        #[command(flatten)]
        network: NodeNetwork,
        /// Format output as JSON (default).
        #[arg(long, conflicts_with = "output_yaml")]
        output_json: bool,
        /// Format output as YAML.
        #[arg(long)]
        output_yaml: bool,
        /// Optional output file. Default is stdout.
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
    /// Query registered stake pools.
    ///
    /// Matches `cardano-cli conway query stake-pools`. Returns the set of
    /// currently-registered pool IDs (one bech32 `pool1…` per element) as a
    /// JSON array sorted by hash bytes.
    StakePools {
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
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
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: NodeNetwork,
        /// One or more hypothetical delegator stake values, in lovelace.
        /// May be repeated.  Defaults to 1 ADA (1_000_000_000_000 lovelace)
        /// when no value is supplied — matches the server-side default and
        /// produces a generic pool ranking.
        #[arg(long = "stake", value_name = "LOVELACE")]
        stakes: Vec<u64>,
    },
    /// Query stake snapshots (mark/set/go)
    StakeSnapshot {
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
        /// Every pool
        #[arg(long, conflicts_with = "stake_pool_id")]
        all_stake_pools: bool,
        /// A pool id, `pool1...` or hex. Can be repeated
        #[arg(long, value_name = "STAKE_POOL_ID")]
        stake_pool_id: Vec<String>,
        /// Format output as JSON (default).
        #[arg(long, conflicts_with = "output_yaml")]
        output_json: bool,
        /// Format output as YAML.
        #[arg(long)]
        output_yaml: bool,
        /// Optional output file. Default is stdout.
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
    /// Query stake pool parameters
    PoolParams {
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
        /// Every pool
        #[arg(long, conflicts_with = "stake_pool_id")]
        all_stake_pools: bool,
        /// A pool id, `pool1...` or hex. Can be repeated
        #[arg(long, value_name = "STAKE_POOL_ID")]
        stake_pool_id: Vec<String>,
        /// Format output as JSON (default).
        #[arg(long, conflicts_with = "output_yaml")]
        output_json: bool,
        /// Format output as YAML.
        #[arg(long)]
        output_yaml: bool,
        /// Optional output file. Default is stdout.
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
    /// Query treasury and reserves (account state)
    Treasury {
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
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
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
        /// Format output as JSON (default).
        #[arg(long, conflicts_with = "output_yaml")]
        output_json: bool,
        /// Format output as YAML.
        #[arg(long)]
        output_yaml: bool,
        /// Optional output file. Default is stdout.
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
    /// Query ratification state (enacted/expired proposals, delayed flag)
    RatifyState {
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
        /// Format output as JSON (default).
        #[arg(long, conflicts_with = "output_yaml")]
        output_json: bool,
        /// Format output as YAML.
        #[arg(long)]
        output_yaml: bool,
        /// Optional output file. Default is stdout.
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
    /// Get the slots the node is expected to mint a block in
    #[command(
        group(clap::ArgGroup::new("pool").required(true)),
        group(clap::ArgGroup::new("epoch_choice").required(true)),
    )]
    LeadershipSchedule {
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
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
        #[arg(value_name = "TIMESTAMP", required_unless_present = "utc_time")]
        timestamp: Option<String>,
        /// The same as an option, which cardano-cli does not have.
        #[arg(long, value_name = "TIMESTAMP", conflicts_with = "timestamp")]
        utc_time: Option<String>,
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
    },
    /// Show KES key period information for an operational certificate.
    ///
    /// Compares the certificate's KES period interval with the node's tip and genesis, and its
    /// counter with the one in the node's protocol state. Matches
    /// `cardano-cli query kes-period-info`: two lines of verdict, then JSON or YAML. The
    /// exit code is 0 for an expired certificate too, as in cardano-cli.
    #[command(name = "kes-period-info")]
    KesPeriodInfo {
        /// Operational certificate file (text envelope)
        #[arg(long)]
        op_cert_file: PathBuf,
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
        /// Format output as JSON (default)
        #[arg(long, group = "kes_period_info_format")]
        output_json: bool,
        /// Format output as YAML
        #[arg(long, group = "kes_period_info_format")]
        output_yaml: bool,
        /// Optional output file for the JSON or YAML. The verdict goes to stdout either way.
        #[arg(long)]
        out_file: Option<PathBuf>,
    },
    /// Query active governance proposals (Conway era).
    ///
    /// Returns the list of live governance action proposals, matching
    /// `cardano-cli query proposals`.
    Proposals {
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
        /// Return all proposals (default)
        #[arg(long, conflicts_with = "governance_action_tx_id")]
        all_proposals: bool,
        /// The transaction id of one governance action
        #[arg(long, value_name = "TXID", requires = "governance_action_index")]
        governance_action_tx_id: Option<String>,
        /// The index of the governance action in its transaction
        #[arg(long, value_name = "WORD16", requires = "governance_action_tx_id")]
        governance_action_index: Option<u16>,
        /// Optional output file. Default is stdout.
        #[arg(long)]
        out_file: Option<PathBuf>,
        /// Format output as JSON (default).
        #[arg(long, conflicts_with = "output_yaml")]
        output_json: bool,
        /// Format output as YAML.
        #[arg(long)]
        output_yaml: bool,
    },
    /// Dump the node's current ledger state.
    ///
    /// Matches `cardano-cli query ledger-state`.
    LedgerState {
        #[command(flatten)]
        socket: NodeSocket,
        /// Optional output file. Default is stdout.
        #[arg(long)]
        out_file: Option<PathBuf>,
        #[command(flatten)]
        network: QueryNode,
        /// Format output as JSON (default).
        #[arg(long, conflicts_with_all = ["output_text", "output_yaml"])]
        output_json: bool,
        /// Write the CBOR of the node's `NewEpochState` as it is.
        #[arg(long, conflicts_with = "output_yaml")]
        output_text: bool,
        /// Format output as YAML.
        #[arg(long)]
        output_yaml: bool,
    },
    /// Query the protocol state: the epoch's nonces and the operational certificate counters.
    ///
    /// Matches `cardano-cli query protocol-state`.
    ProtocolState {
        #[command(flatten)]
        socket: NodeSocket,
        #[arg(long)]
        out_file: Option<PathBuf>,
        #[command(flatten)]
        network: QueryNode,
        /// Format output as JSON (default)
        #[arg(long, group = "protocol_state_format")]
        output_json: bool,
        /// Format output as YAML
        #[arg(long, group = "protocol_state_format")]
        output_yaml: bool,
        /// Format output as base16 CBOR
        #[arg(long, group = "protocol_state_format")]
        output_cbor_hex: bool,
        /// Format output as CBOR
        #[arg(long, group = "protocol_state_format")]
        output_cbor_bin: bool,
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
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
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
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
    /// Query the protocol parameters that will apply next epoch (Conway
    /// era). #1008.
    ///
    /// Matches `cardano-cli conway query future-pparams`. `null` when no
    /// protocol-parameter update is pending.
    FuturePparams {
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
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
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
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
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
        #[arg(long, conflicts_with = "output_yaml")]
        output_json: bool,
        #[arg(long)]
        output_yaml: bool,
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
    /// Get the Leios voting committees of the current and the next epoch.
    ///
    /// Matches `cardano-cli conway query leios-committee`. Both are empty before the Dijkstra era.
    LeiosCommittee {
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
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
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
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
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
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
        #[command(flatten)]
        socket: NodeSocket,
        #[command(flatten)]
        network: QueryNode,
        #[arg(long, conflicts_with = "output_yaml")]
        output_json: bool,
        #[arg(long)]
        output_yaml: bool,
        #[arg(long, value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
    },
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
    let bad = |what: &str| anyhow::anyhow!("malformed era history: {what}");
    if (d.array()?, d.u32()?) != (Some(2), 4) {
        return Err(bad("not a MsgResult"));
    }
    let pico = |d: &mut minicbor::Decoder<'_>| -> Result<u128> {
        if d.datatype().map_err(|_| bad("time"))? == minicbor::data::Type::Tag {
            // Tag 2 is a positive bignum, tag 3 a negative one: no time of an era.
            if d.tag().map_err(|_| bad("bignum tag"))?.as_u64() != 2 {
                return Err(bad("the time is not a positive bignum"));
            }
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
        let params = params.filter(|n| *n >= 2).ok_or_else(|| bad("params"))?;
        let epoch_size = d.u64().map_err(|_| bad("epoch size"))?;
        let slot_length_ms = d.u64().map_err(|_| bad("slot length"))?;
        for _ in 2..params {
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
            d.skip().map_err(|_| bad("history"))?;
        }
    }
    if d.position() != raw.len() {
        return Err(bad("bytes after its end"));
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
/// cborHex with aeson-pretty's 4-space indent and a line end.
fn render_text_envelope(type_name: &str, description: &str, cbor: &[u8]) -> String {
    format!(
        "{{\n    \"type\": \"{type_name}\",\n    \"description\": \"{description}\",\n    \"cborHex\": \"{}\"\n}}\n",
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
    // With the top bit of the numerator set, the quotient has 63 bits or more, however
    // small the ratio is; the remainder only breaks a tie.
    let shift = 64 + n.leading_zeros();
    let num = u128::from(n) << shift;
    let den = u128::from(d);
    let q = num / den;
    let drop = 128 - q.leading_zeros() - 53;
    let rest = q & ((1u128 << drop) - 1);
    let half = 1u128 << (drop - 1);
    let mut mant = q >> drop;
    if rest > half || (rest == half && (!num.is_multiple_of(den) || mant & 1 == 1)) {
        mant += 1;
    }
    (mant as f64) * 2f64.powi(drop as i32 - shift as i32)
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

/// The question of `query tx-mempool`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum MempoolQuery {
    /// The capacity of the mempool, and the size and number of its transactions
    Info,
    /// The first transaction in the mempool
    NextTx,
    /// Whether a transaction is in the mempool
    #[value(alias = "has-tx")]
    TxExists,
}

/// The output of `query utxo`: JSON, unless an option gives another form.
#[derive(clap::Args, Debug, Default)]
#[group(multiple = false)]
struct UtxoFormat {
    /// Format output as JSON (default).
    #[arg(long)]
    output_json: bool,
    /// Format output as a table.
    #[arg(long)]
    output_text: bool,
    /// Format output as YAML.
    #[arg(long)]
    output_yaml: bool,
    /// Format output as CBOR.
    #[arg(long)]
    output_cbor_bin: bool,
    /// Format output as CBOR in hex.
    #[arg(long)]
    output_cbor_hex: bool,
}

/// Connect to the node, perform handshake, and acquire state
async fn connect_and_handshake(
    socket_path: &std::path::Path,
    network: &NodeNetwork,
) -> Result<dugite_network::N2CClient> {
    let magic = network.magic()?;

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

/// The node of a query, and which of its states to ask.
#[derive(clap::Args, Debug)]
pub struct QueryNode {
    #[command(flatten)]
    network: NodeNetwork,
    /// Query the state at the tip of the node's chain (default).
    #[arg(long, conflicts_with = "immutable_tip")]
    volatile_tip: bool,
    /// Query the state at the last block that the node cannot roll back.
    #[arg(long)]
    immutable_tip: bool,
}

impl QueryNode {
    /// Whether the network of the command line is mainnet.
    pub(super) fn is_mainnet(&self) -> Result<bool> {
        Ok(self.network.testnet_magic()?.is_none())
    }
}

/// The members that `committee-state` asks for. Every option can be repeated, and those of a group
/// add up: a member has one of the cold credentials, one of the hot ones and one of the statuses.
#[derive(clap::Args, Debug)]
struct CommitteeMembers {
    /// Cold key (hex).
    #[arg(long, value_name = "STRING")]
    cold_verification_key: Vec<String>,
    /// File of a cold key.
    #[arg(long, value_name = "FILEPATH")]
    cold_verification_key_file: Vec<PathBuf>,
    /// Hash of a cold key (hex).
    #[arg(long, value_name = "STRING")]
    cold_verification_key_hash: Vec<String>,
    /// Hash of a cold script (hex).
    #[arg(long, value_name = "HASH")]
    cold_script_hash: Vec<String>,
    /// Hot key (hex).
    #[arg(long, value_name = "STRING")]
    hot_key: Vec<String>,
    /// File of a hot key.
    #[arg(long, value_name = "FILEPATH")]
    hot_key_file: Vec<PathBuf>,
    /// Hash of a hot key (hex).
    #[arg(long, value_name = "STRING")]
    hot_key_hash: Vec<String>,
    /// Hash of a hot script (hex).
    #[arg(long, value_name = "HASH")]
    hot_script_hash: Vec<String>,
    /// Members whose vote counts.
    #[arg(long, action = clap::ArgAction::Count)]
    active: u8,
    /// Members whose term has ended.
    #[arg(long, action = clap::ArgAction::Count)]
    expired: u8,
    /// Hot credentials of an unknown cold credential.
    #[arg(long, action = clap::ArgAction::Count)]
    unrecognized: u8,
}

impl CommitteeMembers {
    fn cold(&self) -> Result<Vec<(bool, [u8; 28])>> {
        committee_credentials(
            &key_file::CC_COLD,
            "cold-verification-key",
            &self.cold_verification_key,
            &self.cold_verification_key_file,
            &self.cold_verification_key_hash,
            ("--cold-script-hash", self.cold_script_hash.as_slice()),
        )
    }

    fn hot(&self) -> Result<Vec<(bool, [u8; 28])>> {
        committee_credentials(
            &key_file::CC_HOT,
            "hot-key",
            &self.hot_key,
            &self.hot_key_file,
            &self.hot_key_hash,
            ("--hot-script-hash", self.hot_script_hash.as_slice()),
        )
    }

    fn statuses(&self) -> Vec<u8> {
        let given = [(0, self.active), (1, self.expired), (2, self.unrecognized)];
        let given = given.into_iter().filter(|(_, count)| *count > 0);
        given.map(|(status, _)| status).collect()
    }
}

/// The credentials of one group, `(whether it is a script, hash)`. cardano-cli takes no bech32 here.
fn committee_credentials(
    kind: &key_file::KeyKind,
    key_option: &str,
    keys: &[String],
    files: &[PathBuf],
    hashes: &[String],
    (script_option, scripts): (&str, &[String]),
) -> Result<Vec<(bool, [u8; 28])>> {
    let hash = |hash: Vec<u8>| -> Result<[u8; 28]> {
        <[u8; 28]>::try_from(hash).map_err(|_| anyhow::anyhow!("a hash that is not 28 bytes"))
    };
    let mut credentials = Vec::new();
    for key in keys {
        hex::decode(key).map_err(|e| anyhow::anyhow!("--{key_option} takes a key in hex: {e}"))?;
        credentials.push((false, hash(kind.parse_hash(key)?.to_vec())?));
    }
    for file in files {
        credentials.push((false, hash(kind.read_hash(file)?.to_vec())?));
    }
    for text in hashes {
        let option = format!("--{key_option}-hash");
        credentials.push((false, hash(key_file::parse_hash28(text, None, &option)?)?));
    }
    for text in scripts {
        credentials.push((
            true,
            hash(key_file::parse_hash28(text, None, script_option)?)?,
        ));
    }
    Ok(credentials)
}

/// [`connect_and_acquire`] at the tip that the command line asks for.
async fn acquire_tip(socket: &NodeSocket, node: &QueryNode) -> Result<dugite_network::N2CClient> {
    if !node.immutable_tip {
        return acquire_volatile_tip(socket, &node.network).await;
    }
    // A missing network is reported before a missing socket.
    node.network.magic()?;
    let mut client = connect_and_handshake(&socket.path()?, &node.network).await?;
    client
        .acquire_immutable_tip()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to acquire state: {e}"))?;
    check_network(&mut client, &node.network).await?;
    Ok(client)
}

/// [`connect_and_acquire`] for the commands that have no choice of the tip.
async fn acquire_volatile_tip(
    socket: &NodeSocket,
    network: &NodeNetwork,
) -> Result<dugite_network::N2CClient> {
    network.magic()?;
    connect_and_acquire(&socket.path()?, network).await
}

pub(super) async fn connect_and_acquire(
    socket_path: &std::path::Path,
    network: &NodeNetwork,
) -> Result<dugite_network::N2CClient> {
    let mut client = connect_and_handshake(socket_path, network).await?;

    client
        .acquire()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to acquire state: {e}"))?;
    check_network(&mut client, network).await?;

    Ok(client)
}

/// cardano-cli compares the network id and the magic of the node's Shelley genesis with the given
/// network before each query. The handshake has compared the magic already, so only mainnet's
/// magic leaves a question: `--testnet-magic 764824073` isn't mainnet, and `--mainnet` isn't a
/// testnet that uses that magic. In Byron the node can't answer, and cardano-cli doesn't check.
async fn check_network(
    client: &mut dugite_network::N2CClient,
    network: &NodeNetwork,
) -> Result<()> {
    if network.magic()? != MAINNET_MAGIC {
        return Ok(());
    }
    let era = client
        .query_era()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to query the era: {e}"))?;
    if era == 0 {
        return Ok(());
    }
    let genesis = client
        .query_genesis_config()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to query genesis config: {e}"))?;
    let node = genesis_testnet_magic(&mut enter_msg_result(&genesis)?)?;
    let given = network.testnet_magic()?;
    if given == node {
        return Ok(());
    }
    let name = |magic: Option<u64>| match magic {
        None => "mainnet".to_string(),
        Some(magic) => format!("a testnet with network magic {magic}"),
    };
    let option = match node {
        None => "--mainnet".to_string(),
        Some(magic) => format!("--testnet-magic {magic}"),
    };
    anyhow::bail!(
        "The network id given to the command does not match the network of the node: the command \
         was given {}, but the node is on {}.\n\
         Specify {option} (or set the CARDANO_NODE_NETWORK_ID environment variable accordingly), \
         or connect to a node on the expected network.",
        name(given),
        name(node)
    )
}

/// `CompactGenesis`, `array(15)`: `[1]` networkMagic, `[2]` networkId (0 testnet, 1 mainnet).
/// The magic of a testnet, `None` for mainnet. `d` stands at the array.
fn genesis_testnet_magic(d: &mut minicbor::Decoder<'_>) -> Result<Option<u64>> {
    match d.array()? {
        Some(15) => {}
        other => anyhow::bail!("GetGenesisConfig: expected array(15), got {other:?}"),
    }
    d.skip()?;
    let magic = d.u64()?;
    match d.u64()? {
        0 => Ok(Some(magic)),
        1 => Ok(None),
        other => anyhow::bail!("GetGenesisConfig: unknown network id {other}"),
    }
}

/// The era that the client's last reply is of.
fn answered_era(client: &dugite_network::N2CClient) -> Result<u8> {
    client
        .answered_era()
        .ok_or_else(|| anyhow::anyhow!("the era of the reply is not known"))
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
///
/// The result of an era's query is `[result]`, or `[query era, ledger era]` if the node is in
/// another era, each era an `[index, name]` (`encodeEitherMismatch`, ouroboros-consensus
/// `HardFork/Combinator/Serialisation/Common.hs`). `[1, result]` is an older form of the first.
fn enter_msg_result<'a>(raw: &'a [u8]) -> Result<minicbor::Decoder<'a>> {
    let mut decoder = minicbor::Decoder::new(raw);
    match decoder.array() {
        Ok(Some(2)) => {}
        other => anyhow::bail!("Expected MsgResult array(2), got {other:?}"),
    }
    let tag = decoder
        .u32()
        .map_err(|e| anyhow::anyhow!("Expected MsgResult tag 4: {e}"))?;
    if tag != 4 {
        anyhow::bail!("Expected MsgResult tag 4, got {tag}");
    }
    let pos = decoder.position();
    match decoder.array() {
        Ok(Some(1)) => {}
        Ok(Some(2)) => {
            if decoder.datatype().ok() == Some(minicbor::data::Type::Array) {
                let mut era = || -> Result<String> {
                    match (decoder.array()?, decoder.u32()?) {
                        (Some(2), _) => Ok(decoder.str()?.to_string()),
                        other => anyhow::bail!("an era is not [index, name]: {other:?}"),
                    }
                };
                let (query, ledger) = era()
                    .and_then(|query| Ok((query, era()?)))
                    .map_err(|e| anyhow::anyhow!("Unreadable reply of two eras: {e}"))?;
                anyhow::bail!(
                    "The query's era is not the node's.\nSpecified query era: {query}\n\
                     Current ledger era: {ledger}"
                );
            }
            match decoder.u64() {
                Ok(1) => {}
                other => anyhow::bail!("Expected a query result, got a pair with {other:?}"),
            }
        }
        // Not wrapped.
        _ => decoder.set_position(pos),
    }
    Ok(decoder)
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
    decode_map_entries(&mut decoder, |d| {
        let cred_type = match (d.array()?, d.u8()?) {
            (Some(2), kind @ (0 | 1)) => kind,
            other => anyhow::bail!("not a DRep credential: {other:?}"),
        };
        let hash = ledger_json::hash_bytes::<28>(d)?;
        if d.array()? != Some(4) {
            anyhow::bail!("not the state of a DRep");
        }
        let expiry_epoch = d.u64()?;
        let anchor = match d.array()? {
            Some(0) => None,
            Some(1) if d.array()? == Some(2) => {
                Some((d.str()?.to_string(), ledger_json::hash_bytes::<32>(d)?))
            }
            _ => anyhow::bail!("not the anchor of a DRep"),
        };
        let deposit = d.u64()?;
        d.skip()?; // the delegators, which are not shown
        out.push(DRepEntry {
            cred_type,
            hash: hash.clone(),
            deposit,
            expiry_epoch,
            anchor,
        });
        Ok((cred_type, hash))
    })
    .map_err(|e| e.context("Unreadable DRep state"))?;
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
    ledger_json::map(&mut decoder, |decoder| {
        let drep = match (decoder.array()?, decoder.u8()?) {
            (Some(2), kind @ (0 | 1)) => (kind, ledger_json::hash_bytes::<28>(decoder)?),
            (Some(1), kind @ (2 | 3)) => (kind, Vec::new()),
            other => anyhow::bail!("not a DRep: {other:?}"),
        };
        Ok((drep, decoder.u64()?))
    })
}

/// `GetAccountState`: `[treasury, reserves]`.
fn parse_account_state(raw: &[u8]) -> Result<(u64, u64)> {
    let mut decoder = enter_msg_result(raw)?;
    if decoder.array()? != Some(2) {
        anyhow::bail!("the reply is not [treasury, reserves]");
    }
    Ok((decoder.u64()?, decoder.u64()?))
}

/// `GetStakeSnapshots`: `[{pool: [mark, set, go]}, mark, set, go]`, in lovelace, as cardano-cli
/// 11.7 prints it.
fn stake_snapshot_json(raw: &[u8]) -> Result<serde_json::Value> {
    let stakes = |decoder: &mut minicbor::Decoder<'_>| -> Result<serde_json::Value> {
        let (mark, set, go) = (decoder.u64()?, decoder.u64()?, decoder.u64()?);
        Ok(serde_json::json!({"stakeMark": mark, "stakeSet": set, "stakeGo": go}))
    };
    let mut decoder = enter_msg_result(raw)?;
    if decoder.array()? != Some(4) {
        anyhow::bail!("the reply is not a stake snapshot");
    }
    let mut pools = serde_json::Map::new();
    decode_map_entries(&mut decoder, |decoder| {
        let pool = ledger_json::hash::<28>(decoder)?;
        if decoder.array()? != Some(3) {
            anyhow::bail!("the snapshot of pool {pool} is not [mark, set, go]");
        }
        pools.insert(pool.clone(), stakes(decoder)?);
        Ok(pool)
    })?;
    Ok(serde_json::json!({"pools": pools, "total": stakes(&mut decoder)?}))
}

/// Parse the `GetStakePools` (tag 16) response into a vec of 28-byte pool hashes.
///
/// Wire format: `tag(258) ++ array(N) [bytes(28)...]`. The optional set-tag (258)
/// may or may not be present depending on era encoding; both shapes are accepted.
fn parse_stake_pools_set(raw: &[u8]) -> Result<Vec<Vec<u8>>> {
    let mut decoder = enter_msg_result(raw)?;
    ledger_json::set(&mut decoder, |d| {
        let id = d.bytes()?;
        if id.len() != 28 {
            anyhow::bail!("a pool id of {} bytes", id.len());
        }
        Ok(id.to_vec())
    })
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

/// `PraosState`, as far as the CLI shows it.
#[derive(Debug)]
struct PraosState {
    /// `None` at origin.
    last_slot: Option<u64>,
    /// `praosStateOCertCounters`: the highest certificate counter seen from each block issuer.
    op_cert_counters: std::collections::BTreeMap<[u8; 28], u64>,
    lab: Nonce,
    nonces: PraosNonces,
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

fn parse_protocol_state_nonces(raw: &[u8]) -> Result<PraosNonces> {
    Ok(parse_protocol_state(raw)?.nonces)
}

/// Parse the raw MsgResult CBOR from `query_chain_dep_state()`.
///
/// cardano-node 12.x sends `array(8)[...PraosState fields...]`, and in Dijkstra a ninth field with
/// the Leios state, which cardano-cli leaves out. Before 12.0 the value was in
/// `array(2)[version=0, ...]`; 11.x has 8 fields (`praosStatePreviousEpochNonce` sits at [5], see
/// #902) and 10.x 7.
fn parse_protocol_state(raw: &[u8]) -> Result<PraosState> {
    let mut d = enter_msg_result(raw)?;

    let mut len = d.array()?;
    let versioned = len == Some(2);
    if versioned {
        let version = d.u8()?;
        if version != 0 {
            anyhow::bail!("Unexpected PraosState version: {version}");
        }
        len = d.array()?;
    }
    let fields = match (versioned, len) {
        (true, Some(n @ (7 | 8))) | (false, Some(n @ (8 | 9))) => n,
        _ => anyhow::bail!("Unexpected PraosState length: {len:?}"),
    };

    // [0] lastSlot, `WithOrigin SlotNo`
    let last_slot = if versioned {
        match (d.array()?, d.u8()?) {
            (Some(1), 0) => None,
            (Some(2), 1) => Some(d.u64()?),
            other => anyhow::bail!("Unexpected lastSlot encoding: {other:?}"),
        }
    } else {
        match d.array()? {
            Some(0) => None,
            Some(1) => Some(d.u64()?),
            other => anyhow::bail!("Unexpected lastSlot encoding: {other:?}"),
        }
    };

    // [1] ocertCounters
    // `toCBOR` Map: definite, but accept either framing.
    let mut op_cert_counters = std::collections::BTreeMap::new();
    let mut bad_counter = None;
    let is_map = read_map_items(&mut d, |d| {
        let entry = d
            .bytes()
            .map_err(anyhow::Error::from)
            .and_then(|issuer| Ok((<[u8; 28]>::try_from(issuer)?, d.u64()?)));
        match entry {
            Ok((issuer, counter)) => {
                op_cert_counters.insert(issuer, counter);
            }
            Err(e) => bad_counter = Some(e),
        }
    });
    if let Some(e) = bad_counter {
        anyhow::bail!("Invalid operational certificate counters: {e}");
    }
    if !is_map {
        anyhow::bail!("Invalid operational certificate counters: not a map");
    }

    let evolving = parse_cbor_nonce(&mut d)?; // [2]
    let candidate = parse_cbor_nonce(&mut d)?; // [3]
    let epoch = parse_cbor_nonce(&mut d)?; // [4]
    if fields > 7 {
        parse_cbor_nonce(&mut d)?; // previousEpochNonce
    }
    let lab = parse_cbor_nonce(&mut d)?;
    let previous_lab = parse_cbor_nonce(&mut d)?;

    Ok(PraosState {
        last_slot,
        op_cert_counters,
        lab,
        nonces: PraosNonces {
            evolving,
            candidate,
            epoch,
            previous_lab,
        },
    })
}

/// cardano-api 11.12.0.0's `ToJSON PraosState` (`Internal/Orphans/Serialisation.hs` L365-375).
fn protocol_state_json(state: &PraosState) -> serde_json::Value {
    let nonce = |n: &Nonce| n.map(hex::encode);
    let counters: std::collections::BTreeMap<String, u64> = state
        .op_cert_counters
        .iter()
        .map(|(issuer, counter)| (hex::encode(issuer), *counter))
        .collect();
    let last_slot = state
        .last_slot
        .map_or_else(|| serde_json::json!("origin"), |slot| slot.into());
    serde_json::json!({
        "candidateNonce": nonce(&state.nonces.candidate),
        "epochNonce": nonce(&state.nonces.epoch),
        "evolvingNonce": nonce(&state.nonces.evolving),
        "labNonce": nonce(&state.lab),
        "lastEpochBlockNonce": nonce(&state.nonces.previous_lab),
        "lastSlot": last_slot,
        "oCertCounters": counters,
    })
}

/// `supportedEra` (cardano-cli 11.7.0.0 `Query/Run.hs` L2115-2121).
async fn require_supported_era(client: &mut dugite_network::N2CClient) -> Result<()> {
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
    Ok(())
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
    /// Only these fields are read as values: a number elsewhere, or the coefficient itself,
    /// may be spelled in a way that no `f64` holds.
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Fields {
        active_slots_coeff: Option<Box<serde_json::value::RawValue>>,
        security_param: Option<u64>,
        system_start: Option<String>,
    }
    let genesis: Fields =
        serde_json::from_str(&content).map_err(|e| anyhow::anyhow!("Invalid genesis JSON: {e}"))?;

    // The node's own parser, so the schedule uses the ratio of the node's leader check, and a
    // coefficient the node refuses is refused here too.
    let active_slots_coeff = genesis
        .active_slots_coeff
        .ok_or_else(|| anyhow::anyhow!("Missing activeSlotsCoeff in genesis"))
        .and_then(|raw| {
            parse_bounded_ratio_word64(raw.get(), RatioBounds::PositiveUnit)
                .map_err(|e| anyhow::anyhow!("Invalid activeSlotsCoeff in genesis: {e}"))
        })?;
    let active_slots_coeff = (
        active_slots_coeff.numerator(),
        active_slots_coeff.denominator(),
    );

    let security_param = genesis
        .security_param
        .filter(|k| *k > 0)
        .ok_or_else(|| anyhow::anyhow!("Missing securityParam in genesis"))?;

    let system_start_str = genesis
        .system_start
        .ok_or_else(|| anyhow::anyhow!("Missing systemStart in genesis"))?;

    let system_start_unix = parse_iso8601_to_unix(&system_start_str)
        .ok_or_else(|| anyhow::anyhow!("Cannot parse systemStart: {system_start_str}"))?;

    Ok(ShelleyGenesisParams {
        active_slots_coeff,
        security_param,
        system_start_unix,
    })
}

/// The DRep that a query is about: 0 and the hash of a key, or 1 and that of a script.
fn drep_credential(
    script_hash: Option<&str>,
    verification_key: Option<&str>,
    verification_key_file: Option<&std::path::Path>,
    key_hash: Option<&str>,
) -> Result<(u8, Vec<u8>)> {
    use credential::DRepSelector;
    match credential::resolve_drep_selector(
        script_hash,
        verification_key,
        verification_key_file,
        key_hash,
        false,
        false,
    )? {
        DRepSelector::Key(hash) => Ok((0, hash)),
        DRepSelector::Script(hash) => Ok((1, hash)),
        DRepSelector::AlwaysAbstain | DRepSelector::AlwaysNoConfidence => {
            anyhow::bail!("this DRep has no credential")
        }
    }
}

/// The stake pool of the `--spo-*` options.
fn spo_key_hash_of(
    verification_key: Option<&str>,
    verification_key_file: Option<&std::path::Path>,
    key_hash: Option<&str>,
) -> Result<Vec<u8>> {
    match (verification_key, verification_key_file, key_hash) {
        (Some(key), _, _) => Ok(key_file::SPO.parse_hash(key)?.to_vec()),
        (None, Some(path), _) => Ok(key_file::SPO.read_hash(path)?.to_vec()),
        (None, None, Some(hash)) => key_file::parse_hash28(hash, Some("pool"), "--spo-key-hash"),
        (None, None, None) => anyhow::bail!(
            "missing SPO selector: pass --spo-verification-key, --spo-verification-key-file or \
             --spo-key-hash"
        ),
    }
}

/// The 32-byte seed of a VRF signing key file, which comes first in it.
fn read_vrf_signing_key(path: &std::path::Path) -> Result<[u8; 32]> {
    let (_, key) = key_file::read_key(path, key_file::VRF_SIGNING_TYPES)?;
    Ok(key[..32].try_into()?)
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

/// Drain a CBOR map entry by entry using a callback.
///
/// Handles both definite-length maps (`map_len = Some(n)`) and indefinite-length
/// maps (`map_len = None`, terminated by a CBOR "break" code).  minicbor
/// returns `None` from `decoder.map()` for indefinite-length maps; callers that
/// use `unwrap_or(0)` silently skip all entries.  This helper encapsulates the
/// correct iteration pattern for both cases.
fn decode_map_entries<K: Ord>(
    decoder: &mut minicbor::Decoder,
    mut f: impl FnMut(&mut minicbor::Decoder) -> Result<K>,
) -> Result<()> {
    let mut keys = std::collections::BTreeSet::new();
    let mut entry = |decoder: &mut minicbor::Decoder| -> Result<()> {
        if !keys.insert(f(decoder)?) {
            anyhow::bail!("a map with a key twice");
        }
        Ok(())
    };
    match decoder.map()? {
        Some(n) => {
            // Definite-length map: iterate exactly n times.
            for _ in 0..n {
                entry(decoder)?;
            }
        }
        None => {
            // Indefinite-length map: up to the break. A reply that ends before it is an error.
            while decoder.datatype()? != minicbor::data::Type::Break {
                entry(decoder)?;
            }
            decoder.skip()?;
        }
    }
    Ok(())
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

/// cardano-cli's `pAllStakePoolsOrSome`: `--all-stake-pools` (`None`), or the pools of one or
/// more `--stake-pool-id`. Neither is an error, not a query for every pool. An id is
/// `pool1...` or hex (`Common/Option.hs` L2636-2644).
fn selected_pools(all: bool, ids: &[String]) -> Result<Option<Vec<Vec<u8>>>> {
    if all {
        return Ok(None);
    }
    if ids.is_empty() {
        anyhow::bail!("missing selector: pass --all-stake-pools or --stake-pool-id");
    }
    ids.iter()
        .map(|id| credential::parse_pool_id(id))
        .collect::<Result<_>>()
        .map(Some)
}

/// `query pool-state`, and `query pool-params`, which cardano-cli answers the same way.
async fn query_pool_state(
    socket: &NodeSocket,
    network: &QueryNode,
    pools: Option<&[Vec<u8>]>,
    out_file: Option<&std::path::Path>,
    yaml: bool,
) -> Result<()> {
    let state = queried_pool_state(socket, network, pools, None).await?;
    write_json(out_file, &state, yaml)
}

/// What `query pool-state` prints. The node must be in the era `wanted`, if one is given.
async fn queried_pool_state(
    socket: &NodeSocket,
    network: &QueryNode,
    pools: Option<&[Vec<u8>]>,
    wanted: Option<u8>,
) -> Result<Json> {
    let mut client = acquire_tip(socket, network).await?;
    require_supported_era(&mut client).await?;
    require_version(&client, 24)?;
    let raw = client
        .query_stake_pool_state(pools, false)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to query pool state: {e}"))?;
    let era = answered_era(&client)?;
    release_and_done(&mut client).await;
    if let Some(wanted) = wanted.filter(|wanted| *wanted != era) {
        anyhow::bail!(
            "The query's era is not the node's.\nSpecified query era: {}\n\
             Current ledger era: {}",
            era_name(wanted.into()),
            era_name(era.into())
        );
    }
    ledger_json::whole(enter_msg_result(&raw)?, |d| pool_state::pool_state(d, era))
}

/// The state of one pool, for a command of the Dijkstra era.
pub(super) fn pool_state_of(socket: &NodeSocket, network: &QueryNode, pool: &[u8]) -> Result<Json> {
    let pools = [pool.to_vec()];
    let query = queried_pool_state(socket, network, Some(&pools), Some(pool_state::DIJKSTRA));
    tokio::runtime::Runtime::new()?.block_on(query)
}

/// The query is one that nodes know from the node-to-client version `version` on. cardano-cli says
/// the same, with the two versions the wrong way round.
fn require_version(client: &dugite_network::N2CClient, version: u16) -> Result<()> {
    let negotiated = client.version();
    anyhow::ensure!(
        negotiated >= version,
        "Unsupported feature for the node-to-client protocol version.\n\
         This query requires at least NodeToClientV_{version} but the node negotiated \
         NodeToClientV_{negotiated}."
    );
    Ok(())
}

/// `value` as JSON, or as YAML.
fn write_json(out_file: Option<&std::path::Path>, value: &Json, yaml: bool) -> Result<()> {
    let text = if yaml {
        json_yaml(value)
    } else {
        ledger_json::pretty(value)
    };
    write_output(out_file, text)
}

/// `json` as it is, or as YAML.
fn write_json_text(out_file: Option<&std::path::Path>, json: &str, yaml: bool) -> Result<()> {
    if !yaml {
        return write_output(out_file, json);
    }
    let value = parse_json(json).map_err(|e| anyhow::anyhow!("not JSON: {e}"))?;
    write_output(out_file, json_yaml(&value))
}

/// `output` as it is, to the file or to stdout.
fn write_output(out_file: Option<&std::path::Path>, output: impl AsRef<[u8]>) -> Result<()> {
    use std::io::Write;
    match out_file {
        Some(path) => std::fs::write(path, output)
            .map_err(|e| anyhow::anyhow!("failed to write {}: {e}", path.display()))?,
        None => {
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(output.as_ref())?;
            stdout.flush()?;
        }
    }
    Ok(())
}

/// [`write_output`] of a text that is too large to be made as a whole.
fn stream_output(
    out_file: Option<&std::path::Path>,
    text: impl FnOnce(&mut String, &mut ledger_json::Drain<'_>) -> std::io::Result<()>,
) -> Result<()> {
    match out_file {
        Some(path) => std::fs::File::create(path)
            .and_then(|mut file| ledger_json::stream(&mut file, text))
            .map_err(|e| anyhow::anyhow!("failed to write {}: {e}", path.display())),
        None => Ok(ledger_json::stream(&mut std::io::stdout().lock(), text)?),
    }
}

/// `GetNonMyopicMemberRewards`: `Map (Either Coin (Credential Staking)) (Map pool reward)`, a key
/// being `[0, coin]` (a stake that was asked for) or `[1, credential]`. The pools of a key are
/// in descending order of their reward.
#[allow(clippy::type_complexity)]
fn parse_non_myopic_rewards(raw: &[u8]) -> Result<Vec<(String, Vec<(String, u64)>)>> {
    let mut decoder = enter_msg_result(raw)?;
    let mut entries = Vec::new();
    decode_map_entries(&mut decoder, |d| {
        let key = match (d.array()?, d.u8()?) {
            (Some(2), 0) => d.u64()?.to_string(),
            (Some(2), 1) => match (d.array()?, d.u8()?) {
                (Some(2), 0) => ledger_json::hash::<28>(d)?,
                (Some(2), 1) => format!("script-{}", ledger_json::hash::<28>(d)?),
                other => anyhow::bail!("not a credential: {other:?}"),
            },
            other => anyhow::bail!("not a stake or a credential: {other:?}"),
        };
        let mut rewards = Vec::new();
        decode_map_entries(d, |d| {
            let pool = ledger_json::hash::<28>(d)?;
            rewards.push((pool.clone(), d.u64()?));
            Ok(pool)
        })?;
        rewards.sort_by_key(|p| std::cmp::Reverse(p.1));
        entries.push((key.clone(), rewards));
        Ok(key)
    })
    .map_err(|e| e.context("Unreadable non-myopic member rewards"))?;
    Ok(entries)
}

/// A UTxO reply in the chosen form, from a node in the era with hard-fork index `era`.
fn render_utxo(raw: &[u8], era: u32, format: &UtxoFormat) -> Result<Vec<u8>> {
    let output_era = super::utxo_reply::reply_output_era(era)?;
    let entries = super::utxo_reply::decode_utxo_reply(raw, output_era)?;
    utxo_output::check_era(&entries, era)?;
    if format.output_cbor_bin {
        return Ok(utxo_output::cbor(&entries));
    }
    let text = if format.output_text {
        utxo_output::text(&entries, era)
    } else if format.output_cbor_hex {
        hex::encode(utxo_output::cbor(&entries))
    } else if format.output_yaml {
        json_yaml(&utxo_output::json(&entries, era)?)
    } else {
        ledger_json::pretty(&utxo_output::json(&entries, era)?)
    };
    Ok(text.into_bytes())
}

/// `<transaction id>#<index>`
fn tx_in(text: &str) -> Result<(Vec<u8>, u32)> {
    let (id, index) = text.split_once('#').ok_or_else(|| {
        anyhow::anyhow!("Invalid --tx-in format '{text}': expected tx_hash#index")
    })?;
    let id = hex::decode(id).map_err(|e| anyhow::anyhow!("Invalid tx hash in '{text}': {e}"))?;
    if id.len() != 32 {
        anyhow::bail!(
            "Tx hash must be 32 bytes (64 hex chars), got {} bytes in '{text}'",
            id.len()
        );
    }
    // cardano-cli takes a larger index too, and asks for its remainder: another output.
    let index: u16 = index
        .parse()
        .map_err(|e| anyhow::anyhow!("Invalid output index in '{text}': {e}"))?;
    Ok((id, index.into()))
}

impl QueryCmd {
    pub fn run(self) -> Result<()> {
        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(self.run_async())
    }

    async fn run_async(self) -> Result<()> {
        match self.command {
            QuerySubcommand::Tip {
                socket,
                network,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                let mut client = acquire_tip(&socket, &network).await?;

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
                //
                // At Origin the tip is `ChainTipAtGenesis` (`GetChainPoint` answers `[]`), which
                // has no block, hash or slot; the epoch is that of slot 0. A query that fails
                // ends the command, here and in cardano-cli.
                let at_origin = tip.hash.is_empty();
                let mut fields = Vec::new();
                if !at_origin {
                    fields.push(("block", ledger_json::number(block_no)));
                }
                match slot_to_epoch(&history, tip.slot) {
                    Some((epoch, slot_in_epoch, slots_to_epoch_end)) => {
                        fields.push(("epoch", ledger_json::number(epoch)));
                        fields.push(("era", ledger_json::string(era_str)));
                        if !at_origin {
                            fields.push(("hash", ledger_json::string(hash_hex)));
                            fields.push(("slot", ledger_json::number(tip.slot)));
                        }
                        fields.push(("slotInEpoch", ledger_json::number(slot_in_epoch)));
                        fields.push(("slotsToEpochEnd", ledger_json::number(slots_to_epoch_end)));
                        // Any failure of the sync progress only warns (Run.hs L291-294);
                        // the rest is still printed. `sb <= 0` (the clock at or before the
                        // system start) has no percentage here (cardano-cli prints 100.00
                        // for sb < 0 and NaN for sb == 0), so it is omitted with the warning.
                        let progress = tip_relative_secs(&history, tip.slot)
                            .ok_or_else(|| anyhow::anyhow!("Past horizon"))
                            .and_then(|tip_rel| sync_progress(tip_rel, now_rel));
                        match progress {
                            Ok(progress) => {
                                fields.push((
                                    "syncProgress",
                                    ledger_json::string(format!("{progress:.2}")),
                                ));
                            }
                            Err(e) => eprintln!(
                                "Warning: Sync progress unavailable: {}",
                                super::terminal::printable(&e.to_string())
                            ),
                        }
                    }
                    None => {
                        eprintln!(
                            "Warning: Epoch unavailable: Past horizon: slot {} is past the \
                             end of the era history",
                            tip.slot
                        );
                        fields.push(("hash", ledger_json::string(hash_hex)));
                        fields.push(("slot", ledger_json::number(tip.slot)));
                    }
                }
                let fields = fields
                    .into_iter()
                    .map(|(name, value)| (name.to_string(), value));
                let tip = Json::Object(fields.collect());
                write_json(out_file.as_deref(), &tip, output_yaml)
            }
            QuerySubcommand::Utxo {
                address,
                tx_in: inputs,
                whole_utxo: _,
                socket,
                network,
                format,
                out_file,
            } => {
                let addresses = address
                    .iter()
                    .map(|text| Ok(address_text::payment_address("--address", text)?.to_bytes()))
                    .collect::<Result<std::collections::BTreeSet<_>>>()?;
                let inputs = inputs
                    .iter()
                    .map(|text| tx_in(text))
                    .collect::<Result<Vec<_>>>()?;

                let mut client = acquire_tip(&socket, &network).await?;
                // The reply is `UTxO era` of the node's current era, as cardano-cli reads it.
                let era = client
                    .query_era()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query the current era: {e}"))?;
                let raw = if !inputs.is_empty() {
                    client.query_utxo_by_txin(&inputs).await
                } else if !addresses.is_empty() {
                    client.query_utxo_by_addresses(&addresses).await
                } else {
                    client.query_utxo_whole().await
                }
                .map_err(|e| anyhow::anyhow!("Failed to query UTxOs: {e}"))?;
                release_and_done(&mut client).await;

                write_output(out_file.as_deref(), render_utxo(&raw, era, &format)?)
            }
            QuerySubcommand::ProtocolParameters {
                socket,
                out_file,
                network,
                output_json: _,
                output_yaml,
            } => {
                let mut client = acquire_volatile_tip(&socket, &network).await?;

                let json = client
                    .query_protocol_params()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query protocol parameters: {e}"))?;

                release_and_done(&mut client).await;

                write_json_text(out_file.as_deref(), &json, output_yaml)
            }
            QuerySubcommand::StakeDistribution {
                socket,
                network,
                output_json: _,
                output_text,
                output_yaml,
                out_file,
            } => {
                let mut client = acquire_tip(&socket, &network).await?;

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
                socket,
                network,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                let address = stake_address_info::StakeAddress::parse(&address)?;
                address.check_network(network.network.testnet_magic()?)?;
                let (is_script, hash) = (address.is_script, &address.hash);

                let mut client = acquire_tip(&socket, &network).await?;
                require_supported_era(&mut client).await?;
                let delegation = client
                    .query_stake_address_info(is_script, hash)
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query stake address info: {e}"))?;
                let deposit = client
                    .query_stake_deleg_deposits(is_script, hash)
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query stake deposits: {e}"))?;
                let drep = client
                    .query_filtered_vote_delegatees(&[(is_script, *hash)])
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query vote delegation: {e}"))?;
                let proposals = client
                    .query_proposals()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query proposals: {e}"))?;
                release_and_done(&mut client).await;

                let (pool, balance) = stake_address_info::parse_delegation_and_balance(
                    &mut enter_msg_result(&delegation)?,
                    &address,
                )?;
                let info = stake_address_info::StakeAddressInfo {
                    balance,
                    pool,
                    deposit: stake_address_info::parse_deposit(
                        &mut enter_msg_result(&deposit)?,
                        &address,
                    )?,
                    drep: stake_address_info::parse_drep(&mut enter_msg_result(&drep)?, &address)?,
                    gov_action_deposits: stake_address_info::parse_gov_action_deposits(
                        &mut enter_msg_result(&proposals)?,
                        &address,
                    )?,
                }
                .to_json(&address)?;
                let output = if output_yaml {
                    haskell_json::encode_yaml(&info)
                } else {
                    haskell_json::encode_json(&info)
                };
                match out_file {
                    Some(path) => std::fs::write(path, output)?,
                    None => print!("{output}"),
                }
                Ok(())
            }
            QuerySubcommand::GovState {
                socket,
                network,
                output_json: _,
                output_text,
                out_file,
                output_yaml,
            } => {
                let mut client = acquire_tip(&socket, &network).await?;

                let raw = client
                    .query_gov_state()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query governance state: {e}"))?;

                let era = answered_era(&client)?;
                release_and_done(&mut client).await;

                let state =
                    ledger_json::whole(enter_msg_result(&raw)?, |d| gov_state::gov_state(d, era))?;
                let output = if output_text {
                    gov_state::summary(&state)? + "\n"
                } else if output_yaml {
                    json_yaml(&state)
                } else {
                    ledger_json::pretty(&state)
                };
                write_output(out_file.as_deref(), output)
            }
            QuerySubcommand::DrepState {
                all_dreps,
                drep_key_hash,
                drep_script_hash,
                drep_verification_key,
                drep_verification_key_file,
                include_stake,
                socket,
                network,
                output_json: _output_json,
                output_yaml,
                out_file,
            } => {
                // `(0 key | 1 script, hash)`; none asks for every DRep.
                let asked: Vec<(u8, Vec<u8>)> = if all_dreps {
                    Vec::new()
                } else {
                    vec![drep_credential(
                        drep_script_hash.as_deref(),
                        drep_verification_key.as_deref(),
                        drep_verification_key_file.as_deref(),
                        drep_key_hash.as_deref(),
                    )?]
                };

                let mut client = acquire_tip(&socket, &network).await?;

                let raw_state = client
                    .query_drep_state(&asked)
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query DRep state: {e}"))?;

                let stake_map: std::collections::BTreeMap<(u8, Vec<u8>), u64> = if include_stake {
                    let asked: Vec<_> = asked
                        .iter()
                        .map(|(kind, hash)| (*kind, Some(hash.clone())))
                        .collect();
                    let raw_stake = client.query_drep_stake_distr(&asked).await.map_err(|e| {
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
                let rendered = if output_yaml {
                    super::friendly::encode_yaml(&out)
                } else {
                    super::friendly::encode_json(&out)
                };
                write_output(out_file.as_deref(), rendered)
            }
            QuerySubcommand::CommitteeState {
                socket,
                network,
                members,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                let (cold, hot) = (members.cold()?, members.hot()?);
                let mut client = acquire_tip(&socket, &network).await?;

                let raw = client
                    .query_committee_members(&cold, &hot, &members.statuses())
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query committee state: {e}"))?;

                release_and_done(&mut client).await;

                let rendered = committee_state::render(&raw)?;
                write_json_text(out_file.as_deref(), &rendered, output_yaml)
            }
            QuerySubcommand::TxMempool {
                socket,
                subcmd,
                tx,
                tx_id,
                network,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                let id = match (subcmd, tx.or(tx_id)) {
                    (MempoolQuery::TxExists, Some(id)) => Some(
                        dugite_primitives::hash::Hash32::from_hex(&id)
                            .map_err(|e| anyhow::anyhow!("Invalid transaction ID '{id}': {e}"))?,
                    ),
                    (MempoolQuery::TxExists, None) => {
                        anyhow::bail!("tx-exists needs the ID of a transaction")
                    }
                    (_, Some(id)) => anyhow::bail!("only tx-exists takes a transaction ID: {id}"),
                    (_, None) => None,
                };
                // As cardano-cli, asks for the network of the node first.
                let mut client = acquire_volatile_tip(&socket, &network).await?;
                let failed = |e| anyhow::anyhow!("Failed to query the mempool: {e}");
                let slot = client.monitor_acquire().await.map_err(failed)?;
                let answer = match (subcmd, id) {
                    (MempoolQuery::NextTx, _) => {
                        let next = client.monitor_next_tx().await.map_err(failed)?;
                        serde_json::json!({
                            "nextTx": next.map(|(id, _)| hex::encode(id)),
                            "slot": slot,
                        })
                    }
                    (_, Some(id)) => serde_json::json!({
                        "exists": client.monitor_has_tx(id.as_bytes()).await.map_err(failed)?,
                        "slot": slot,
                        "txId": id.to_hex(),
                    }),
                    (_, None) => {
                        let (capacity, size, txs) =
                            client.monitor_get_sizes().await.map_err(failed)?;
                        serde_json::json!({
                            "capacityInBytes": capacity,
                            "numberOfTxs": txs,
                            "sizeInBytes": size,
                            "slot": slot,
                        })
                    }
                };
                client.monitor_release().await.ok();
                client.monitor_done().await.ok();
                release_and_done(&mut client).await;

                let output = if output_yaml {
                    super::friendly::encode_yaml(&answer)
                } else {
                    super::friendly::encode_json(&answer)
                };
                write_output(out_file.as_deref(), output)
            }
            QuerySubcommand::StakePools {
                socket,
                network,
                output_json: _output_json,
                output_text,
                output_yaml,
                out_file,
            } => {
                let mut client = acquire_tip(&socket, &network).await?;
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

                if output_text {
                    // One id on each line.
                    let text = bech32_ids.join("\n") + "\n";
                    return write_output(out_file.as_deref(), text);
                }
                let ids = Json::Array(bech32_ids.into_iter().map(Json::String).collect());
                write_json(out_file.as_deref(), &ids, output_yaml)
            }
            QuerySubcommand::NonMyopicMemberRewards {
                socket,
                network,
                stakes,
            } => {
                let mut client = acquire_volatile_tip(&socket, &network).await?;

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

                let json_entries = parse_non_myopic_rewards(&raw)?;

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
                socket,
                network,
                all_stake_pools,
                stake_pool_id,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                let wanted = selected_pools(all_stake_pools, &stake_pool_id)?.unwrap_or_default();
                let mut client = acquire_tip(&socket, &network).await?;

                let result = client
                    .query_stake_snapshots_for_pools(&wanted)
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query stake snapshot: {e}"))?;

                release_and_done(&mut client).await;

                write_json(
                    out_file.as_deref(),
                    &json_value(&stake_snapshot_json(&result)?),
                    output_yaml,
                )
            }
            QuerySubcommand::PoolParams {
                socket,
                network,
                all_stake_pools,
                stake_pool_id,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                let wanted = selected_pools(all_stake_pools, &stake_pool_id)?;
                query_pool_state(
                    &socket,
                    &network,
                    wanted.as_deref(),
                    out_file.as_deref(),
                    output_yaml,
                )
                .await
            }
            QuerySubcommand::Treasury {
                socket,
                network,
                output_json,
                output_text,
                out_file,
            } => {
                let mut client = acquire_tip(&socket, &network).await?;

                let raw = client
                    .query_account_state()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query account state: {e}"))?;

                release_and_done(&mut client).await;

                let (treasury, reserves) = parse_account_state(&raw)?;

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
                socket,
                network,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                let mut client = acquire_tip(&socket, &network).await?;

                let raw = client
                    .query_constitution()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query constitution: {e}"))?;

                release_and_done(&mut client).await;

                let constitution =
                    ledger_json::whole(enter_msg_result(&raw)?, gov_state::constitution)?;
                write_json(out_file.as_deref(), &constitution, output_yaml)
            }
            QuerySubcommand::RatifyState {
                socket,
                network,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                let mut client = acquire_tip(&socket, &network).await?;

                let raw = client
                    .query_ratify_state()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query ratify state: {e}"))?;

                let era = answered_era(&client)?;
                release_and_done(&mut client).await;

                let state = ledger_json::whole(enter_msg_result(&raw)?, |d| {
                    gov_state::ratify_state(d, era)
                })?;
                write_json(out_file.as_deref(), &state, output_yaml)
            }
            QuerySubcommand::LeadershipSchedule {
                socket,
                network,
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
                let pool_id: [u8; 28] = super::credential::resolve_pool_id(
                    stake_pool_verification_key.as_deref(),
                    stake_pool_verification_extended_key.as_deref(),
                    cold_verification_key_file.as_deref(),
                    stake_pool_id.as_deref(),
                )?
                .try_into()
                .map_err(|_| anyhow::anyhow!("a pool id is 28 bytes"))?;
                let vrf_skey = read_vrf_signing_key(&vrf_signing_key_file)?;
                let gp = read_shelley_genesis(&genesis)?;

                let mut client = acquire_tip(&socket, &network).await?;
                require_supported_era(&mut client).await?;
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
                timestamp,
                utc_time,
                socket,
                network,
            } => {
                let utc_time = timestamp.or(utc_time).context("missing: TIMESTAMP")?;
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
                let mut client = acquire_tip(&socket, &network).await?;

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
                socket,
                network,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                let cert = kes_period_info::read_op_cert(&op_cert_file)?;

                let mut client = acquire_tip(&socket, &network).await?;
                require_supported_era(&mut client).await?;
                let genesis = client
                    .query_genesis_config()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query genesis config: {e}"))?;
                let history = client
                    .query_era_history()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query era history: {e}"))?;
                let state = client
                    .query_chain_dep_state()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query protocol state: {e}"))?;
                let tip = client
                    .query_chain_point()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query tip: {e}"))?;
                release_and_done(&mut client).await;

                let info = kes_period_info::kes_period_info(
                    &cert,
                    &kes_period_info::parse_genesis_config(&mut enter_msg_result(&genesis)?)?,
                    &parse_era_history(&history)?,
                    (!tip.hash.is_empty()).then_some(tip.slot),
                    &parse_protocol_state(&state)?.op_cert_counters,
                )?;
                print!("{}", info.render_diagnostics(&op_cert_file));
                let output = if output_yaml {
                    haskell_json::encode_yaml(&info.to_json())
                } else {
                    haskell_json::encode_json(&info.to_json())
                };
                match out_file {
                    Some(path) => std::fs::write(path, output)?,
                    None => print!("{output}"),
                }
                Ok(())
            }
            QuerySubcommand::LedgerState {
                socket,
                out_file,
                network,
                output_json: _,
                output_text,
                output_yaml,
            } => {
                let mut client = acquire_tip(&socket, &network).await?;
                require_supported_era(&mut client).await?;

                // Shelley tag 12 (`DebugNewEpochState`) — the query that
                // carries `NewEpochState`, and the one `cardano-cli query
                // ledger-state` issues. This called `query_ledger_state()`
                // (tag 4, `GetProposedPParamsUpdates`) until #1070, so it
                // returned four bytes of the wrong record from every node.
                let raw = client
                    .query_debug_new_epoch_state()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query ledger state: {e}"))?;

                let era = answered_era(&client)?;
                release_and_done(&mut client).await;

                if output_text {
                    let start = enter_msg_result(&raw)?.position();
                    ledger_json::whole(enter_msg_result(&raw)?, |d| Ok(d.skip()?))?;
                    return write_output(out_file.as_deref(), &raw[start..]);
                }
                let state = ledger_json::whole(enter_msg_result(&raw)?, |d| {
                    ledger_state::ledger_state(d, era)
                })
                .map_err(|e| {
                    let e = e.to_string();
                    anyhow::anyhow!(
                        "Cannot read the ledger state: {}\n\
                             --output-text writes its CBOR.",
                        super::terminal::printable_line(&e)
                    )
                })?;
                // The reply is as large as the state, and is not needed any more.
                drop(raw);
                stream_output(out_file.as_deref(), |out, drain| {
                    if output_yaml {
                        return write_yaml(&state, out, drain);
                    }
                    ledger_json::write(&state, 0, out, drain)?;
                    // Unlike the other queries, this one ends its JSON with a line end.
                    out.push('\n');
                    Ok(())
                })
            }
            QuerySubcommand::ProtocolState {
                socket,
                out_file,
                network,
                output_json: _,
                output_yaml,
                output_cbor_hex,
                output_cbor_bin,
            } => {
                let mut client = acquire_tip(&socket, &network).await?;
                require_supported_era(&mut client).await?;
                let raw = client
                    .query_chain_dep_state()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query protocol state: {e}"))?;
                release_and_done(&mut client).await;

                let output = if output_cbor_hex || output_cbor_bin {
                    let d = enter_msg_result(&raw)?;
                    let cbor = &raw[d.position()..];
                    if output_cbor_bin {
                        cbor.to_vec()
                    } else {
                        hex::encode(cbor).into_bytes()
                    }
                } else {
                    let state = protocol_state_json(&parse_protocol_state(&raw)?);
                    if output_yaml {
                        haskell_json::encode_yaml(&state).into_bytes()
                    } else {
                        haskell_json::encode_json(&state).into_bytes()
                    }
                };
                match out_file {
                    Some(path) => std::fs::write(path, output)?,
                    None => {
                        use std::io::Write;
                        let mut stdout = std::io::stdout().lock();
                        stdout.write_all(&output)?;
                        stdout.flush()?;
                    }
                }
                Ok(())
            }
            QuerySubcommand::Proposals {
                socket,
                network,
                all_proposals: _,
                governance_action_tx_id,
                governance_action_index,
                out_file,
                output_json: _,
                output_yaml,
            } => {
                let tx_id = governance_action_tx_id
                    .map(|id| {
                        <[u8; 32]>::try_from(hex::decode(&id)?)
                            .map_err(|_| anyhow::anyhow!("'{id}' is not a transaction id"))
                    })
                    .transpose()?;
                let mut client = acquire_tip(&socket, &network).await?;
                let raw = client
                    .query_proposals_by_id(tx_id.as_ref().zip(governance_action_index))
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query proposals: {e}"))?;
                let era = answered_era(&client)?;
                release_and_done(&mut client).await;

                let proposals =
                    ledger_json::whole(enter_msg_result(&raw)?, |d| gov_state::proposals(d, era))?;
                write_json(out_file.as_deref(), &proposals, output_yaml)
            }
            QuerySubcommand::DrepStakeDistribution {
                all_dreps,
                ds_drep_key_hash,
                ds_drep_script_hash,
                ds_drep_verification_key,
                ds_drep_verification_key_file,
                socket,
                network,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                let filter: Vec<(u8, Option<Vec<u8>>)> = if all_dreps {
                    Vec::new()
                } else {
                    let (kind, hash) = drep_credential(
                        ds_drep_script_hash.as_deref(),
                        ds_drep_verification_key.as_deref(),
                        ds_drep_verification_key_file.as_deref(),
                        ds_drep_key_hash.as_deref(),
                    )?;
                    vec![(kind, Some(hash))]
                };

                let mut client = acquire_tip(&socket, &network).await?;
                let raw = client
                    .query_drep_stake_distr(&filter)
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query DRep stake distribution: {e}"))?;
                release_and_done(&mut client).await;

                let stakes = parse_drep_stake_distr(&raw)?
                    .into_iter()
                    .map(|((kind, hash), stake)| {
                        let name = match kind {
                            0 => format!("drep-keyHash-{}", hex::encode(hash)),
                            1 => format!("drep-scriptHash-{}", hex::encode(hash)),
                            2 => "drep-alwaysAbstain".to_string(),
                            _ => "drep-alwaysNoConfidence".to_string(),
                        };
                        (name, ledger_json::number(stake))
                    })
                    .collect();
                write_json(out_file.as_deref(), &Json::Object(stakes), output_yaml)
            }
            QuerySubcommand::EraHistory {
                socket,
                network,
                out_file,
            } => {
                // `executeLocalStateQueryExpr` acquires before it queries; a `MsgQuery`
                // sent from `StIdle` makes the node close the bearer.
                let mut client = acquire_tip(&socket, &network).await?;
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
                    None => print!("{rendered}"),
                }
                Ok(())
            }
            QuerySubcommand::FuturePparams {
                socket,
                network,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                let mut client = acquire_tip(&socket, &network).await?;
                let result = client.query_future_pparams().await.map_err(|e| {
                    anyhow::anyhow!("Failed to query future protocol parameters: {e}")
                })?;
                release_and_done(&mut client).await;

                if result.is_none() {
                    eprintln!(
                        "No protocol parameter changes will be enacted at the next epoch boundary."
                    );
                }
                let params = result.as_deref().unwrap_or("null");
                write_json_text(out_file.as_deref(), params, output_yaml)
            }
            QuerySubcommand::LedgerPeerSnapshot {
                all_ledger_peers,
                socket,
                network,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                let mut client = acquire_tip(&socket, &network).await?;
                let raw = client
                    .query_ledger_peer_snapshot(Some(!all_ledger_peers))
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query ledger peer snapshot: {e}"))?;
                release_and_done(&mut client).await;
                let snapshot = ledger_json::whole(enter_msg_result(&raw)?, |d| {
                    ledger_peers::snapshot(d, all_ledger_peers)
                })?;
                write_json(out_file.as_deref(), &snapshot, output_yaml)
            }
            QuerySubcommand::PoolState {
                all_stake_pools,
                ps_stake_pool_id,
                socket,
                network,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                let wanted = selected_pools(all_stake_pools, &ps_stake_pool_id)?;
                query_pool_state(
                    &socket,
                    &network,
                    wanted.as_deref(),
                    out_file.as_deref(),
                    output_yaml,
                )
                .await
            }
            QuerySubcommand::LeiosCommittee {
                socket,
                network,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                let mut client = acquire_tip(&socket, &network).await?;
                require_supported_era(&mut client).await?;
                require_version(&client, 24)?;
                let raw = client
                    .query_leios_committee()
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query the Leios committee: {e}"))?;
                release_and_done(&mut client).await;
                let committee =
                    ledger_json::whole(enter_msg_result(&raw)?, leios_committee::leios_committee)?;
                write_json(out_file.as_deref(), &committee, output_yaml)
            }
            QuerySubcommand::RefScriptSize {
                tx_ins,
                socket,
                network,
                output_json: _,
                output_text,
                output_yaml,
                out_file,
            } => {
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

                let mut client = acquire_tip(&socket, &network).await?;
                let output_era = super::utxo_reply::query_reply_output_era(&mut client).await?;
                let raw = client
                    .query_utxo_by_txin(&inputs)
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query UTxO: {e}"))?;
                release_and_done(&mut client).await;

                let total_size = ref_scripts_size(&raw, output_era)?;

                if output_text {
                    let text = format!("Reference inputs scripts size is {total_size} bytes.");
                    return write_output(out_file.as_deref(), text);
                }
                let size =
                    ledger_json::object([("refInputScriptSize", ledger_json::number(total_size))]);
                write_json(out_file.as_deref(), &size, output_yaml)
            }
            QuerySubcommand::SpoStakeDistribution {
                all_spos,
                spo_verification_key,
                spo_verification_key_file,
                spo_key_hash,
                socket,
                network,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                let pool_ids: Vec<Vec<u8>> = if all_spos {
                    Vec::new()
                } else {
                    vec![spo_key_hash_of(
                        spo_verification_key.as_deref(),
                        spo_verification_key_file.as_deref(),
                        spo_key_hash.as_deref(),
                    )?]
                };

                let mut client = acquire_tip(&socket, &network).await?;
                let raw = client
                    .query_spo_stake_distr(&pool_ids)
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query SPO stake distribution: {e}"))?;
                let stakes = ledger_json::whole(enter_msg_result(&raw)?, |d| {
                    ledger_json::map(d, |d| Ok((ledger_json::hash_bytes::<28>(d)?, d.u64()?)))
                })?;

                // The third field is the DRep that the pool's reward account delegates to.
                let pools: Vec<Vec<u8>> = stakes.keys().cloned().collect();
                let raw = client
                    .query_pool_state(Some(&pools))
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query pool state: {e}"))?;
                let era = answered_era(&client)?;
                let accounts = ledger_json::whole(enter_msg_result(&raw)?, |d| {
                    pool_state::reward_accounts(d, era)
                })?;
                let credentials = accounts
                    .values()
                    .map(ledger_json::Credential::parts)
                    .collect::<Result<Vec<_>>>()?;
                let raw = client
                    .query_filtered_vote_delegatees(&credentials)
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query vote delegation: {e}"))?;
                release_and_done(&mut client).await;
                let dreps = ledger_json::whole(enter_msg_result(&raw)?, |d| {
                    ledger_json::map(d, |d| {
                        Ok((ledger_json::credential(d)?, ledger_json::drep(d)?))
                    })
                })?;

                let rows = stakes.into_iter().map(|(pool, stake)| {
                    let pool = hex::encode(pool);
                    let drep = accounts.get(&pool).and_then(|account| dreps.get(account));
                    Json::Array(vec![
                        ledger_json::string(pool),
                        ledger_json::number(stake),
                        ledger_json::or_null(drep.cloned().map(Json::String)),
                    ])
                });
                let rows = Json::Array(rows.collect());
                write_json(out_file.as_deref(), &rows, output_yaml)
            }
            QuerySubcommand::StakePoolDefaultVote {
                spo_verification_key,
                spo_verification_key_file,
                spo_key_hash,
                socket,
                network,
                output_json: _,
                output_yaml,
                out_file,
            } => {
                let pool_id = spo_key_hash_of(
                    spo_verification_key.as_deref(),
                    spo_verification_key_file.as_deref(),
                    spo_key_hash.as_deref(),
                )?;

                let mut client = acquire_tip(&socket, &network).await?;
                let raw = client
                    .query_stake_pool_default_vote(&pool_id)
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to query stake pool default vote: {e}"))?;
                release_and_done(&mut client).await;

                let vote = match enter_msg_result(&raw)?.u8()? {
                    0 => "DefaultNo",
                    1 => "DefaultAbstain",
                    2 => "DefaultNoConfidence",
                    other => anyhow::bail!("{other} is not a default vote"),
                };
                write_json(out_file.as_deref(), &ledger_json::string(vote), output_yaml)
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

    /// A reply of cardano-node 12.0.1 in the Dijkstra era: no version around it, the slot is a list
    /// of none or one, and a ninth field has the Leios state. Without that field it is Conway's.
    #[test]
    fn the_protocol_state_of_cardano_node_12() {
        let reply = hex::decode(
            "8204818981190334a2581c7fd9b11be6163f5ffa473be52a79fb97a8a26b33a26bb94f5ce913\
             f400581ceb4056f0e57d08bd736821f67cd5f0bb4060f9a41bb21a0040e45817008201582021\
             611decb964d7e6b24846e390cb5f3474d216cd5f7996e37c338010ab2dddb582015820331b67\
             ccc9ce7cc0e68ecc5a72ef8a0d541533bd8610baab1db0adf4ac93b7c48201582063e614efcb\
             21e5b922cbb9e330cb1ee0f7febc36d53359c0c0324e3ad2f1e55382015820331b67ccc9ce7c\
             c0e68ecc5a72ef8a0d541533bd8610baab1db0adf4ac93b7c48201582051b8ce9c8a75a5a921\
             12b4366db3de3ea66caec57759dcf59e51a6d26708135e820158201d5bc62dca93f0152feb5c\
             b7de1ea1fa427c875305718862684766824864740e8100",
        )
        .unwrap();
        let state = parse_protocol_state(&reply).unwrap();
        assert_eq!(state.last_slot, Some(820));
        assert_eq!(state.op_cert_counters.len(), 2);
        assert_eq!(
            hex::encode(state.nonces.epoch.unwrap()),
            "63e614efcb21e5b922cbb9e330cb1ee0f7febc36d53359c0c0324e3ad2f1e553"
        );
        assert_eq!(
            hex::encode(state.nonces.previous_lab.unwrap()),
            "1d5bc62dca93f0152feb5cb7de1ea1fa427c875305718862684766824864740e"
        );
        let mut conway = reply[..reply.len() - 2].to_vec();
        assert_eq!(conway[3], 0x89);
        conway[3] = 0x88;
        let conway = parse_protocol_state(&conway).unwrap();
        assert_eq!(conway.last_slot, state.last_slot);
        assert_eq!(conway.nonces.epoch, state.nonces.epoch);
        let mut short = reply;
        short[3] = 0x87;
        assert!(parse_protocol_state(&short).is_err());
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
            let key = d.u32().unwrap();
            keys.push(key);
            vals.push(d.u64().unwrap());
            Ok(key)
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
            Ok(count)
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
            Ok(k)
        })
        .unwrap();
        assert_eq!(entries, vec![(1, 10), (2, 20)]);
    }

    /// cardano-cli 11.7.0.0: "Final number of elements: 1 does not match the total count that was
    /// decoded: 2".
    #[test]
    fn a_map_with_a_key_twice_is_refused() {
        for map in [&[0xa2u8, 1, 10, 1, 20][..], &[0xbf, 1, 10, 1, 20, 0xff]] {
            let read = decode_map_entries(&mut minicbor::Decoder::new(map), |d| {
                Ok((d.u32()?, d.u64()?).0)
            });
            assert!(read.is_err(), "{map:02x?}");
            let read = ledger_json::map(&mut minicbor::Decoder::new(map), |d| {
                Ok((d.u32()?, d.u64()?))
            });
            assert!(read.is_err(), "{map:02x?}");
        }
    }

    /// `{[1, [type, credential]]: {pool: 5}}`, the hashes of a length to choose.
    #[test]
    fn non_myopic_rewards_have_hashes_of_28_bytes() {
        for kind in [0u8, 1] {
            let reply = |credential: usize, pool: usize| {
                let mut raw = vec![0x82, 0x04, 0x81, 0xa1, 0x82, 0x01, 0x82, kind];
                for (byte, len) in [(0x11, credential), (0x22, pool)] {
                    raw.extend([0x58, len as u8]);
                    raw.extend(vec![byte; len]);
                    if byte == 0x11 {
                        raw.push(0xa1);
                    }
                }
                raw.push(0x05);
                raw
            };
            let prefix = ["", "script-"][usize::from(kind)];
            assert_eq!(
                parse_non_myopic_rewards(&reply(28, 28)).unwrap(),
                vec![(
                    format!("{prefix}{}", "11".repeat(28)),
                    vec![("22".repeat(28), 5)]
                )]
            );
            for (credential, pool) in [(27, 28), (29, 28), (28, 27), (28, 32)] {
                assert!(
                    parse_non_myopic_rewards(&reply(credential, pool)).is_err(),
                    "{credential} {pool}"
                );
            }
        }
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

    /// Below protocol version 9 `encodeSet` writes no tag 258.
    #[test]
    fn a_set_is_read_at_every_size_with_and_without_its_tag() {
        for n in SEQ_SIZES {
            let members: Vec<u16> = (0..n as u16).map(|i| 1000 + i).collect();
            let elements: Vec<Vec<u8>> = members
                .iter()
                .map(|i| [&[0x19][..], &i.to_be_bytes()].concat())
                .collect();
            let elements = framed(&elements);
            for tag in [&[][..], &[0xd9, 0x01, 0x02]] {
                let reply = [&[0x82, 0x04, 0x81][..], tag, &elements].concat();
                let read = ledger_json::whole(enter_msg_result(&reply).unwrap(), |d| {
                    ledger_json::set(d, |d| Ok(d.u16()?))
                });
                assert_eq!(read.unwrap(), members);
            }
        }
        for twice in [&[0x82u8, 7, 7][..], &[0x9f, 7, 8, 7, 0xff]] {
            let mut d = minicbor::Decoder::new(twice);
            assert!(ledger_json::set(&mut d, |d| Ok(d.u64()?)).is_err());
        }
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

    /// `MsgResult` for `GetStakePoolState`: the HFC `array(1)` success wrapper around a map, which
    /// has no length above 23 entries. The relays are those of the parameters that wait.
    fn pool_state_reply(pools: usize, relays: usize) -> Vec<u8> {
        let mut v = vec![0x82, 0x04, 0x81];
        v.push(if pools <= 23 {
            0xa0 | pools as u8
        } else {
            0xbf
        });
        for i in 0..pools {
            v.extend([0x58, 0x1c]);
            v.extend([0u8; 26]);
            v.extend((i as u16).to_be_bytes());
            v.extend([0x8e, 0x58, 0x20]);
            v.extend([0x09; 32]); // VRF key hash
            v.extend([0xf6, 0x01, 0x02, 0xd8, 0x1e, 0x82, 0x00, 0x01]); // no BLS key, 1, 2, 0 %
            v.extend([0x82, 0x00, 0x58, 0x1c]);
            v.extend([0x33; 28]); // account
            v.extend([0xd9, 0x01, 0x02, 0x80, 0x80, 0xf6]); // no owners, relays or metadata
            v.extend([0x1a, 0x1d, 0xcd, 0x65, 0x00, 0x05, 0xf6]); // 500_000_000, 5 delegators
            v.extend([0x18, 0x20 + i as u8 % 8]); // retiring
            v.extend(pool_params_cbor(relays));
        }
        if pools > 23 {
            v.push(0xff);
        }
        v
    }

    #[test]
    fn a_pool_state_reply_is_read_at_every_size() {
        for (pools, relays) in SEQ_SIZES.into_iter().flat_map(|n| [(n, 1), (1, n)]) {
            let raw = pool_state_reply(pools, relays);
            let state = ledger_json::whole(enter_msg_result(&raw).unwrap(), |d| {
                pool_state::pool_state(d, 6)
            })
            .unwrap_or_else(|e| panic!("{pools} pools, {relays} relays: {e}"));
            let state: serde_json::Value =
                serde_json::from_str(&ledger_json::pretty(&state)).unwrap();
            let state = state.as_object().unwrap();
            assert_eq!(state.len(), pools);
            for (i, pool) in state.values().enumerate() {
                let params = &pool["futureStakePoolParams"];
                assert_eq!(params["relays"].as_array().unwrap().len(), relays);
                assert_eq!(pool["deposit"], 500_000_000u64);
                assert_eq!(pool["retiring"], 0x20 + i as u64 % 8);
            }
        }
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
        assert!(parse_era_history(&[&raw[..], &[0x00]].concat()).is_err());

        // The first start time as a bignum: tag 2 is positive, 3 negative, 24 no number.
        assert_eq!(raw[2..7], [0x9f, 0x83, 0x84, 0x00, 0x00]);
        for (tag, taken) in [
            (&[0xc2][..], true),
            (&[0xc3], false),
            (&[0xd8, 0x18], false),
        ] {
            let history = [&raw[..5], tag, &[0x41, 0x09], &raw[6..]].concat();
            let read = parse_era_history(&history);
            assert_eq!(read.is_ok(), taken, "{tag:02x?}");
            assert!(read.map_or(true, |h| h[0].start_time_pico == 9));
        }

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
        // What cardano-cli 11.7.0.0 printed (`ledger-peer-snapshot`), also where an operand
        // is no exact double.
        for (n, d, printed) in [
            (1u64, 3u64, 0.3333333333333333),
            (u64::MAX - 1, u64::MAX, 1.0),
            (3, 45_000_000_000_000_001, 6.666666666666667e-17),
            (45_000_000_000_000_000, 45_000_000_000_000_001, 1.0),
            (
                12_345_678_901,
                45_000_000_000_000_000,
                2.7434842002222223e-7,
            ),
            ((1 << 53) + 1, 1 << 54, 0.5),
            ((1 << 54) + 3, 1 << 55, 0.5000000000000001),
            ((1 << 63) + 1025, u64::MAX, 0.5000000000000001),
            (1, u64::MAX, 5.421010862427522e-20),
            (1, 1, 1.0),
        ] {
            assert_eq!(ratio_to_f64(n, d), printed, "{n}/{d}");
        }
        // Both operands are exact doubles here, so the division is the rounded ratio.
        for (n, d) in [
            (1u64, 40_000_000u64),
            (1, 1_000_000),
            (3, 7_000_000_000_000),
            (1, (1 << 53) - 1),
            ((1 << 53) - 1, 3),
            ((1 << 53) - 1, (1 << 53) - 2),
        ] {
            assert_eq!(ratio_to_f64(n, d), n as f64 / d as f64, "{n}/{d}");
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

    /// `encodeEitherMismatch`: a Conway query to a node in Dijkstra.
    #[test]
    fn enter_msg_result_names_the_eras_of_a_mismatch() {
        let mut raw = vec![0x82, 0x04, 0x82, 0x82, 0x06, 0x66];
        raw.extend(b"Conway");
        raw.extend([0x82, 0x07, 0x68]);
        raw.extend(b"Dijkstra");
        let error = enter_msg_result(&raw).unwrap_err().to_string();
        assert!(error.contains("Specified query era: Conway\n"), "{error}");
        assert!(error.ends_with("Current ledger era: Dijkstra"), "{error}");
        for end in 0..raw.len() {
            // `82 04` alone is a header whose payload is missing: the reader of the payload says so.
            assert_eq!(enter_msg_result(&raw[..end]).is_ok(), end == 2, "{end}");
        }
    }

    #[test]
    fn enter_msg_result_refuses_a_header_that_is_not_one() {
        // no array; one of another length; no tag; a pair that is neither eras nor `[1, result]`
        for raw in [
            &[0x04, 0x81, 0x00][..],
            &[0x83, 0x04, 0x81, 0x00],
            &[0x82, 0x61, 0x34, 0x81, 0x00],
            &[0x82, 0x04, 0x82, 0x00, 0x00],
        ] {
            assert!(enter_msg_result(raw).is_err(), "{raw:02x?}");
        }
    }

    #[test]
    fn a_reply_with_more_behind_it_is_refused() {
        let read = |raw: &[u8]| ledger_json::whole(minicbor::Decoder::new(raw), |d| Ok(d.u8()?));
        assert_eq!(read(&[0x05]).unwrap(), 5);
        let error = read(&[0x05, 0x00]).unwrap_err().to_string();
        assert_eq!(error, "the reply goes on after its end");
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

    /// The coefficient is read by the node's parser, from its text: spellings no `f64` holds
    /// load, and what the node refuses is refused.
    #[test]
    fn the_genesis_coefficient_is_read_as_the_node_reads_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shelley-genesis.json");
        for (text, expected) in [
            ("0.05", Some((1, 20))),
            (
                "0.30000000000000001",
                Some((30000000000000001, 100000000000000000)),
            ),
            (r#"{"numerator": 1, "denominator": 3}"#, Some((1, 3))),
            ("5e18446744073709551614", Some((1, 20))),
            ("0", None),
            ("-0.05", None),
            ("1.5", None),
            ("1e-20", None),
        ] {
            let start = "2022-10-25T00:00:00Z";
            let genesis = format!(
                r#"{{"activeSlotsCoeff": {text}, "securityParam": 2160, "systemStart": "{start}"}}"#
            );
            std::fs::write(&path, genesis).unwrap();
            let read = read_shelley_genesis(&path).ok();
            assert_eq!(read.map(|g| g.active_slots_coeff), expected, "{text}");
        }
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

    // ── query utxo ────────────────────────────────────────────────────────

    #[test]
    fn query_utxo_rejects_a_wrong_tag() {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u32(3).unwrap(); // not MsgResult
        enc.map(0).unwrap();
        let err = render_utxo(&buf, 6, &UtxoFormat::default()).unwrap_err();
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

    /// `query utxo --output-text`
    fn utxo_text(name: &str) -> String {
        let format = UtxoFormat {
            output_text: true,
            ..UtxoFormat::default()
        };
        String::from_utf8(render_utxo(&reply_fixture(name), 6, &format).unwrap()).unwrap()
    }

    /// `query utxo` reads every output form the node sends: the real preprod Babbage map
    /// with a native reference script (8ec13824#0), the Shelley `[address, coin]` and the
    /// Alonzo `[address, value, datum_hash]` whose 24-entry multi-asset maps are indefinite.
    #[test]
    fn query_utxo_reads_every_output_form() {
        // `query utxo --whole-utxo --output-text` of cardano-cli 11.7.0.0 for this reply
        assert_eq!(
            utxo_text("output_forms"),
            include_str!("../../tests/fixtures/n2c_utxo_replies/output_forms.txt")
        );
    }

    /// More than 23 UTxOs: the node writes the UTxO map in the indefinite form.
    #[test]
    fn query_utxo_reads_an_indefinite_utxo_map() {
        assert_eq!(
            utxo_text("many_utxos"),
            include_str!("../../tests/fixtures/n2c_utxo_replies/many_utxos.txt")
        );
    }

    /// Either side of `encodeMap`'s 23-entry threshold, and two outputs of one
    /// transaction in `TxIx` order.
    #[test]
    fn query_utxo_reads_both_sides_of_the_map_threshold() {
        for (name, n) in [("utxos_23", 23usize), ("utxos_24", 24)] {
            let text = utxo_text(name);
            assert_eq!(text.lines().skip(2).count(), n, "{name}");
        }
        let text = utxo_text("same_txid");
        let ixs: Vec<&str> = text
            .lines()
            .skip(2)
            .map(|l| l.split_whitespace().nth(1).unwrap())
            .collect();
        assert_eq!(ixs, vec!["2", "7"]);
    }

    #[test]
    fn query_utxo_of_an_empty_reply_prints_only_the_header() {
        let text = utxo_text("empty");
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
